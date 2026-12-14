use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum McpLoading {
    #[default]
    Eager,
    OnDemand,
}

/// Per-model overrides under `[providers.<name>.models.<model-id>]`.
/// Everything not overridden here (base_url, api_key, mcp_allowlist) is
/// shared with the provider profile.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct ModelProfile {
    pub context_window: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ProviderProfile {
    #[serde(default)]
    pub mcp_loading: McpLoading,
    pub mcp_schema_budget_bytes: Option<usize>,
    pub base_url: String,
    /// Default model. Selectable variants live in `models`; pick one with
    /// `--provider <name>:<model>` or `/model <name>:<model>`. May be
    /// omitted when `models` is declared — see [`Self::default_model`].
    #[serde(default)]
    pub model: Option<String>,
    pub api_key: Option<String>,
    /// Provider wire protocol. Defaults to `chat_completions`.
    #[serde(default)]
    pub api: Option<crate::provider::openai::OpenAiApi>,
    pub context_window: Option<u64>,
    /// Extra models this provider serves, keyed by model id. The default
    /// `model` does not need to be repeated here.
    #[serde(default)]
    pub models: HashMap<String, ModelProfile>,
    /// Only start these `[mcp.*]` servers for this profile (None = all).
    /// Providers with schema-size limits (e.g. Moonshot) can be kept working
    /// by excluding MCP servers that ship oversized tool schemas.
    #[serde(default)]
    pub mcp_allowlist: Option<Vec<String>>,
}

/// One `[mcp.<name>]` server. Exactly one transport must be configured:
/// `command` (stdio child process) or `url` (remote streamable HTTP endpoint).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct McpServerConfig {
    /// Operator-provided hint for choosing a server before connecting.
    pub summary: Option<String>,
    /// stdio transport: program to spawn.
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// Remote transport: streamable HTTP endpoint, e.g. `https://…/mcp`.
    #[serde(default)]
    pub url: Option<String>,
    /// Remote transport: extra HTTP headers sent with every request, e.g.
    /// `Authorization = "Bearer …"`. Headers the MCP transport owns
    /// (`Accept`, `Mcp-Session-Id`, …) are rejected at startup.
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Extra environment variables for the child process, e.g. the API key a
    /// server like Brave Search needs (`BRAVE_API_KEY`). These are added to the
    /// inherited environment, not instead of it. stdio-only; a remote server
    /// has no child process.
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
}

/// Which transport a server config selects, resolved from `command` vs `url`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransportKind {
    Stdio,
    Http,
}

impl McpServerConfig {
    /// Servers are enabled unless explicitly disabled (`enabled = false`).
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Resolve the transport, or explain why the config is ambiguous. Empty
    /// strings count as unset so `command = ""` doesn't silently shadow `url`.
    pub fn transport_kind(&self) -> Result<McpTransportKind, String> {
        let command = self
            .command
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty());
        let url = self.url.as_deref().map(str::trim).filter(|u| !u.is_empty());
        match (command, url) {
            (Some(_), None) => Ok(McpTransportKind::Stdio),
            (None, Some(_)) => Ok(McpTransportKind::Http),
            (Some(_), Some(_)) => {
                Err("`command` and `url` are mutually exclusive; set only one".into())
            }
            (None, None) => {
                Err("set `command` (stdio server) or `url` (remote HTTP server)".into())
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Config {
    pub default_provider: Option<String>,
    #[serde(default)]
    pub providers: HashMap<String, ProviderProfile>,
    #[serde(default)]
    pub mcp: std::collections::HashMap<String, McpServerConfig>,
    /// Auto-compact when the last prompt exceeds this fraction of the context
    /// window. Omitted = 0.8; 0 = disabled. Env CRAB_AUTO_COMPACT_THRESHOLD wins.
    #[serde(default)]
    pub auto_compact_threshold: Option<f64>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("bad config toml: {0}")]
    Parse(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl Config {
    pub fn from_toml(s: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(s).map_err(|e| ConfigError::Parse(e.to_string()))?;
        for (name, p) in &config.providers {
            if p.mcp_schema_budget_bytes.is_some_and(|n| n < 4096) {
                return Err(ConfigError::Parse(format!(
                    "providers.{name}.mcp_schema_budget_bytes must be at least 4096"
                )));
            }
        }
        Ok(config)
    }

    /// Effective auto-compaction threshold: env > config file > 0.8 default
    /// (0 = disabled).
    pub fn auto_compact_threshold(&self) -> f64 {
        resolve_threshold(
            self.auto_compact_threshold,
            std::env::var("CRAB_AUTO_COMPACT_THRESHOLD").ok(),
        )
    }

    /// Load from explicit path (tests) or default ~/.crab/config.toml. Missing file = empty.
    pub fn load_from(path: Option<&std::path::Path>) -> Result<Self, ConfigError> {
        let path = match path {
            Some(p) => p.to_path_buf(),
            None => {
                let home =
                    std::env::var_os("HOME").ok_or_else(|| ConfigError::Parse("no HOME".into()))?;
                std::path::Path::new(&home).join(".crab/config.toml")
            }
        };
        match std::fs::read_to_string(&path) {
            Ok(s) => Self::from_toml(&s),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(ConfigError::Io(e)),
        }
    }

    pub fn profile(&self, name: &str) -> Option<&ProviderProfile> {
        self.providers.get(name)
    }
}

impl ProviderProfile {
    /// All selectable model ids: the default `model` (when set) plus every
    /// `[providers.<name>.models.<id>]` key (sorted, deduplicated).
    pub fn known_models(&self) -> Vec<String> {
        let mut set: std::collections::BTreeSet<String> = self.model.iter().cloned().collect();
        set.extend(self.models.keys().cloned());
        set.into_iter().collect()
    }

    /// The model a bare `<name>` selector resolves to: the explicit `model`
    /// field, or — when it is omitted — the sole `models` entry. With several
    /// entries and no explicit default there is no deterministic pick, so
    /// None is returned and resolution asks for a `<name>:<model>` selector.
    pub fn default_model(&self) -> Option<String> {
        self.model.clone().or_else(|| {
            if self.models.len() == 1 {
                self.models.keys().next().cloned()
            } else {
                None
            }
        })
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedProvider {
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub api: crate::provider::openai::OpenAiApi,
    pub context_window: Option<u64>,
    pub provider_name: String,
    /// MCP servers to start for this profile (None = all enabled ones).
    pub mcp_allowlist: Option<Vec<String>>,
}

/// Threshold resolution: env wins over the config file; default 0.8.
/// Broken env values fall through to the file value (fail-soft).
fn resolve_threshold(file: Option<f64>, env: Option<String>) -> f64 {
    if let Some(s) = env
        && let Ok(v) = s.parse()
    {
        return v;
    }
    file.unwrap_or(0.8)
}

/// Synthesize final provider from config profile + env + CLI flag.
/// Priority: flag > default_provider; per-field env > profile; api_key required (except mock).
/// A provider name may carry a model suffix — `<name>:<model>` — selecting one
/// of the profile's `models` (or its default `model`); the suffix works in the
/// CLI flag and in `default_provider` alike. Model priority:
/// CRAB_MODEL env > `:model` suffix > profile `model`.
pub fn resolve_credentials(
    config: &Config,
    provider_name: Option<&str>,
    get_env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedProvider, crate::provider::ProviderError> {
    use crate::provider::ProviderError;

    if provider_name == Some("mock") {
        return Ok(ResolvedProvider {
            base_url: String::new(),
            model: "mock".into(),
            api_key: String::new(),
            api: crate::provider::openai::OpenAiApi::ChatCompletions,
            // Mock has no profile to carry a window, but the env override
            // still applies (debugging auto-compaction with --provider mock).
            context_window: get_env("CRAB_CONTEXT_WINDOW").and_then(|s| s.parse().ok()),
            provider_name: "mock".into(),
            mcp_allowlist: None,
        });
    }

    // Backward compat: empty config + no flag -> pure env (pre-config behavior).
    if config.providers.is_empty() && provider_name.is_none() {
        let api: crate::provider::openai::OpenAiApi = get_env("CRAB_API")
            .map(|s| s.parse())
            .transpose()
            .map_err(ProviderError::Network)?
            .unwrap_or_default();
        let (name, base, model) = api.defaults();
        let api_key = api
            .env(get_env, "API_KEY")
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                ProviderError::Network(format!(
                    "no API key: set CRAB_API_KEY / {}_API_KEY",
                    name.to_uppercase()
                ))
            })?;
        return Ok(ResolvedProvider {
            base_url: api.env(get_env, "BASE_URL").unwrap_or_else(|| base.into()),
            model: get_env("CRAB_MODEL").unwrap_or_else(|| model.into()),
            api_key,
            api,
            context_window: get_env("CRAB_CONTEXT_WINDOW").and_then(|s| s.parse().ok()),
            provider_name: name.into(),
            mcp_allowlist: None,
        });
    }

    let name = provider_name
        .map(String::from)
        .or_else(|| config.default_provider.clone())
        .unwrap_or_else(|| "openai".into());
    let (name, model_suffix) = match name.split_once(':') {
        Some((p, m)) => (p.to_string(), Some(m.to_string())),
        None => (name, None),
    };

    let profile = config.profile(&name).ok_or_else(|| {
        let mut avail: Vec<&str> = config.providers.keys().map(String::as_str).collect();
        avail.sort();
        ProviderError::Network(format!(
            "unknown provider '{name}'. available in ~/.crab/config.toml: {}{}",
            avail.join(", "),
            if avail.is_empty() {
                " (none; set CRAB_API_KEY env or add [providers.<name>])"
            } else {
                ""
            }
        ))
    })?;

    if let Some(m) = &model_suffix {
        let known = profile.known_models();
        if !known.iter().any(|k| k == m) {
            return Err(ProviderError::Network(format!(
                "unknown model '{m}' for provider '{name}'. available: {}",
                known.join(", ")
            )));
        }
    }

    let api = get_env("CRAB_API")
        .map(|s| s.parse())
        .transpose()
        .map_err(ProviderError::Network)?
        .or(profile.api)
        .unwrap_or_default();
    let base_url = api
        .env(get_env, "BASE_URL")
        .unwrap_or_else(|| profile.base_url.clone());
    let model = get_env("CRAB_MODEL")
        .or_else(|| model_suffix.clone())
        .or_else(|| profile.default_model())
        .ok_or_else(|| {
            ProviderError::Network(format!(
                "provider '{name}' has no default model: set `model` in the profile or \
                 select one with '{name}:<model>'. available: {}",
                profile.known_models().join(", ")
            ))
        })?;
    // Per-model context_window (from `[providers.<name>.models.<id>]`) beats
    // the profile-wide one when the resolved model has an entry.
    let context_window = get_env("CRAB_CONTEXT_WINDOW")
        .and_then(|s| s.parse().ok())
        .or_else(|| profile.models.get(&model).and_then(|m| m.context_window))
        .or(profile.context_window);
    let api_key = api
        .env(get_env, "API_KEY")
        .or_else(|| profile.api_key.clone())
        .filter(|k| !k.is_empty());
    // Local endpoints (localhost/127.0.0.1) commonly need no key — allow empty there.
    let is_local = base_url.contains("localhost") || base_url.contains("127.0.0.1");
    let api_key = match (api_key, is_local) {
        (Some(k), _) => k,
        (None, true) => String::new(),
        (None, false) => {
            return Err(ProviderError::Network(format!(
                "no API key for provider '{name}': set CRAB_API_KEY or api_key in the profile"
            )));
        }
    };

    Ok(ResolvedProvider {
        base_url,
        model,
        api_key,
        api,
        context_window,
        provider_name: name,
        mcp_allowlist: profile.mcp_allowlist.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_allowlist_parses_and_resolves_to_provider() {
        let toml_str = r#"
[providers.kimi]
base_url = "https://api.moonshot.cn/v1"
api_key = "sk-k"
model = "moonshot-v1-8k"
mcp_allowlist = ["brave-search"]
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let r = resolve_credentials(&config, Some("kimi"), &|_| None).unwrap();
        assert_eq!(r.mcp_allowlist, Some(vec!["brave-search".to_string()]));
        // 省略时默认为 None（全部 MCP server）。
        let toml_default = r#"
[providers.deepseek]
base_url = "https://api.deepseek.com/v1"
api_key = "sk-d"
model = "deepseek-chat"
"#;
        let config: Config = toml::from_str(toml_default).unwrap();
        let r = resolve_credentials(&config, Some("deepseek"), &|_| None).unwrap();
        assert_eq!(r.mcp_allowlist, None);
    }

    #[test]
    fn auto_compact_threshold_defaults_and_overrides() {
        let c = Config::from_toml("").unwrap();
        assert_eq!(c.auto_compact_threshold, None);
        assert_eq!(resolve_threshold(c.auto_compact_threshold, None), 0.8); // 默认
        let c = Config::from_toml("auto_compact_threshold = 0.5").unwrap();
        assert_eq!(resolve_threshold(c.auto_compact_threshold, None), 0.5);
        let c = Config::from_toml("auto_compact_threshold = 0").unwrap();
        assert_eq!(resolve_threshold(c.auto_compact_threshold, None), 0.0); // 显式关闭
        // env 优先；坏值 fail-soft 落到 file
        assert_eq!(resolve_threshold(Some(0.5), Some("0.9".into())), 0.9);
        assert_eq!(resolve_threshold(Some(0.5), Some("junk".into())), 0.5);
    }

    const TOML: &str = r#"
default_provider = "deepseek"

[providers.deepseek]
base_url = "https://api.deepseek.com/v1"
model = "deepseek-chat"
api_key = "sk-x"
context_window = 128000

[providers.local]
base_url = "http://localhost:8080/v1"
model = "qwen"
"#;

    #[test]
    fn parses_profiles() {
        let c = Config::from_toml(TOML).unwrap();
        assert_eq!(c.default_provider.as_deref(), Some("deepseek"));
        let d = c.profile("deepseek").unwrap();
        assert_eq!(d.base_url, "https://api.deepseek.com/v1");
        assert_eq!(d.model.as_deref(), Some("deepseek-chat"));
        assert_eq!(d.api_key.as_deref(), Some("sk-x"));
        assert_eq!(d.context_window, Some(128000));
        let l = c.profile("local").unwrap();
        assert_eq!(l.api_key, None);
        assert_eq!(l.context_window, None);
    }

    #[test]
    fn empty_string_is_empty_config() {
        let c = Config::from_toml("").unwrap();
        assert!(c.default_provider.is_none());
        assert!(c.profile("anything").is_none());
    }

    #[test]
    fn bad_toml_errors() {
        assert!(Config::from_toml("[[[invalid").is_err());
    }

    #[test]
    fn parses_mcp_servers() {
        let c = Config::from_toml(
            r#"
[mcp.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]

[mcp.off]
command = "some-server"
enabled = false
"#,
        )
        .unwrap();
        assert_eq!(c.mcp.len(), 2);

        let fs = c.mcp.get("filesystem").unwrap();
        assert_eq!(fs.command.as_deref(), Some("npx"));
        assert_eq!(fs.args.len(), 3);
        assert_eq!(fs.args[1], "@modelcontextprotocol/server-filesystem");
        assert!(fs.is_enabled());
        assert_eq!(fs.transport_kind(), Ok(McpTransportKind::Stdio));

        let off = c.mcp.get("off").unwrap();
        assert_eq!(off.command.as_deref(), Some("some-server"));
        assert!(off.args.is_empty());
        assert!(!off.is_enabled());
    }

    #[test]
    fn parses_remote_mcp_server() {
        let c = Config::from_toml(
            r#"
[mcp.linear]
url = "https://mcp.linear.app/mcp"
headers = { Authorization = "Bearer lin_api_..." }
"#,
        )
        .unwrap();

        let linear = c.mcp.get("linear").unwrap();
        assert_eq!(linear.url.as_deref(), Some("https://mcp.linear.app/mcp"));
        assert_eq!(
            linear.headers.get("Authorization").map(String::as_str),
            Some("Bearer lin_api_...")
        );
        assert!(linear.command.is_none());
        assert_eq!(linear.transport_kind(), Ok(McpTransportKind::Http));
    }

    /// A server must pick exactly one transport; both or neither is a config
    /// error surfaced at startup (as a skip warning), not a silent guess.
    #[test]
    fn transport_kind_rejects_ambiguous_configs() {
        let both = Config::from_toml(
            r#"
[mcp.bad]
command = "npx"
url = "https://example.com/mcp"
"#,
        )
        .unwrap();
        let err = both.mcp["bad"].transport_kind().unwrap_err();
        assert!(err.contains("mutually exclusive"), "got {err}");

        let neither = Config::from_toml("[mcp.empty]\nenabled = true\n").unwrap();
        let err = neither.mcp["empty"].transport_kind().unwrap_err();
        assert!(err.contains("`command`"), "got {err}");

        // Empty strings count as unset rather than selecting a broken transport.
        let empty = Config::from_toml("[mcp.e]\ncommand = \"\"\n").unwrap();
        assert!(empty.mcp["e"].transport_kind().is_err());
    }

    #[test]
    fn parses_mcp_server_env() {
        let c = Config::from_toml(
            r#"
[mcp.brave]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-brave-search"]
env = { BRAVE_API_KEY = "abc" }
"#,
        )
        .unwrap();

        let brave = c.mcp.get("brave").unwrap();
        assert_eq!(brave.env.len(), 1);
        assert_eq!(
            brave.env.get("BRAVE_API_KEY").map(String::as_str),
            Some("abc")
        );

        // Servers without an `env` table get an empty map, not a parse error.
        let fs = Config::from_toml(
            r#"
[mcp.filesystem]
command = "npx"
"#,
        )
        .unwrap();
        assert!(fs.mcp.get("filesystem").unwrap().env.is_empty());
    }

    #[test]
    fn no_mcp_section_is_empty() {
        let c = Config::from_toml("").unwrap();
        assert!(c.mcp.is_empty());
    }
}

#[cfg(test)]
mod resolve_tests {
    use super::*;
    use std::collections::HashMap;

    const TOML: &str = r#"
default_provider = "deepseek"

[providers.deepseek]
base_url = "https://api.deepseek.com/v1"
model = "deepseek-chat"
api_key = "sk-x"
context_window = 128000

[providers.local]
base_url = "http://localhost:8080/v1"
model = "qwen"
"#;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn flag_selects_profile() {
        let c = Config::from_toml(TOML).unwrap();
        let e = env(&[]);
        let r = resolve_credentials(&c, Some("local"), &|k| e.get(k).cloned()).unwrap();
        assert_eq!(r.base_url, "http://localhost:8080/v1");
        assert_eq!(r.provider_name, "local");
    }

    #[test]
    fn default_provider_when_no_flag() {
        let c = Config::from_toml(TOML).unwrap();
        let e = env(&[]);
        let r = resolve_credentials(&c, None, &|k| e.get(k).cloned()).unwrap();
        assert_eq!(r.provider_name, "deepseek");
        assert_eq!(r.api_key, "sk-x");
    }

    #[test]
    fn env_overrides_profile_key() {
        let c = Config::from_toml(TOML).unwrap();
        let e = env(&[("CRAB_API_KEY", "sk-env-override")]);
        let r = resolve_credentials(&c, None, &|k| e.get(k).cloned()).unwrap();
        assert_eq!(r.api_key, "sk-env-override");
    }

    #[test]
    fn profile_without_key_falls_back_to_env() {
        let c = Config::from_toml(TOML).unwrap();
        let e = env(&[("CRAB_API_KEY", "sk-env")]);
        let r = resolve_credentials(&c, Some("local"), &|k| e.get(k).cloned()).unwrap();
        assert_eq!(r.api_key, "sk-env");
    }

    #[test]
    fn unknown_profile_lists_available() {
        let c = Config::from_toml(TOML).unwrap();
        let e = env(&[]);
        let err = resolve_credentials(&c, Some("nope"), &|k| e.get(k).cloned()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("nope"));
        assert!(msg.contains("deepseek") && msg.contains("local"));
    }

    const TOML_MULTI: &str = r#"
default_provider = "deepseek"

[providers.deepseek]
base_url = "https://api.deepseek.com/v1"
model = "deepseek-flash"
api_key = "sk-x"
context_window = 128000

[providers.deepseek.models.deepseek-chat]
context_window = 64000

[providers.deepseek.models.deepseek-reasoner]
"#;

    #[test]
    fn parses_models_map() {
        let c = Config::from_toml(TOML_MULTI).unwrap();
        let p = c.profile("deepseek").unwrap();
        assert_eq!(p.models.len(), 2);
        assert_eq!(
            p.models.get("deepseek-chat").unwrap().context_window,
            Some(64000)
        );
        assert_eq!(
            p.models.get("deepseek-reasoner").unwrap().context_window,
            None
        );
        assert_eq!(
            p.known_models(),
            vec!["deepseek-chat", "deepseek-flash", "deepseek-reasoner"]
        );
        // 未声明 models 的 provider：known_models 只有默认 model。
        let c = Config::from_toml(TOML).unwrap();
        assert_eq!(c.profile("local").unwrap().known_models(), vec!["qwen"]);
    }

    #[test]
    fn colon_suffix_selects_model() {
        let c = Config::from_toml(TOML_MULTI).unwrap();
        let e = env(&[]);
        let r = resolve_credentials(&c, Some("deepseek:deepseek-chat"), &|k| e.get(k).cloned())
            .unwrap();
        assert_eq!(r.provider_name, "deepseek");
        assert_eq!(r.model, "deepseek-chat");
        // 默认 model 不带后缀时不变。
        let r = resolve_credentials(&c, Some("deepseek"), &|k| e.get(k).cloned()).unwrap();
        assert_eq!(r.model, "deepseek-flash");
        // 后缀也可以指向默认 model 本身。
        let r = resolve_credentials(&c, Some("deepseek:deepseek-flash"), &|k| e.get(k).cloned())
            .unwrap();
        assert_eq!(r.model, "deepseek-flash");
    }

    #[test]
    fn colon_suffix_works_in_default_provider() {
        let c = Config::from_toml(
            "default_provider = \"deepseek:deepseek-reasoner\"\n\
             [providers.deepseek]\n\
             base_url = \"https://api.deepseek.com/v1\"\n\
             model = \"deepseek-flash\"\n\
             api_key = \"sk-x\"\n\
             [providers.deepseek.models.deepseek-reasoner]\n",
        )
        .unwrap();
        let e = env(&[]);
        let r = resolve_credentials(&c, None, &|k| e.get(k).cloned()).unwrap();
        assert_eq!(r.model, "deepseek-reasoner");
    }

    #[test]
    fn per_model_context_window_overrides_profile() {
        let c = Config::from_toml(TOML_MULTI).unwrap();
        let e = env(&[]);
        let r = resolve_credentials(&c, Some("deepseek:deepseek-chat"), &|k| e.get(k).cloned())
            .unwrap();
        assert_eq!(r.context_window, Some(64000)); // models 条目的覆盖
        let r = resolve_credentials(&c, Some("deepseek:deepseek-reasoner"), &|k| {
            e.get(k).cloned()
        })
        .unwrap();
        assert_eq!(r.context_window, Some(128000)); // 条目无覆盖 → 落回 profile
        let r = resolve_credentials(&c, Some("deepseek"), &|k| e.get(k).cloned()).unwrap();
        assert_eq!(r.context_window, Some(128000)); // 默认 model 无条目 → profile
        // env 仍然最高优先。
        let e = env(&[("CRAB_CONTEXT_WINDOW", "4096")]);
        let r = resolve_credentials(&c, Some("deepseek:deepseek-chat"), &|k| e.get(k).cloned())
            .unwrap();
        assert_eq!(r.context_window, Some(4096));
    }

    #[test]
    fn unknown_model_lists_available() {
        let c = Config::from_toml(TOML_MULTI).unwrap();
        let e = env(&[]);
        let err =
            resolve_credentials(&c, Some("deepseek:nope"), &|k| e.get(k).cloned()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("nope"));
        assert!(msg.contains("deepseek-chat") && msg.contains("deepseek-flash"));
        // 空后缀（"deepseek:"）同样报错而不是静默当默认。
        assert!(resolve_credentials(&c, Some("deepseek:"), &|k| e.get(k).cloned()).is_err());
    }

    #[test]
    fn models_only_single_entry_becomes_default() {
        // model 字段省略 + 单个 models 条目：该条目自动成为默认，
        // 裸选择器和显式后缀解析到同一个模型。
        let c = Config::from_toml(
            "[providers.fusiongate]\n\
             base_url = \"http://localhost:8080/v1\"\n\
             api_key = \"sk-x\"\n\
             [providers.fusiongate.models.\"openai/gpt-6-luna\"]\n\
             context_window = 1048576\n",
        )
        .unwrap();
        let e = env(&[]);
        let r = resolve_credentials(&c, Some("fusiongate"), &|k| e.get(k).cloned()).unwrap();
        assert_eq!(r.model, "openai/gpt-6-luna");
        assert_eq!(r.context_window, Some(1048576));
        let r = resolve_credentials(&c, Some("fusiongate:openai/gpt-6-luna"), &|k| {
            e.get(k).cloned()
        })
        .unwrap();
        assert_eq!(r.model, "openai/gpt-6-luna");
    }

    #[test]
    fn models_only_multi_entry_needs_explicit_selector() {
        // 多个 models 条目且无 model 字段：没有可确定的默认——裸选择器
        // 报错并列出可选模型，显式后缀正常工作。
        let c = Config::from_toml(
            "[providers.fg]\n\
             base_url = \"http://localhost:8080/v1\"\n\
             api_key = \"sk-x\"\n\
             [providers.fg.models.a]\n\
             [providers.fg.models.b]\n",
        )
        .unwrap();
        let e = env(&[]);
        let err = resolve_credentials(&c, Some("fg"), &|k| e.get(k).cloned()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("no default model"), "{msg}");
        assert!(msg.contains('a') && msg.contains('b'), "{msg}");
        let r = resolve_credentials(&c, Some("fg:b"), &|k| e.get(k).cloned()).unwrap();
        assert_eq!(r.model, "b");
        // env 也能提供默认。
        let e = env(&[("CRAB_MODEL", "a")]);
        let r = resolve_credentials(&c, Some("fg"), &|k| e.get(k).cloned()).unwrap();
        assert_eq!(r.model, "a");
    }

    #[test]
    fn env_model_wins_over_suffix() {
        let c = Config::from_toml(TOML_MULTI).unwrap();
        let e = env(&[("CRAB_MODEL", "deepseek-reasoner")]);
        let r = resolve_credentials(&c, Some("deepseek:deepseek-chat"), &|k| e.get(k).cloned())
            .unwrap();
        assert_eq!(r.model, "deepseek-reasoner");
        // env 覆盖的 model 若命中 models 条目，同样吃到 per-model 覆盖。
        let e = env(&[("CRAB_MODEL", "deepseek-chat")]);
        let r = resolve_credentials(&c, Some("deepseek"), &|k| e.get(k).cloned()).unwrap();
        assert_eq!(r.context_window, Some(64000));
    }

    #[test]
    fn no_config_falls_back_to_env_only() {
        let c = Config::default();
        let e = env(&[
            ("CRAB_API_KEY", "sk-env"),
            ("CRAB_BASE_URL", "http://x/v1"),
            ("CRAB_MODEL", "m"),
        ]);
        let r = resolve_credentials(&c, None, &|k| e.get(k).cloned()).unwrap();
        assert_eq!(r.base_url, "http://x/v1");
        assert_eq!(r.model, "m");
        assert_eq!(r.provider_name, "openai");
        assert_eq!(r.api, crate::provider::openai::OpenAiApi::ChatCompletions);
    }

    #[test]
    fn responses_api_resolves_from_profile_and_env() {
        let c = Config::from_toml(
            "[providers.openai]\n\
             base_url = \"https://api.openai.com/v1\"\n\
             model = \"gpt-test\"\n\
             api_key = \"sk-x\"\n\
             api = \"responses\"\n",
        )
        .unwrap();
        let r = resolve_credentials(&c, Some("openai"), &|_| None).unwrap();
        assert_eq!(r.api, crate::provider::openai::OpenAiApi::Responses);

        let e = env(&[("CRAB_API", "chat_completions")]);
        let r = resolve_credentials(&c, Some("openai"), &|k| e.get(k).cloned()).unwrap();
        assert_eq!(r.api, crate::provider::openai::OpenAiApi::ChatCompletions);

        let c = Config::default();
        let e = env(&[("CRAB_API_KEY", "sk-env"), ("CRAB_API", "responses")]);
        let r = resolve_credentials(&c, None, &|k| e.get(k).cloned()).unwrap();
        assert_eq!(r.api, crate::provider::openai::OpenAiApi::Responses);
    }

    #[test]
    fn anthropic_credentials_are_protocol_specific() {
        let e = env(&[
            ("CRAB_API", "anthropic_messages"),
            ("ANTHROPIC_API_KEY", "claude-key"),
            ("OPENAI_API_KEY", "other-key"),
            ("OPENAI_BASE_URL", "https://other.invalid"),
        ]);
        let r = resolve_credentials(&Config::default(), None, &|k| e.get(k).cloned()).unwrap();
        assert_eq!(r.base_url, "https://api.anthropic.com/v1");
        assert_eq!(r.api_key, "claude-key");
        let c = Config::from_toml(
            r#"[providers.claude]
            api = "messages"
            model = "claude-test"
            base_url = "https://gateway.invalid/v1"
        "#,
        )
        .unwrap();
        let r = resolve_credentials(&c, Some("claude"), &|k| {
            (k != "CRAB_API").then(|| e.get(k).cloned()).flatten()
        })
        .unwrap();
        assert_eq!(r.base_url, "https://gateway.invalid/v1");
        assert_eq!(r.api_key, "claude-key");
    }

    #[test]
    fn invalid_api_protocol_is_an_error() {
        let c = Config::default();
        let e = env(&[("CRAB_API_KEY", "sk-env"), ("CRAB_API", "invalid")]);
        let err = resolve_credentials(&c, None, &|k| e.get(k).cloned()).unwrap_err();
        assert!(err.to_string().contains("chat_completions"));
        assert!(
            Config::from_toml(
                "[providers.openai]\nbase_url=\"http://localhost:1234/v1\"\napi=\"invalid\""
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod loading_tests {
    use super::*;
    #[test]
    fn loading_is_opt_in_and_budget_is_validated() {
        let parse = |fields: &str| {
            Config::from_toml(&format!(
                "[providers.p]\nbase_url='http://localhost'\n{fields}"
            ))
        };
        assert_eq!(
            parse("").unwrap().providers["p"].mcp_loading,
            McpLoading::Eager
        );
        assert_eq!(
            parse("mcp_loading='on_demand'").unwrap().providers["p"].mcp_loading,
            McpLoading::OnDemand
        );
        assert!(parse("mcp_loading='unknown'").is_err());
        assert!(parse("mcp_schema_budget_bytes=4095").is_err());
    }
}
