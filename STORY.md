# crab: a coding agent that built itself

`crab` is a coding agent for the terminal, written in Rust, inspired by pi. This
document is the story of how it was built — and the unusual part: **a large share of
it was built by crab itself.**

## What it is

A single ~12 MiB binary that starts in milliseconds and drives a model through a real
tool loop:

- **7 built-in tools**: `read`, `write`, `edit`, `bash`, `glob`, `grep`, `web_fetch`
- **MCP client**: attach external tool servers over stdio (Brave Search verified)
- **Multi-provider config**: `~/.crab/config.toml` profiles (DeepSeek, Kimi, OpenAI,
  local) with per-field env overrides
- **Fullscreen TUI** with a live status line (model · state · tokens · context usage ·
  cwd), a spinner with elapsed timer, and `/yolo` / `/model` slash commands
- **Persistent sessions** (append-only JSONL, `--continue` resumes with full history)
- **Permission gate** on anything that writes, runs, or touches the network
- **Skills**: Agent Skills directories are discovered and advertised in the
  system prompt; `/skill:<name>` injects one on demand
- **Local observability**: versioned session log, `crab trace` (span tree),
  `crab metrics` (tokens, cost, latency) with versioned per-model pricing

400 tests. Apache-2.0. [Releases](https://github.com/jinpeng/crab-agent/releases) ship
precompiled binaries for macOS (arm64) and Linux (x86_64, arm64).

## The self-hosting arc

The acceptance criterion set at design time (Q2) was deliberately un-gameable: **a
commit whose diff was produced entirely by crab itself.** Not a benchmark, not a vibe —
a real commit in the history.

That was reached at commit `f3fec8e` ("dogfood"), where crab added `Session::len` + a
test. From there it snowballed. Of ~194 commits to date, **21 were authored by crab**
(via DeepSeek), each one produced by handing crab a task spec in its own repo and reviewing
the result:

- The entire TUI layer: semantic color theme, ANSI-aware width helpers, the status
  line, colored structured tool blocks
- Token-usage capture through the SSE pipeline
- The `web_fetch` tool (readability extraction, size caps, gate) — *including applying
  its own code-review feedback*
- `grep` respecting `.gitignore`
- The MCP client: `Tool::name → Cow` refactor, config sections, the stdio client,
  tool wrapping, startup wiring
- This README and the original (cargo-based) `install.sh` — since replaced by the
  managed binary installer
- The built-in pricing table's legacy DeepSeek "effective since" dates — verified
  with cited sources, and it *overturned the premise*: the "stale" prices were
  the current cards, mislabeled (see the dogfood log)

The dogfood log is in [docs/dogfood-log.md](docs/dogfood-log.md).

## What crab was good at — and where it needed a human

The interesting part isn't that it wrote code; it's *how* it behaved on the hard parts.

**It caught real problems on its own:**
- Spotted that a task spec said "don't touch other files" while its test couldn't run
  without a `mod` declaration — and instead of claiming a false pass, verified the file
  out-of-tree and reported the conflict.
- Found that a flaky test was *pre-existing*, and proved it by stashing its own changes
  and re-running the original.
- Discovered the agent emits no "waiting for confirmation" event, so it added a shared
  flag to coordinate the renderer with the prompt.
- Wrote a self-contained in-test MCP server (hand-rolled JSON-RPC over stdio) so the
  client could be tested without a real subprocess.
- Refused to guess at the one genuinely hard problem (a persistent status line fighting
  reedline for the bottom row) — explored it, concluded the scroll-region approach
  conflicted, and said so rather than writing broken code.

**Where a human still had to step in:**
- rmcp's handshake has no timeout; a non-MCP subprocess hung forever. (Design-level fix:
  a 10s handshake timeout.)
- A timing-sensitive self-spawn round-trip test needed `#[ignore]` + serialization.
- The status-line / reedline layout conflict (the part crab declined) was done by hand.

The pattern: crab is strong on well-specified, testable units and honest about the
fuzzy ones. The human's job shifted from writing to *specifying crisply and reviewing*.

## Hard-won findings (the kind you only get by doing it)

- **Node's `fetch` ignores `HTTP(S)_PROXY`.** Any Node-based MCP server behind a proxy
  needs `NODE_OPTIONS=--use-env-proxy` (Node 22.21+/24+). crab's per-server `env` config
  carries this.
- **DeepSeek sends `usage` in the same SSE chunk as `finish_reason`.** Break the stream
  on `StreamEnd` without first capturing usage and you lose it.
- **Provider tool-call streaming is fragile** (index-less fragments, bare-string
  `arguments`). A tolerant accumulator beats a strict parser.
- **`edit` must be literal, never fuzzy** — a loud "no match" beats a silent wrong edit.
- **The permission gate is a seatbelt, not a boundary.** Command-string allowlists are
  trivially bypassed; real isolation is a container.
- **Terminals measure width in cells, not chars.** CJK characters take 2 cells,
  combining characters 0; any `chars().count()` in cursor math or truncation silently
  misaligns. Use `unicode-width` everywhere width matters.

## Numbers

| | |
|---|---|
| Lines of Rust | ~19,900 |
| Tests | 400 (3 ignored: two timing-sensitive self-spawn round trips, one subprocess helper) |
| Binary (release) | ~16 MiB (Linux, lto=thin + strip) |
| Cold start | ~5 ms `crab --version` (vs ~150 ms for pi 1.3.0, measured on the same machine) |
| Commits | 234 |
| Commits authored by crab | 21 |

## Design

The full decision record — what was chosen, and *why*, including the things explicitly
rejected (WASM/JS plugins, SQLite sessions, OS sandboxing, tiktoken, alt-screen TUI) —
is in [DESIGN.md](DESIGN.md).

## Status

v0.9.0 adds on-demand MCP discovery to the TUI and print mode. Set
`mcp_loading = "on_demand"` on a provider profile. The model can search
a server's catalog with `mcp_search` and use matching tools on its next
request. Connections are reused across turns, while each user turn starts
with an empty selection. The default schema budget is 32 KiB. Use
`crab trace` to inspect the bytes sent. Existing profiles keep eager loading.

v0.8.1 adds the Anthropic Messages API. Set `api = "anthropic_messages"`
on a provider profile or use `CRAB_API=anthropic_messages`. The client
sends a separate system prompt, streams text and tool arguments, and
reports input, output, cache read, and cache creation tokens. A truncated
stream interrupts the turn before any partial tool call can run.

v0.8.0 adds the OpenAI Responses API alongside Chat Completions. Set
`api = "responses"` on a provider profile (or `CRAB_API=responses`) to use
`/responses`; existing profiles remain on `chat_completions`. The streaming
adapter handles output text, parallel function calls and argument fragments,
round-trips function calls and their results across agent turns, and captures
usage and cached-input tokens. Completion, truncation, and failure states feed
the same provider-neutral stream and tool loop as the original wire protocol.

v0.7.3 opens the MCP client to remote servers: `[mcp.<name>]` now takes
`url` (a streamable HTTP endpoint) instead of `command`, with `headers`
for credentials like `Authorization` — sent on every request, never
shown to the model. Headers the MCP transport owns are rejected at
startup with a message naming the server, and an unreachable server is
warned about and skipped, exactly like a broken stdio one. Both
transports share one handshake, one permission gate, and one shutdown
path; the wire protocol is rmcp's reqwest/rustls transport.

v0.7.2 removes a config papercut: a profile that declares
`[providers.<name>.models.<id>]` no longer has to repeat a model id in
`model`. A single `models` entry becomes the default automatically; with
several entries and no explicit default, a bare `<name>` selector fails
with the selectable models listed — pick one with `<name>:<model>` or
`CRAB_MODEL`. The `/models` picker follows suit, listing only variant
entries for profiles with no deterministic default.

v0.7.1 makes resumed sessions feel continuous: `--continue` already replayed
the transcript, and now the same session log seeds the input history, so ↑
recalls previous prompts before anything is typed this run. Only user text
blocks count — tool results and assistant turns are not inputs — and
multi-block text joins with newlines, matching what a live multi-line submit
records. The release also unbreaks CI: `cargo fmt --check` had been failing
since v0.6.5 on a handful of over-wide lines.

v0.7.0 adds multi-model providers: a profile keeps its default `model`, and
extra models live under `[providers.<name>.models.<id>]` — each entry may
override `context_window` while `base_url`, `api_key`, and `mcp_allowlist`
stay shared. A `<provider>:<model>` suffix selects a variant from the CLI
(`crab --provider deepseek:deepseek-chat`), from `default_provider`, or from
the TUI (`/model deepseek:deepseek-chat`); the `/models` picker lists every
variant and preselects the one the status line actually shows. Unknown
suffixes fail fast with the selectable models listed, so a typo never
silently falls back to the default.

v0.6.5 fixes an invisible-model bug in the `/model` flow: the `/models`
picker and the `/model ` argument hint listed only provider profile names,
so the model Enter would actually switch to never appeared on screen. Picker
rows now render "profile — model" (plain names kept alongside for the
SetModel action, the same pattern the skill picker uses), and the `/model `
hint shows the model in its description column. Profiles whose name already
is the model (e.g. mock) are not doubled.

v0.6.4 fixes a silent truncation in the transcript that made `!` shell output
look wrong: every tool bubble rendered only the first 5 lines of its result,
and the "(+ N more lines)" notice — concatenated into the text before the
`.take(5)` — landed past the cap and never displayed. `!git status` therefore
showed the header lines while silently swallowing `modified: README.md`, the
very line the command was run for (user-reported, screenshot-confirmed). Now
user-typed `!` shell bubbles render their full output (capped at 50 lines so a
runaway command can't evict the transcript), agent tool bubbles keep the tidy
5-line peek, and the hidden-line count renders as its own row — which also
repairs the same never-visible notice for agent tool results.

v0.6.3 adds two input-box quality-of-life features. A line starting with `!`
turns the box green (border, prompt, and text) and runs as a local shell
command on Enter — the same trust level as the user's own terminal, so no
permission gate; it never reaches the model or the session log, and its output
lands in the transcript as a tool-style bubble (`● shell <cmd>` with ✓/✗ and
`[exit N]`), produced by the same off-loop task pattern as `/update` so slow
commands never freeze the input. ↑/↓ at the prompt recall previously
submitted inputs: ↑ walks newest-to-oldest, ↓ past the newest entry restores
the draft saved when browsing began, any manual edit leaves browsing mode
while keeping the recalled text editable, consecutive duplicates collapse, and
with nothing to recall ↑/↓ keep their old transcript-scrolling fallback.

v0.6.2 fixes a silent metering hole on non-DeepSeek providers: the OpenAI-compatible
request body set `stream: true` but never `stream_options.include_usage: true`, so
providers that follow the spec strictly (Kimi among them) return no `usage` chunk in
their streaming response — the status line showed `↑0 ↓0` and no cost for the whole
session. DeepSeek returns usage unprompted, which had masked the bug. Now every
streaming request asks for usage, so token counts, cache segments, and `$` cost
populate on Kimi, OpenAI, and any other spec-conformant endpoint.

v0.6.1 is a reliability patch: it fixes a race in `Agent::run`'s teardown where
`stream-forward` task was aborted while provider deltas were still buffered — with
an instant provider (mock) the whole run could finish before the forward task was
ever polled, and the abort dropped the final `TextDelta`s on the floor (flaky
empty stdout in `--print` mode, caught by CI). The fix closes the channel and lets
the forward task drain to `RecvError::Closed` instead of aborting it. CI's release
size budget was also recalibrated to the measured 16.4 MiB (was a too-tight
estimate) and a workflow YAML parsing warning fixed. The honest label is "early but
real": the core loop, tools, config, MCP, memory, and TUI are solid and tested.
v0.6.0 adds **`crab serve`** — a remote-control daemon for driving the agent from a
phone. It runs an HTTPS server on a LAN/tailnet interface (self-signed cert, TOFU
fingerprint), serves an installable PWA, and exposes the full control surface:
observe the run live, approve/deny permission prompts, abort, prompt, mid-run steer,
compact, reflect, and switch among multiple registered workspaces. The transport is a
**pull-based architecture** (Kafka-style): events are appended to an in-memory log
with a monotonic offset, clients long-poll `GET /events?after_id=N` tracking their own
offset, and the server is stateless about client progress. This replaced an earlier
WebSocket push design after real-device verification exposed ws protocol fragility on
mobile Safari — the flip, and the two latent tokio bugs it surfaced (a lossy
`notify_waiters` window; a confirmer blocking a worker thread and starving the long
poll, fixed with `block_in_place`), are recorded in DESIGN.md and
docs/notes/2026-11-04-crab-serve-pull-architecture.md. Approval cards pop in ~1ms on
a real iPhone over LAN.
v0.5.1 fixes the slash-command UX found by dogfooding `/reflect`: `/compact` and
`/reflect` used to run with zero visual feedback and no way to interrupt, so on a
slow LLM they looked frozen. They now enter a `Working` state at dispatch (spinner,
greyed input box), lock Enter for everything except `/quit` (input text preserved),
cancel on Esc, and `/quit` exits immediately even mid-LLM — `handle_command` races
the operation against the command channel, and dropping the future cancels the
HTTP call. Mid-run input queueing (agent `Streaming`) is untouched.
v0.5.0 adds **lesson memory** (design:
`docs/notes/2026-11-03-crab-memory-minimal-design.md`, built from surveys of
pi/DeepSeek-harness, Codex/Claude Code, and eight open-source memory systems).
Lessons are `Lesson` obs events appended to the session log (kind: project-bound
*fact* vs portable *procedure*, evidence anchor, supersede for corrections —
the log is never rewritten); `/reflect` distills them from the transcript with
a write-discipline prompt, confirmed one by one in the existing confirm modal
via `gate::ask` (no allow_all side effects), and every session start replays
`.crab/sessions` into a budget-capped Lessons section of the system prompt
(1500 tokens, newest first). Skill ads gained the same always-on budget
discipline: truncated at 20 with an overflow hint. `--show-system-prompt` prints
the exact built prompt, and `scripts/memory_acceptance.sh` automates the
write → recall → layering → correction → isolation acceptance protocol (8/8).
v0.5.0 also fixes a recurring Moonshot 400: `mcp_allowlist` used to be enforced
only when MCP servers were spawned at startup, so `/model`-switching to a
size-capped provider still advertised another profile's oversized schemas
(rea: 207 tools, ~3.4MB). The allowlist is now re-applied at every request —
servers keep running, but excluded ones are simply not advertised to the
capped provider, and `/model` notices which servers dropped out.
Since v0.3.0
it gained **context compaction** (deterministic tool-result shedding plus on-demand
LLM summary, replayable from the log — the session file is never rewritten), a
**meter** that seeds exact context occupancy and token counters at `--continue`,
a **pi-parity status line** (↑↓ input/output, R/W cache tokens, CH cache-hit rate,
`$` cumulative cost, one-decimal context percent), **pi-style copy** (drag to
select, release to copy) with proper spacing between messages, and **slash-command
hints** that complete commands *and their arguments* (`/model ` lists profiles,
`/skill:` lists skills). It also ships a faithful pre-wrap of the transcript that
fixed a ratatui rendering bug — over-wide rows were clipped and a character could
silently disappear off screen. And it installs like pi: a managed installer
(`curl … install.sh | sh`) lays out versioned releases under
`~/.crab/install/releases/`, a launcher resolves the current one at every start,
and `crab update` / `/update` self-updates with checksum-verified downloads. v0.4.1
fixes two live-UX papercuts found by dogfooding: the status line's context
percent now drops right when `/compact` sheds (previously it hung at the
pre-shed value until the next call, and the auto-compact trigger could fire a
second time immediately), and input stays live while the agent runs — typing
`/model` mid-run used to be swallowed whole, now it queues and takes effect
when the run finishes, along with any type-ahead prompts. v0.4.2 adds a per-provider `mcp_allowlist`
so providers with tool-schema size caps (Moonshot) can exclude MCP servers
that ship oversized schemas — the config field rides the resolved provider
and excluded servers are never spawned — and schema-size 400s now name the
knob in the error. v0.4.3 makes the input box pi-like: a long prompt wraps
on word boundaries (continuation rows indent under the prompt, wide chars
never split), the box grows with the content up to 10 rows, and past that it
scrolls internally with the cursor row always visible — previously a long
line overflowed the single-row box and was clipped.
Still deliberately future work: themes, session fork/branch, a real extension
API, and memory evolution (background extraction, cross-project lessons) pending
dogfood.

---

*Built with crab. Reviewed by a human.*
