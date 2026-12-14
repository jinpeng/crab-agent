//! Per-agent MCP connections and per-run schema selection. Agent serializes tool
//! calls, so a mutable manager also serializes first connection and listing.
use crate::config::{McpLoading, McpServerConfig, ProviderProfile};
use crate::gate::PermissionGate;
use crate::mcp::{McpClient, McpTool};
use crate::provider::openai::OpenAiApi;
use crate::tool::{Tool, ToolError};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

pub(crate) const SEARCH: &str = "mcp_search";
const LIMIT: usize = 2048;
const MAX_SEARCHES: usize = 6;
const MAX_ACTIVE: usize = 6;
const PAGE: usize = 5;
const WAIT: Duration = Duration::from_secs(10);

struct Catalog {
    client: Arc<McpClient>,
    tools: BTreeMap<String, rmcp::model::Tool>,
    version: u64,
}

impl Catalog {
    async fn close(self) {
        if let Ok(client) = Arc::try_unwrap(self.client) {
            client.shutdown().await;
        }
    }
}

pub struct McpManager {
    servers: BTreeMap<String, McpServerConfig>,
    gate: PermissionGate,
    api: OpenAiApi,
    budget: usize,
    loading: McpLoading,
    entry: Option<Value>,
    live: BTreeMap<String, Catalog>,
    failed: BTreeMap<String, Instant>,
    version: u64,
    epoch: u128,
}

#[derive(Default)]
pub(crate) struct Selection {
    // Full wire name -> catalog generation. Never restored from history.
    active: BTreeMap<String, u64>,
    searches: usize,
    skipped: usize,
    connect_ms: u64,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Search {
    server: Option<String>,
    query: String,
    cursor: Option<String>,
    replace: bool,
}

fn short(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(120).collect()
}

fn schema(name: &str, meta: &rmcp::model::Tool) -> Value {
    json!({"name":name,"description":meta.description.as_deref().unwrap_or("MCP tool"),
          "parameters":meta.schema_as_json_value()})
}

fn score(query: &str, name: &str, description: &str) -> u8 {
    if query.is_empty() {
        return 1;
    }
    let full = name.to_lowercase();
    let local = full.split_once("__").map_or(full.as_str(), |(_, n)| n);
    if full == query || local == query {
        return 5;
    }
    if local.starts_with(query) {
        return 4;
    }
    let terms = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    if terms.is_empty() {
        return 0;
    }
    if terms.iter().all(|s| local.contains(s)) {
        return 3;
    }
    let desc = description.to_lowercase();
    if terms.iter().all(|s| local.contains(s) || desc.contains(s)) {
        2
    } else {
        0
    }
}

impl McpManager {
    /// Only enabled, allowlisted configs enter this manager.
    pub async fn new(
        servers: BTreeMap<String, McpServerConfig>,
        gate: PermissionGate,
        api: OpenAiApi,
        profile: Option<&ProviderProfile>,
    ) -> Self {
        let mut manager = Self {
            servers,
            gate,
            api,
            loading: profile.map(|p| p.mcp_loading).unwrap_or_default(),
            budget: profile
                .and_then(|p| p.mcp_schema_budget_bytes)
                .unwrap_or(32768),
            entry: None,
            live: BTreeMap::new(),
            failed: BTreeMap::new(),
            version: 0,
            epoch: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        };
        manager.servers.retain(|name, cfg| {
            let valid = !name.is_empty()
                && !name.contains("__")
                && name.len() <= 128
                && !name.chars().any(char::is_control);
            if !valid {
                eprintln!("[crab] skipping invalid MCP server name");
            }
            valid
                && cfg.is_enabled()
                && profile
                    .and_then(|p| p.mcp_allowlist.as_ref())
                    .is_none_or(|list| list.contains(name))
        });
        if manager.loading == McpLoading::Eager {
            for name in manager.servers.keys().cloned().collect::<Vec<_>>() {
                if let Err(err) = manager.ensure(&name, &CancellationToken::new()).await {
                    eprintln!("[crab] mcp server '{name}': {err} (skipped)");
                }
            }
        } else if !manager.servers.is_empty() {
            manager.entry = Some(manager.search_schema());
        }
        manager
    }

    pub fn connected_count(&self) -> usize {
        self.live.len()
    }

    pub async fn shutdown(&mut self) {
        for (_, catalog) in std::mem::take(&mut self.live) {
            catalog.close().await;
        }
    }

    fn cost(&self, tool: &Value) -> usize {
        // One separator per added tool after the built-ins.
        self.api.wire_tool(tool).to_string().len() + 1
    }

    fn search_schema(&self) -> Value {
        let mut entry = json!({"name":SEARCH,"parameters":{"type":"object","additionalProperties":false,"properties":{
            "server":{"type":"string"},"query":{"type":"string","maxLength":256},
            "cursor":{"type":"string"},"replace":{"type":"boolean"}
        }}});
        let mut desc = String::from(
            "Discover external tools. Omit server to list servers; specify server to browse. Add query (keywords or exact tool name) to activate up to 3 matches for the next request in this turn. Call activated tools by native name only after search returns. Repeat with cursor for more. Set replace=true to clear previous selection. Servers:",
        );
        for (name, cfg) in &self.servers {
            let hint = short(cfg.summary.as_deref().unwrap_or(""));
            let next = format!("{desc} {name} {hint};");
            entry["description"] = json!(next);
            if self.cost(&entry) > LIMIT - 32 {
                desc.push_str(" (more via list)");
                break;
            }
            desc = next;
        }
        entry["description"] = json!(desc);
        entry
    }

    async fn ensure(&mut self, name: &str, abort: &CancellationToken) -> Result<(), String> {
        let cfg = self
            .servers
            .get(name)
            .ok_or("unknown or excluded MCP server")?;
        if abort.is_cancelled() {
            return Err("cancelled".into());
        }
        if self.live.get(name).is_some_and(|c| !c.client.is_closed()) {
            return Ok(());
        }
        if let Some(old) = self.live.remove(name) {
            old.close().await;
        }
        if self
            .failed
            .get(name)
            .is_some_and(|t| t.elapsed() < Duration::from_secs(30))
        {
            return Err("MCP unavailable, retry after cooldown".into());
        }
        let result = self.open(name, cfg, abort).await;
        match result {
            Ok((client, tools)) => {
                self.version += 1;
                self.live.insert(
                    name.into(),
                    Catalog {
                        client: Arc::new(client),
                        tools,
                        version: self.version,
                    },
                );
                self.failed.remove(name);
                Ok(())
            }
            Err(err) => {
                if !abort.is_cancelled() {
                    self.failed.insert(name.into(), Instant::now());
                }
                Err(err)
            }
        }
    }

    async fn open(
        &self,
        name: &str,
        cfg: &McpServerConfig,
        abort: &CancellationToken,
    ) -> Result<(McpClient, BTreeMap<String, rmcp::model::Tool>), String> {
        let client = tokio::select! {
            _ = abort.cancelled() => return Err("cancelled".into()),
            result = timeout(WAIT, McpClient::connect(name, cfg, self.gate.clone())) => {
                result.map_err(|_| "MCP connection timed out")?
                    .map_err(|_| "MCP connection failed")?
            }
        };
        let listed = tokio::select! {
            _ = abort.cancelled() => Err("cancelled"),
            result = timeout(WAIT, client.list_tools()) => {
                result.map_err(|_| "MCP listing timed out")
                    .and_then(|r| r.map_err(|_| "MCP listing failed"))
            }
        };
        let items = match listed {
            Ok(items) => items,
            Err(e) => {
                client.shutdown().await;
                return Err(e.into());
            }
        };
        let mut tools = BTreeMap::new();
        for item in items {
            let full = format!("{name}__{}", item.name);
            if item.name.is_empty()
                || full.chars().any(char::is_control)
                || tools.insert(full, item).is_some()
            {
                client.shutdown().await;
                return Err("invalid or duplicate MCP tool name".into());
            }
        }
        Ok((client, tools))
    }

    pub(crate) fn schemas(&self, selection: &Selection) -> Vec<Value> {
        let mut result = Vec::new();
        if let Some(entry) = &self.entry
            && selection.searches < MAX_SEARCHES
        {
            result.push(entry.clone());
        }
        for catalog in self.live.values() {
            if catalog.client.is_closed() {
                continue;
            }
            for (name, meta) in &catalog.tools {
                if self.loading == McpLoading::Eager
                    || selection.active.get(name) == Some(&catalog.version)
                {
                    result.push(schema(name, meta));
                }
            }
        }
        result
    }

    pub(crate) async fn invoke(
        &self,
        name: &str,
        args: Value,
        generation: u64,
    ) -> Result<String, ToolError> {
        let (server, _) = name
            .split_once("__")
            .ok_or_else(|| ToolError::UnknownTool(name.into()))?;
        let catalog = self
            .live
            .get(server)
            .filter(|c| c.version <= generation && !c.client.is_closed())
            .ok_or_else(|| ToolError::Exec("MCP session changed, search again".into()))?;
        let meta = catalog
            .tools
            .get(name)
            .ok_or_else(|| ToolError::UnknownTool(name.into()))?;
        McpTool::new(catalog.client.clone(), server, meta)
            .execute(args)
            .await
    }

    pub(crate) fn stats(
        &self,
        extra: &[Value],
        selection: &Selection,
    ) -> Option<crate::obs::ObsBody> {
        self.entry.as_ref()?;
        Some(crate::obs::ObsBody::McpDiscovery {
            servers: self.servers.len(),
            connected: self.live.len(),
            catalog_tools: self.live.values().map(|c| c.tools.len()).sum(),
            advertised: extra.iter().filter(|s| s["name"] != SEARCH).count(),
            schema_bytes: extra.iter().map(|s| self.cost(s)).sum(),
            skipped: selection.skipped,
            connect_ms: selection.connect_ms,
        })
    }

    pub(crate) fn generation(&self) -> u64 {
        self.version
    }

    pub(crate) async fn search(
        &mut self,
        args: Value,
        selection: &mut Selection,
        first: bool,
        abort: &CancellationToken,
    ) -> Result<String, String> {
        if self.entry.is_none() || selection.searches >= MAX_SEARCHES {
            return Err("MCP discovery unavailable or limit reached".into());
        }
        selection.searches += 1;
        let req: Search =
            serde_json::from_value(args).map_err(|_| "invalid mcp_search arguments")?;
        let query = req.query.trim().to_lowercase();
        if query.chars().count() > 256 {
            return Err("query too long".into());
        }
        if req.replace && (!first || query.is_empty() || req.server.is_none()) {
            return Err("replace requires the first search in this batch, server and query".into());
        }
        if let Some(server) = &req.server {
            let start = Instant::now();
            let result = self.ensure(server, abort).await;
            selection.connect_ms += start.elapsed().as_millis() as u64;
            result?;
        }
        self.page(req, &query, selection)
    }

    fn page(&self, req: Search, query: &str, selection: &mut Selection) -> Result<String, String> {
        let mut rows = Vec::new();
        let mut version = 0;
        if let Some(server) = &req.server {
            let catalog = &self.live[server];
            version = catalog.version;
            for (name, meta) in &catalog.tools {
                let desc = meta.description.as_deref().unwrap_or("");
                let rank = score(query, name, desc);
                if rank > 0 {
                    rows.push((rank, name.as_str(), desc));
                }
            }
            rows.sort_by_key(|(rank, _, _)| std::cmp::Reverse(*rank));
        } else {
            if !query.is_empty() {
                return Err("select a server first".into());
            }
            for (name, cfg) in &self.servers {
                rows.push((1, name.as_str(), cfg.summary.as_deref().unwrap_or("")));
            }
        }
        let key = crate::obs::digest(&json!([req.server, query, version, self.epoch]));
        let offset = match req.cursor {
            None => 0,
            Some(c) => c
                .strip_prefix(&format!("{key}:"))
                .and_then(|s| s.parse::<usize>().ok())
                .filter(|n| *n < rows.len())
                .ok_or("expired cursor, search again")?,
        };
        if req.replace {
            selection.active.clear();
        }
        selection.active.retain(|name, v| {
            name.split_once("__")
                .and_then(|(s, _)| self.live.get(s))
                .is_some_and(|c| c.version == *v && !c.client.is_closed())
        });
        let base = self.cost(self.entry.as_ref().expect("search enabled"));
        let mut used = base
            + selection
                .active
                .keys()
                .map(|name| {
                    let (server, _) = name.split_once("__").unwrap();
                    self.cost(&schema(name, &self.live[server].tools[name]))
                })
                .sum::<usize>();
        let mut matches = Vec::new();
        let mut added = 0;
        for &(_, name, desc) in rows.iter().skip(offset).take(PAGE) {
            let mut item = json!({"name":name,"summary":short(desc)});
            // Leave room for state, byte counts and cursor. Never split JSON.
            if item.to_string().len() > 800 {
                item["summary"] = json!("");
            }
            if name.len() > 256 {
                item = json!({"state":"name_too_long"});
            }
            if json!(matches).to_string().len() + item.to_string().len() + 192 > LIMIT {
                break;
            }
            if let Some(server) = &req.server
                && !query.is_empty()
                && name.len() <= 256
            {
                let bytes = self.cost(&schema(name, &self.live[server].tools[name]));
                let state = if selection.active.contains_key(name) {
                    "active"
                } else if base + bytes > self.budget {
                    item["required_bytes"] = json!(base + bytes);
                    item["budget"] = json!(self.budget);
                    selection.skipped += 1;
                    "schema_too_large"
                } else if added >= 3 {
                    "candidate"
                } else if selection.active.len() >= MAX_ACTIVE || used + bytes > self.budget {
                    selection.skipped += 1;
                    "budget_full"
                } else {
                    selection.active.insert(name.into(), version);
                    added += 1;
                    used += bytes;
                    "active"
                };
                item["state"] = json!(state);
            }
            matches.push(item);
        }
        let next = offset + matches.len();
        let mut result =
            json!({"matches":matches,"next":(next<rows.len()).then(||format!("{key}:{next}"))});
        if rows.is_empty() {
            result["hint"] = json!("No matches. Browse with an empty query.");
        }
        let text = result.to_string();
        debug_assert!(text.len() <= LIMIT);
        Ok(text)
    }
}

#[cfg(test)]
mod tests;
