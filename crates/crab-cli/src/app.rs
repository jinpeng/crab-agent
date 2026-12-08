use anyhow::{Context, Result};
use crab_core::agent::{Agent, AgentConfig};
use crab_core::gate::{Confirmer, PermissionGate};
use crab_core::mcp::{McpClient, McpTool};
use crab_core::provider::Provider;
use crab_core::provider::openai::OpenAiProvider;
use crab_core::session::Session;
use crab_core::state::SessionState;
use crab_core::tool::ToolRegistry;
use crab_core::tools::register_all;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const BASE_PROMPT: &str = r#"You are crab, a coding agent. You have these tools: read, write, edit, bash, glob, grep, web_fetch.

Rules for editing files:
- ALWAYS read a file before editing or overwriting it. The edit/write tools refuse to touch a file you haven't read this session (freshness gate) — this protects against overwriting external changes.
- Use `edit` for changing existing files. Each edit's `old` must match the file EXACTLY once (no whitespace guessing). Batch multiple changes to the same file into one `edit` call's `edits` array.
- If `edit` fails with "no match", re-read the file and copy the exact text from the error hint.
- Use `write` only for new files, or full rewrites after a read.
- Prefer `glob`/`grep` to locate files and symbols before reading whole files.
- Use `web_fetch` to pull a URL's main article text (readability) when you need web docs or references.

Be precise and minimal. Verify changes compile or pass tests with `bash` when relevant."#;

pub struct AppConfig {
    pub yolo: bool,
    pub system: Option<String>,
    pub provider: Option<String>,
    /// true for --print (non-interactive: auto-approve), false for interactive (confirm).
    pub non_interactive: bool,
}

/// Everything startup assembles, handed to the CLI/TUI in one piece.
pub struct Startup {
    pub agent: Agent,
    pub resolved: crab_core::config::ResolvedProvider,
    /// Live MCP child processes: dropping this kills them, so it must outlive the run.
    pub mcp_clients: Vec<Arc<McpClient>>,
    pub gate: PermissionGate,
    pub config: crab_core::config::Config,
    pub skills: Vec<crab_core::skills::Skill>,
    /// Context occupancy replayed from the session log at startup — the exact
    /// prompt size of the last provider request (None for a fresh session or
    /// a log with no usage yet). Seeds the TUI status line on `--continue`.
    pub context_used: Option<u64>,
    /// Full-fidelity conversation messages from the loaded session, in log
    /// order. The TUI replays them into bubbles so `--continue` shows the
    /// session, not an empty transcript.
    pub replay: Vec<crab_core::types::Message>,
    /// Cumulative token counters replayed from the log — seeds the status
    /// line on `--continue` so ↑↓R/W don't restart at zero.
    pub usage_totals: crab_core::obs::LlmUsage,
    /// Cumulative session cost replayed from the log (per-call timestamps and
    /// models) — seeds the status line's `$` segment on `--continue`.
    pub cost: Option<f64>,
}

impl From<&crate::Cli> for AppConfig {
    fn from(c: &crate::Cli) -> Self {
        Self {
            yolo: c.yolo,
            system: c.system.clone(),
            provider: c.provider.clone(),
            non_interactive: c.print.is_some(),
        }
    }
}

/// always-on 预算纪律（P0-1，docs/notes/2026-10-23-harness2-application-proposal.md）：
/// skill 广告是最贵的 prose（每个 token 都和输出预算竞争），超过阈值截断
/// 尾部并提示剩余数量，而不是静默撑爆上下文。
const MAX_SKILLS_ADVERTISED: usize = 20;

pub fn build_system_prompt(
    cwd: &Path,
    extra: Option<String>,
    skills: &[crab_core::skills::Skill],
) -> String {
    let mut sp = String::from(BASE_PROMPT);
    if let Ok(content) = std::fs::read_to_string(cwd.join("AGENTS.md")) {
        sp.push_str("\n\n# Project instructions (AGENTS.md)\n");
        sp.push_str(&content);
    }
    if !skills.is_empty() {
        sp.push_str(
            "\n\n# Skills\nAvailable skills. When a task matches a skill's description, \
             read its SKILL.md at the given path with the read tool and follow it. \
             Bundled files (references/, scripts/, assets/) are relative to the skill's directory.\n",
        );
        for s in skills.iter().take(MAX_SKILLS_ADVERTISED) {
            sp.push_str(&format!(
                "- {} — {} (at {})\n",
                s.name,
                s.description,
                s.skill_md.display()
            ));
        }
        if skills.len() > MAX_SKILLS_ADVERTISED {
            sp.push_str(&format!(
                "- … {} more skills under .agents/skills — ask to list them\n",
                skills.len() - MAX_SKILLS_ADVERTISED
            ));
        }
        sp.pop(); // 去掉末行换行，保持段落整洁
    }
    if let Some(e) = extra {
        sp.push_str("\n\n# Additional instructions\n");
        sp.push_str(&e);
    }
    sp
}

fn sessions_dir(cwd: &Path) -> PathBuf {
    cwd.join(".crab").join("sessions")
}

pub fn latest_session(dir: &Path) -> Option<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    files.sort();
    files.pop()
}

/// 注入 Lessons 段：重放 `.crab/sessions` 全部会话的 Lesson 事件，最新在前，
/// 超预算截断（P0-1 纪律）。库不可读只警告——记忆是增强，不是启动条件。
pub fn with_lessons(system_prompt: String, cwd: &Path) -> String {
    match crab_core::lesson::load_library(&sessions_dir(cwd)) {
        Ok(mut lessons) => {
            lessons.reverse(); // load_library 产出日志序 → 最新在前
            match crab_core::lesson::render_section(&lessons) {
                Some(section) => format!("{system_prompt}{section}"),
                None => system_prompt,
            }
        }
        Err(e) => {
            eprintln!("[crab] lessons: load failed, injecting none: {e}");
            system_prompt
        }
    }
}

/// Assemble a ready-to-run agent.
///
/// The returned [`McpClient`]s are the live MCP children backing the MCP tools
/// registered in the agent's registry. The caller **must** keep them alive for as
/// long as the agent may call those tools, and **must** pass them to
/// [`shutdown_mcp`] before exiting — plain drop leaks the child processes.
///
/// `confirmer` is optional: if `None`, the default behavior is used
/// (--yolo, --print, or a simple terminal confirmer). Pass `Some(confirmer)`
/// to override, e.g., for the TUI's channel-based confirmer.
pub async fn build_agent(
    cfg: &AppConfig,
    continue_: bool,
    confirmer: Option<Confirmer>,
) -> Result<Startup> {
    let cwd = std::env::current_dir().context("cwd")?;
    let skills = crab_core::skills::discover(&cwd, &std::env::home_dir().unwrap_or_default());
    let system_prompt = with_lessons(build_system_prompt(&cwd, cfg.system.clone(), &skills), &cwd);

    // Loaded once: the provider resolves its credentials from it and the
    // `[mcp.*]` sections below decide which servers to start.
    let config =
        crab_core::config::Config::load_from(None).map_err(|e| anyhow::anyhow!("config: {e}"))?;

    let (provider, resolved): (Box<dyn Provider>, crab_core::config::ResolvedProvider) =
        resolve_provider(&config, cfg.provider.as_deref())?;

    // Permission routing (Q9): --yolo all-allow; --print auto-approve (no one to ask);
    // interactive uses the provided confirmer (TUI's channel-based one).
    let gate = if cfg.yolo {
        PermissionGate::yolo()
    } else if cfg.non_interactive {
        PermissionGate::auto_approve()
    } else if let Some(c) = confirmer {
        PermissionGate::with_confirmer(c)
    } else {
        // Fallback (shouldn't normally happen, but provide a safe default)
        PermissionGate::auto_deny()
    };
    let mut tools = register_all(SessionState::default(), gate.clone());
    // MCP servers come up before the session is created: a server that fails to
    // start is only ever a warning, never a reason not to start crab.
    let mcp_clients = attach_mcp_servers(
        &config,
        gate.clone(),
        &mut tools,
        resolved.mcp_allowlist.as_deref(),
    )
    .await;

    let dir = sessions_dir(&cwd);
    let session = if continue_ {
        let latest = latest_session(&dir).context("no prior session to continue")?;
        Session::load(&latest).with_context(|| format!("load {}", latest.display()))?
    } else {
        Session::create(&dir).context("create session")?
    };

    let session_entries_snapshot: Vec<crab_core::session::SessionEntry> = if continue_ {
        session.entries().to_vec()
    } else {
        Vec::new()
    };
    let context_used = if continue_ {
        // Deterministic replay: the last provider-reported prompt size is the
        // exact occupancy of the resumed conversation (meter 测量不改变系统).
        crab_core::meter::context_used(&session_entries_snapshot)
    } else {
        None
    };
    // Replay Compacted obs events so the resumed session rebuilds the same
    // request view the model saw before (日志即真相，视图可重建).
    let compactions = if continue_ {
        crab_core::compact::resolve(&session_entries_snapshot)
    } else {
        Vec::new()
    };
    // Display replay: the full-fidelity conversation (the log is never
    // rewritten, so this shows everything — including pre-compaction turns).
    let replay: Vec<crab_core::types::Message> = if continue_ {
        session_entries_snapshot
            .iter()
            .filter_map(|e| match e {
                crab_core::session::SessionEntry::Message { message, .. } => Some(message.clone()),
                _ => None,
            })
            .collect()
    } else {
        Vec::new()
    };
    let agent = Agent::new(
        provider,
        tools,
        session,
        AgentConfig {
            system_prompt,
            context_window: resolved.context_window,
            auto_compact_threshold: config.auto_compact_threshold(),
            compactions,
            mcp_allowlist: resolved.mcp_allowlist.clone(),
        },
    );
    Ok(Startup {
        agent,
        resolved,
        mcp_clients,
        gate,
        config,
        skills,
        context_used,
        replay,
        usage_totals: crab_core::meter::usage_totals(&session_entries_snapshot),
        cost: if continue_ {
            crate::metrics::session_cost(&session_entries_snapshot)
        } else {
            None
        },
    })
}

/// Politely shut down every MCP server: cancel each session (which reaps its
/// child process) while the tokio runtime is still alive. Call after dropping the
/// agent — its tool registry holds `Arc` clones of the clients, so `Arc::try_unwrap`
/// only succeeds once the agent is gone. A still-shared client is reported and
/// skipped: the process is exiting anyway.
pub async fn shutdown_mcp(clients: Vec<Arc<McpClient>>) {
    for client in clients {
        match Arc::try_unwrap(client) {
            Ok(client) => client.shutdown().await,
            Err(_) => eprintln!("[crab] mcp: client still shared at exit; child may leak"),
        }
    }
}

/// Build a provider for the given profile name, resolving credentials the same
/// way startup does. Used by the TUI's `/model` to swap models mid-session.
/// Returns the provider and its resolved config (for the status line).
pub fn resolve_provider(
    config: &crab_core::config::Config,
    name: Option<&str>,
) -> Result<(Box<dyn Provider>, crab_core::config::ResolvedProvider)> {
    match name {
        Some("mock") => Ok((
            Box::new(crab_core::provider::MockProvider::new(vec![vec![
                crab_core::stream::StreamEvent::TextDelta("mock response".into()),
                crab_core::stream::StreamEvent::StreamEnd {
                    reason: crab_core::types::StopReason::EndTurn,
                },
            ]])),
            crab_core::config::ResolvedProvider {
                base_url: String::new(),
                model: "mock".into(),
                api_key: String::new(),
                api: crab_core::provider::openai::OpenAiApi::ChatCompletions,
                // Mock has no profile to carry a window, but the env override
                // still applies (debugging auto-compaction with --provider mock).
                context_window: std::env::var("CRAB_CONTEXT_WINDOW")
                    .ok()
                    .and_then(|s| s.parse().ok()),
                provider_name: "mock".into(),
                mcp_allowlist: None,
            },
        )),
        _ => {
            let r =
                crab_core::config::resolve_credentials(config, name, &|k| std::env::var(k).ok())
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            let provider = Box::new(
                OpenAiProvider::new(r.base_url.clone(), r.api_key.clone(), r.model.clone())
                    .with_api(r.api),
            );
            Ok((provider, r))
        }
    }
}

/// Start (stdio) or connect to (remote HTTP) every enabled `[mcp.*]` server
/// and register its tools into `tools`.
///
/// Returns the live clients, which the caller must hold for the lifetime of the
/// run (see [`build_agent`]). Startup is best-effort by design: a connect or
/// `tools/list` failure warns on stderr and skips that server, so one broken
/// server cannot keep crab from starting.
///
/// Servers start in name order so the warnings a user sees are deterministic.
/// Which `[mcp.*]` servers to start, in deterministic name order. An
/// allowlist (from the provider profile) excludes everything else — excluded
/// servers are not even spawned, which matters when a server is expensive to
/// start or ships oversized tool schemas.
pub(crate) fn mcp_names_to_start<'a>(
    config: &'a crab_core::config::Config,
    allowlist: Option<&[String]>,
) -> Vec<&'a str> {
    let mut names: Vec<&str> = config.mcp.keys().map(String::as_str).collect();
    names.sort_unstable();
    match allowlist {
        Some(list) => names
            .into_iter()
            .filter(|n| list.iter().any(|a| a == n))
            .collect(),
        None => names,
    }
}

async fn attach_mcp_servers(
    config: &crab_core::config::Config,
    gate: PermissionGate,
    tools: &mut ToolRegistry,
    allowlist: Option<&[String]>,
) -> Vec<Arc<McpClient>> {
    let mut clients = Vec::new();

    for name in mcp_names_to_start(config, allowlist) {
        let srv = &config.mcp[name];
        if !srv.is_enabled() {
            continue;
        }
        let client = match McpClient::connect(name, srv, gate.clone()).await {
            Ok(client) => client,
            Err(e) => {
                eprintln!("[crab] mcp server '{name}': connect failed: {e} (skipped)");
                continue;
            }
        };
        let listed = match client.list_tools().await {
            Ok(listed) => listed,
            Err(e) => {
                eprintln!("[crab] mcp server '{name}': list_tools failed: {e} (skipped)");
                continue;
            }
        };
        // One Arc per server: every wrapper shares the same child process, so a
        // server with five tools is still one process, one session.
        let client = Arc::new(client);
        for meta in &listed {
            tools.register(Box::new(McpTool::new(client.clone(), name, meta)));
        }
        clients.push(client);
    }

    clients
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_names_to_start_filters_by_allowlist_before_any_spawn() {
        let toml_str = r#"
[mcp.rea]
command = "rea"
args = ["mcp"]

[mcp.brave-search]
command = "npx"
args = ["-y", "server-brave-search"]
"#;
        let config = crab_core::config::Config {
            ..toml::from_str(toml_str).unwrap()
        };
        // None = 全部（确定性排序）。
        assert_eq!(
            mcp_names_to_start(&config, None),
            vec!["brave-search", "rea"]
        );
        // allowlist 只保留列名的——被排除的根本不会被 spawn。
        assert_eq!(
            mcp_names_to_start(&config, Some(&["brave-search".to_string()])),
            vec!["brave-search"]
        );
        // 名单外的名字静默忽略（与 MCP spawn 的 best-effort 语义一致）。
        assert!(mcp_names_to_start(&config, Some(&["nope".to_string()])).is_empty());
    }

    #[test]
    fn system_prompt_includes_agents_md() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "# Rules\nAlways be terse.").unwrap();
        let sp = build_system_prompt(dir.path(), None, &[]);
        assert!(sp.contains("Always be terse"));
    }

    #[test]
    fn missing_agents_md_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        let sp = build_system_prompt(dir.path(), None, &[]);
        assert!(!sp.is_empty());
    }

    #[test]
    fn skills_section_present_when_skills_exist() {
        let dir = tempfile::tempdir().unwrap();
        let skill = crab_core::skills::Skill {
            name: "tdd".into(),
            description: "Test-driven development. Use when test-first.".into(),
            dir: dir.path().join("tdd"),
            skill_md: dir.path().join("tdd/SKILL.md"),
        };
        let sp = build_system_prompt(dir.path(), None, &[skill]);
        assert!(sp.contains("# Skills"));
        assert!(sp.contains("- tdd — Test-driven development. Use when test-first. (at "));
        assert!(sp.contains("tdd/SKILL.md)"));
    }

    #[test]
    fn no_skills_no_section() {
        let dir = tempfile::tempdir().unwrap();
        let sp = build_system_prompt(dir.path(), None, &[]);
        assert!(!sp.contains("# Skills"));
    }

    #[test]
    fn with_lessons_injects_replayed_lessons_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join(".crab").join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        for (name, text) in [("session-1.jsonl", "older"), ("session-2.jsonl", "newer")] {
            let line = serde_json::json!({
                "kind": "obs", "id": 1,
                "event": {"run_id": 0, "ts": 1, "obs": "lesson",
                          "kind": "fact", "text": text, "evidence": 0, "supersedes": null}
            });
            std::fs::write(sessions.join(name), format!("{line}\n")).unwrap();
        }
        let sp = with_lessons("BASE".to_string(), dir.path());
        assert!(sp.starts_with("BASE\n\n# Lessons"));
        // 最新在前：newer 的条目先出现。
        assert!(sp.contains("- [fact] newer\n- [fact] older"));
    }

    #[test]
    fn with_lessons_no_sessions_keeps_prompt_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let sp = with_lessons("BASE".to_string(), dir.path());
        assert_eq!(sp, "BASE");
    }

    #[test]
    fn skills_ads_truncated_with_overflow_hint() {
        let dir = tempfile::tempdir().unwrap();
        let skills: Vec<_> = (0..MAX_SKILLS_ADVERTISED + 3)
            .map(|i| crab_core::skills::Skill {
                name: format!("skill-{i:02}"),
                description: format!("desc {i}"),
                dir: dir.path().join(format!("s{i}")),
                skill_md: dir.path().join(format!("s{i}/SKILL.md")),
            })
            .collect();
        let sp = build_system_prompt(dir.path(), None, &skills);
        // 前 20 个照常广告。
        assert!(sp.contains("- skill-00 — desc 0"));
        assert!(sp.contains("- skill-19 — desc 19"));
        // 截断处提示剩余数量，而不是静默丢弃或撑爆。
        assert!(sp.contains("- … 3 more skills under .agents/skills — ask to list them"));
        assert!(!sp.contains("- skill-20"));
    }

    #[test]
    fn skills_at_exactly_the_cap_are_not_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let skills: Vec<_> = (0..MAX_SKILLS_ADVERTISED)
            .map(|i| crab_core::skills::Skill {
                name: format!("skill-{i:02}"),
                description: format!("desc {i}"),
                dir: dir.path().join(format!("s{i}")),
                skill_md: dir.path().join(format!("s{i}/SKILL.md")),
            })
            .collect();
        let sp = build_system_prompt(dir.path(), None, &skills);
        assert!(sp.contains("- skill-19 — desc 19"));
        assert!(!sp.contains("more skills"));
    }

    #[test]
    fn system_flag_appended() {
        let dir = tempfile::tempdir().unwrap();
        let sp = build_system_prompt(dir.path(), Some("extra rule".into()), &[]);
        assert!(sp.contains("extra rule"));
    }
}

#[cfg(test)]
mod mcp_wiring_tests {
    use super::*;
    use crab_core::config::Config;

    fn built_in_registry() -> ToolRegistry {
        register_all(SessionState::default(), PermissionGate::auto_approve())
    }

    /// The headline invariant: a server that cannot be started is warned about
    /// and skipped, never a reason to fail startup. The built-in tools a
    /// `--print` run depends on must all still be registered.
    #[tokio::test]
    async fn unspawnable_server_is_skipped_not_fatal() {
        let config = Config::from_toml(
            r#"
[mcp.broken]
command = "/nonexistent/crab-mcp-server-that-is-not-here"
"#,
        )
        .unwrap();
        let mut tools = built_in_registry();
        let clients =
            attach_mcp_servers(&config, PermissionGate::auto_approve(), &mut tools, None).await;

        assert!(clients.is_empty(), "a failed server must not be kept alive");
        for name in ["read", "write", "edit", "bash", "glob", "grep", "web_fetch"] {
            assert!(tools.contains(name), "missing built-in tool {name}");
        }
    }

    /// `enabled = false` must never even try to spawn the process.
    #[tokio::test]
    async fn disabled_server_is_not_spawned() {
        let config = Config::from_toml(
            r#"
[mcp.off]
command = "/nonexistent/never-spawned"
enabled = false
"#,
        )
        .unwrap();
        let mut tools = built_in_registry();
        let clients =
            attach_mcp_servers(&config, PermissionGate::auto_approve(), &mut tools, None).await;
        assert!(clients.is_empty());
    }

    /// No `[mcp.*]` sections at all: nothing to attach, no panic.
    #[tokio::test]
    async fn no_servers_configured_attaches_nothing() {
        let mut tools = built_in_registry();
        let clients = attach_mcp_servers(
            &Config::default(),
            PermissionGate::auto_approve(),
            &mut tools,
            None,
        )
        .await;
        assert!(clients.is_empty());
    }
}

#[cfg(test)]
mod prompt_tests {
    use super::*;

    #[test]
    fn base_prompt_teaches_freshness_gate() {
        let sp = build_system_prompt(std::path::Path::new("/nonexistent"), None, &[]);
        assert!(
            sp.to_lowercase().contains("read"),
            "must mention reading before editing"
        );
        assert!(sp.contains("edit") || sp.contains("Edit"));
        assert!(
            sp.contains("freshness") || sp.contains("haven't read"),
            "must explain the gate"
        );
    }
}
