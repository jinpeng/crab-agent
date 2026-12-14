<p align="center">
  <img src="docs/assets/logo.png" alt="crab — a coding agent for the terminal" width="520">
</p>

# crab

`crab` is a coding agent for the terminal, written in Rust. It is inspired by
**pi**: it borrows the concept model (an agent loop, a session log, tool
descriptions that live next to the tool), but it is its own thing — its own
format and its own extension mechanism, with no attempt at compatibility.

It is a small single binary that starts fast, so you can put it in a pipe, wire
it into a script, or just open it and type.

Design decisions (and the reasoning behind them) live in [DESIGN.md](DESIGN.md).
This file is the user-facing manual. For how crab was built — including the fact that
much of it was written by crab itself — see [STORY.md](STORY.md).

## Install

Precompiled binaries, no Rust toolchain needed (macOS arm64, Linux x86_64/arm64):

```sh
curl -fsSL https://raw.githubusercontent.com/jinpeng/crab-agent/main/install.sh | sh
```

This is a *managed install* (same scheme as the pi coding agent): every
version lands side-by-side under `~/.crab/install/releases/<ver>/`, a small
launcher at `~/.crab/bin/crab` resolves the current one at every start, and
`~/.local/bin/crab` symlinks to it (add `~/.local/bin` to your PATH if it is
not already there). Downloads are verified against the release's
`SHA256SUMS`. Re-running the installer installs the latest release;
`CRAB_VERSION=0.4.0 sh install.sh` pins one.

```sh
crab update    # self-update a managed install to the latest release
```

`crab update` only touches managed installs; it refuses (with instructions)
for `cargo install` builds. To uninstall:

```sh
CRAB_UNINSTALL=1 sh install.sh   # removes binaries; keeps config, sessions, metrics
```

Or build from source with Cargo:

```sh
cargo install --path crates/crab-cli
```

That installs a binary named `crab`. You need a Rust toolchain — the workspace
pins one in `rust-toolchain.toml` (rustfmt + clippy included). Two gotchas:
re-installing the same version needs `cargo install --force --path crates/crab-cli`,
and building from git (`cargo install --git …`) re-resolves all dependencies
from crates.io — it needs network even when a local build works.

## Quickstart

Point `crab` at a model with an API key:

```sh
export CRAB_API_KEY=sk-...
```

`OPENAI_API_KEY` also works if `CRAB_API_KEY` is unset. With no config file at
all, `crab` talks to an OpenAI-compatible endpoint (`https://api.openai.com/v1`,
model `gpt-4o-mini`); override with `CRAB_BASE_URL` / `CRAB_MODEL`.

Run once and print the final response:

```sh
crab --print "explain what this repo does"
```

Or start the interactive session:

```sh
crab
```

The prompt is `crab> `. Type `/` to browse slash commands with descriptions
(↑↓ to choose, Enter to complete, Esc to dismiss — after `/model ` and
`/skill:` the hint completes arguments too). ↑/↓ at the prompt recall
previously submitted inputs (oldest-first with ↑; ↓ past the newest entry
restores the draft you had typed). A line starting with `!` turns the input
box green and runs as a local shell command on Enter — it never reaches the
model; output lands in the transcript like a tool result. The transcript
supports pi-style copy: drag to select, release to copy (pbcopy on macOS,
OSC52 elsewhere). Slash commands:

| command | effect |
| --- | --- |
| `/quit` (or `/exit`, `/q`) | leave |
| `/yolo` | toggle allow-all: auto-approve every tool call for the rest of the session |
| `/model <name>` | switch to the named provider profile from `~/.crab/config.toml` |
| `/models` | open a picker to choose a profile with ↑↓/Enter (each row shows the model behind the profile) |
| `/skill:<name> [args]` | inject a discovered skill's instructions as a user message |
| `/skills` | open a picker listing discovered skills; fills `/skill:<name>` into the input |
| `/compact` | compact the conversation now (shed old tool results; summarize if needed) |
| `/update` | self-update a managed install to the latest release (refuses for cargo builds) |

While the agent is running, **Ctrl-C aborts the current run** (it does not exit
`crab` — the text and tool results produced so far are kept on disk). A Ctrl-C
at an idle prompt just clears the input line.

`--print` is non-interactive: there is nobody to answer a confirmation, so tool
calls are auto-approved (see [Permissions](#permissions)).

## Configuration

`crab` reads `~/.crab/config.toml`. A missing file is fine — it just means "use
environment variables only". The shape:

```toml
default_provider = "deepseek"

[providers.deepseek]
base_url = "https://api.deepseek.com/v1"
model = "deepseek-chat"
api_key = "sk-..."          # optional if CRAB_API_KEY / OPENAI_API_KEY is set
context_window = 128000

[providers.local]
base_url = "http://localhost:8080/v1"
model = "qwen"

auto_compact_threshold = 0.8  # auto-compact above 80% of the context window; 0 disables
```

To use the OpenAI Responses API instead of Chat Completions, set `api = "responses"`:

```toml
[providers.openai]
base_url = "https://api.openai.com/v1"
model = "gpt-5"
api = "responses"
api_key = "sk-..."          # optional if CRAB_API_KEY / OPENAI_API_KEY is set
```

The default is `api = "chat_completions"`. Responses streaming supports text,
function tools, token usage, and cached-input accounting.

To use the [Anthropic Messages API](https://platform.claude.com/docs/en/api/messages/create),
set `ANTHROPIC_API_KEY` in your environment and run `crab --provider claude`
with this profile in `~/.crab/config.toml`:

```toml
[providers.claude]
api = "anthropic_messages"
base_url = "https://api.anthropic.com/v1"
model = "claude-sonnet-4-6"
```

With no profiles, set `CRAB_API=anthropic_messages` and `ANTHROPIC_API_KEY`
to use the same defaults. The client appends `/messages` to the base URL,
sends the system prompt separately, and streams text and tool calls with
an output limit of 8192 tokens per request. For this protocol, `ANTHROPIC_API_KEY`
and `ANTHROPIC_BASE_URL` replace the corresponding `OPENAI_*` variables.
Explicit `CRAB_*` overrides still take priority.

A provider can serve several models. `model` stays the default; extra models
live under `[providers.<name>.models.<model-id>]`, where each entry may
override `context_window` (everything else — `base_url`, `api_key`,
`mcp_allowlist` — is shared with the profile):

```toml
[providers.deepseek]
base_url = "https://api.deepseek.com/v1"
model = "deepseek-flash"       # default
api_key = "sk-..."
context_window = 1048576

[providers.deepseek.models.deepseek-chat]
context_window = 64000         # per-model override

[providers.deepseek.models.deepseek-reasoner]  # no overrides; inherits the profile's
```

Select a variant with a `provider:model` suffix — on the CLI
(`crab --provider deepseek:deepseek-chat`), in `default_provider`, or in the
TUI (`/model deepseek:deepseek-chat`; `/models` lists every variant). An
unknown suffix is an error that lists the selectable models.

Provider fields:

| field | type | notes |
| --- | --- | --- |
| `base_url` | string | API base URL (required) |
| `model` | string, optional | default model name sent to the API; required unless `models` is declared (a single `models` entry becomes the default automatically) |
| `api_key` | string, optional | environment keys take priority |
| `api` | string, optional | `chat_completions` (default), `responses`, or `anthropic_messages` (alias `messages`) |
| `mcp_loading` | string, optional | `eager` (default) or `on_demand` |
| `mcp_allowlist` | array of strings, optional | enabled servers this provider may use. Omit for all, use `[]` for none |
| `mcp_schema_budget_bytes` | integer, optional | on-demand MCP schema budget per request (default 32768, minimum 4096) |
| `context_window` | integer, optional | shown in the status line; enables "running out of window" warnings |
| `models` | table, optional | extra selectable models; each entry may set `context_window` |

Resolution order: the `--provider <name>` flag wins, otherwise
`default_provider`, otherwise `openai`. For each field, environment variables
beat the profile:

| env var | overrides |
| --- | --- |
| `CRAB_API_KEY` / `OPENAI_API_KEY` | `api_key` |
| `CRAB_API` | `api` (`chat_completions`, `responses`, or `anthropic_messages`) |
| `CRAB_BASE_URL` / `OPENAI_BASE_URL` | `base_url` |
| `CRAB_MODEL` | `model` |
| `CRAB_CONTEXT_WINDOW` | `context_window` |

Local endpoints (`localhost` / `127.0.0.1`) are allowed to have an empty API
key; anything else without a key is an error. To switch providers per run:

```sh
crab --provider deepseek
```

`--provider mock` is a built-in stub provider that returns a canned reply — handy
for debugging the loop without spending tokens.

`crab` also reads `AGENTS.md` from the current working directory and appends it
to the system prompt as project instructions. `--system "<text>"` appends extra
instructions after that.

## Tools

`crab` ships seven built-in tools:

| tool | what it does |
| --- | --- |
| `read` | Read a UTF-8 text file (truncated past 100 KB). Marks the file as read for the freshness gate. |
| `write` | Write a file (create or overwrite). Overwriting requires the file to have been read this session and unchanged since. Atomic. |
| `edit` | Exact-match string edits; each `old` must match exactly once, edits apply all-or-nothing against the original content. |
| `bash` | Run a shell command. 120 s timeout; long output is truncated (head + tail kept). |
| `glob` | Find files by glob pattern (e.g. `**/*.rs`). |
| `grep` | Regex search file contents; respects `.gitignore` / `.ignore`, skips hidden files. |
| `web_fetch` | Fetch a URL and return its extracted main article text (readability); strips nav/ads/scripts. |

A few invariants worth knowing:

- **Freshness gate.** `edit` and `write` refuse to touch a file you have not
  read this session, and re-check that the file's mtime has not changed since.
  This is what stops the agent from silently clobbering the edits you made in
  your own editor.
- **`edit` is literal, never fuzzy.** "0 matches" or "more than one match" is a
  loud error, by design. Fuzzy matching would replace a visible failure with a
  silent wrong edit.

## MCP servers

External tools are attached over the [Model Context
Protocol](https://modelcontextprotocol.io/). Add servers under `[mcp.<name>]` in
`~/.crab/config.toml` — either a **stdio** server (crab spawns the process):

```toml
[mcp.brave]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-brave-search"]
enabled = true
env = { BRAVE_API_KEY = "..." }
```

or a **remote** server speaking streamable HTTP:

```toml
[mcp.linear]
url = "https://mcp.linear.app/mcp"
headers = { Authorization = "Bearer lin_api_..." }
```

MCP server fields:

| field | type | notes |
| --- | --- | --- |
| `command` | string | stdio: program to spawn. Exactly one of `command` / `url` |
| `args` | array of strings | stdio: arguments (default: empty) |
| `url` | string | remote: streamable HTTP endpoint. Exactly one of `command` / `url` |
| `headers` | table of string→string | remote: extra HTTP headers on every request (e.g. `Authorization`). Headers the MCP transport owns (`Accept`, `Mcp-Session-Id`, …) are rejected on connection |
| `summary` | string, optional | short capability hint visible to the model before connection. Keep credentials out of this field |
| `enabled` | boolean, optional | omitted means enabled; `false` skips the server entirely |
| `env` | table of string→string | stdio: extra environment variables for the child process, layered **on top of** the inherited environment |

Those `env` values are added to the child's environment rather than replacing
it, so `PATH` and everything else still work. Putting a credential here (instead
of baking it into `args`) also keeps it out of `ps` output and out of the
permission prompt. The same applies to a remote server's token in `headers`:
it goes over the wire on every request but is never part of a tool call the
model can see.

Every tool a server exposes is registered as **`<server>__<tool>`** — two
servers may both expose `search`, and the model needs to tell them apart. A
server named `brave` running `brave_web_search` shows up to the model as
`brave__brave_web_search`. Several tools from one server share a single session
(one child process, or one HTTP session).

### Load MCP tools on demand

By default, `eager` connects to every enabled, allowed server at startup and
sends all its tool definitions with each regular request. A failed server
is skipped with a warning. For large catalogs, add these fields to an
existing provider profile in `~/.crab/config.toml`:

```toml
[providers.openrouter]
# Keep the existing base_url, model, api and credentials.
mcp_loading = "on_demand"
mcp_schema_budget_bytes = 32768
# Optional: restrict discovery and connections to named servers.
mcp_allowlist = ["brave"]
```

Set `summary = "Search the public web"` under the corresponding
`[mcp.brave]` entry to help the model choose a server. The TUI and
`crab -p` initially expose the built-ins and a single `mcp_search` tool.
With an empty allowlist or no eligible servers, only built-ins appear.

- Listing servers is local. Browsing or searching a named server opens
  that connection and reads its tool catalog. Search uses names and
  descriptions. The model can page through results or request an exact name.
- A search activates up to three matches for the next model request. This
  typically adds one model round trip. Calls use the usual permission gate.
  Only tools advertised on that request can run.
- Up to six searches and six active tools are allowed per user turn.
  `replace=true` clears the selection before a new search. Each new turn
  starts with an empty selection. Connections are reused until a model
  switch or exit. Resuming a session restores history without activation.
- The budget includes the search tool and protocol wrappers. A tool
  exceeding the entire budget returns `schema_too_large` with its required
  byte count. Raise the profile budget to use it. A `budget_full` result
  means the current selection needs space. Schemas are never truncated.
- `crab trace` shows connected servers, advertised tools and MCP schema bytes.
  These bytes measure request size. The status bar still uses token counts
  reported by the model service.

### Node-based servers behind a proxy

`npx`-style MCP servers inherit your shell environment, including
`HTTP_PROXY` / `HTTPS_PROXY`. But Node's `fetch` (undici) **ignores those
variables by default**, so a Node server behind a corporate proxy may fail to
reach the network. The fix is to turn on Node's env-proxy support for the child:

```toml
[mcp.brave]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-brave-search"]
env = { BRAVE_API_KEY = "..." , NODE_OPTIONS = "--use-env-proxy" }
```

`--use-env-proxy` (equivalently `NODE_USE_ENV_PROXY=1`) makes Node's built-in
`http`/`https` and `fetch` honor `HTTP_PROXY` / `HTTPS_PROXY` / `NO_PROXY`. It is
opt-in and requires a recent Node (the `fetch` path is v22.21.0 / v24.0.0+).

## Skills

`crab` discovers [Agent Skills](https://agentskills.io/specification) — directories
containing a `SKILL.md` with `name` / `description` frontmatter — in two places:

- **Project**: `.agents/skills/` in the current directory or any parent, up to and
  including the git repo root.
- **User**: `~/.agents/skills/`.

Discovered skills are listed in the system prompt by name, description, and path —
the body stays on disk, and the model is told to read the `SKILL.md` with the
`read` tool when a task matches. On a name collision the first discovery wins:
project beats user, nearer beats farther.

`/skill:<name> [args]` is the explicit path: it injects the skill's full
`SKILL.md` body as a user message, with any args appended as the request. Skills
can bundle extra files (`references/`, `scripts/`, …) relative to their directory.

## Permissions

Tool calls go through a permission gate, layered as follows:

- **Read-only operations pass through.** `read`, `glob`, `grep`, and `bash`
  commands classified as read-only (e.g. `ls`, `cat`, `git status`) run without
  asking.
- **Everything that writes, runs, or touches the network asks first.** `write`,
  `edit`, `web_fetch`, non-read-only `bash`, and every MCP tool call prompt:

  ```
  ⚠ bash — run: rm -rf build
  allow? [y]es/[n]o/[a]ll:
  ```

  `a` ("all") approves that class for the rest of the session.
- **`--yolo` disables the prompts** and allows everything.
- **`--print` auto-approves**, since there is nobody at the keyboard to answer.

> **This is not a security boundary.** The gate is a seatbelt against a
> typo or a confused model, nothing more. Any allowlist built on top of command
> strings is trivially bypassed — `bash -c`, `eval`, `$(...)`, writing a script
> and running it, `find -exec`. The only real isolation is a container. See
> [DESIGN.md §6](DESIGN.md) for the full rationale.

## Sessions

Each run writes an append-only JSONL session under `.crab/sessions/` in the
current directory (you can `tail -f` it, or `git diff` it). To resume the most
recent one:

```sh
crab --continue
```

Interrupted runs are still resumable: text produced and tool results completed
before a Ctrl-C abort are persisted.

### Observability

The session file is versioned JSONL: a `meta` row carries a format version, and the
log records typed observation events (turn start/end, LLM calls with four-way token
usage — prompt, completion, cache read, cache write — tool calls, content digests).
Two subcommands consume it:

```sh
crab trace .crab/sessions/<file>.jsonl   # span tree of a session: turns -> llm/tool calls
crab metrics 7                           # token/cost/latency report, per day and per model
```

Turn metrics accumulate in `.crab/metrics.sqlite` (per working directory, created
best-effort — telemetry never enters the model context). Costing uses a built-in
per-model pricing table with versioned rate history and peak/valley windows,
overlaid by `~/.crab/pricing.toml` if you want your own rates. Models without a
price show `-` rather than a fake `$0`.

### Compaction

When the last request's prompt crosses `auto_compact_threshold` (default 0.8)
of the context window — or when you type `/compact` — crab condenses the
conversation before the next request: old tool results become short
placeholders (the model can re-run the tool to see them again), and if that
isn't enough, older turns are replaced by an LLM-written summary. The session
log is **never rewritten**: compaction is recorded as an event, and the model's
view is rebuilt by replaying it, so `--continue` sees exactly what the model
saw. Set `auto_compact_threshold = 0` in `~/.crab/config.toml` to disable the
automatic trigger.

## License

Apache-2.0. See [LICENSE](LICENSE).
