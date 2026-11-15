# Architecture

How `ch` is put together: the kernel, its extension points, configuration, the crate layout and the design defaults. For what's built and what's next, see [ROADMAP.md](../ROADMAP.md).

## 1. Kernel and plugins

The kernel owns the session, the turn loop, the plugin registry and the event bus. Everything else is a plugin. Solid boxes are built today; dashed boxes are planned.

```mermaid
flowchart TB
    user(["User"]) --> FE

    subgraph FE["Frontend plugins"]
        direction LR
        repl["repl<br/>interactive"] ~~~ print["print<br/>ch -p"]
    end

    subgraph K["ch-kernel"]
        direction LR
        session["Session<br/>history · usage · persistence"] --> turn["Turn loop"] -->|emits| bus{{"Event bus<br/>AgentEvent"}}
        reg[("Registry<br/>+ services")]
    end

    FE <-->|"prompts and /commands in, events out"| K

    subgraph PL["Built-in plugins, called by the turn loop in this order"]
        direction LR
        prompts["Prompt contributors<br/>prompt-base<br/>project-instructions"] --> ctx["Context strategy<br/>context (staged)"] --> prov["Model providers<br/>anthropic · openai<br/>scripted"] --> hooks["Hooks<br/>safety"] --> appr["Approvers<br/>repl · auto-deny<br/>auto-allow"] --> tools["Tools<br/>tools-fs · bash<br/>web_fetch"]
    end

    subgraph OTHER["Also built in"]
        direction LR
        cmds["Slash commands<br/>core · markdown"] ~~~ exec["Executor<br/>local (used by bash)"]
    end

    subgraph NEXT["Planned"]
        direction LR
        harness["planning · stuck · diagnostics<br/>staged context"] ~~~ outside["external JSON-RPC plugins<br/>MCP servers · shell hooks"] ~~~ sinks["Event sinks<br/>Langfuse · JSONL"]
    end

    K -->|"each step"| PL
    PL ~~~ OTHER
    OTHER ~~~ NEXT

    classDef planned stroke-dasharray: 5 5
    class harness,outside,sinks planned
```

One user turn, step by step. The loop repeats until the model stops calling tools, a hook stops the turn, the step limit is reached or the user cancels.

```mermaid
sequenceDiagram
    actor U as User
    participant F as Frontend
    participant S as Session
    participant H as Hooks
    participant P as Prompt contributors
    participant C as Context strategy
    participant M as Model provider
    participant A as Approver
    participant T as Tools

    U->>F: prompt
    F->>S: run_turn(prompt)
    S->>H: user_prompt (deny, rewrite, add notes)
    loop until done, stopped, step limit or cancelled
        S->>P: system blocks + per-step reminders
        S->>C: view(history, budget)
        S->>H: before_model
        S->>M: stream(request)
        M-->>F: text and thinking deltas (via event bus)
        M-->>S: assembled message + usage
        S->>H: after_model
        alt the message has tool calls
            loop each call (read-only calls run in parallel)
                S->>H: pre_tool (allow, deny, ask, rewrite)
                opt verdict is Ask
                    S->>A: ask(request)
                    A-->>S: allow / always / deny
                end
                S->>T: call(input, cx)
                T-->>S: output (errors become observations)
                S->>H: post_tool (append notes, stop)
            end
        else no tool calls
            S->>H: turn_end (notes keep the turn going)
        end
    end
    S->>S: save session (JSONL)
    S-->>F: TurnResult (reason, final text, steps)
```

**Rule:** the kernel has **no** concrete providers, tools, prompts or UI. If the kernel ever needs to know about a specific tool, that design is wrong.

## 2. Extension points

| Extension point | How many active | Kernel trait (sketch) | Built-in plugins |
|---|---|---|---|
| **ModelProvider** | 1 per role (agent, summarizer) | `stream(req, cancel) -> Stream<ModelEvent>` | `provider-anthropic`, `provider-openai` |
| **Tool** | many | `spec() -> ToolSpec`, `call(input, &ToolCx) -> ToolOutput` | `tools-fs`, `tool-bash`, `tool-web-fetch`, `planning` (`update_plan`) |
| **ToolSource** | many | `start(ToolSink, &Cx)`, `stop()`; reports tools through the sink then and whenever they change ([ADR 0006](adr/0006-outside-plugins-and-changing-tools.md)) | `mcp-bridge`, `external-host` |
| **Hook** | many, ordered by priority | `on(&HookEvent, &Cx) -> HookDecision` | `safety` (permissions), `stuck`, `diagnostics`, `hooks-shell` |
| **PromptContributor** | many, ordered | `system_blocks(cx)`, `turn_reminders(cx)` | `prompt-base`, `project-instructions`, `planning` |
| **ContextStrategy** | 1 | `view(&History, Budget, cx) -> View`, `compact(&History, Budget, &CompactRequest, cx) -> CompactOutcome` | `context` (`none` / `elide` / `summarize` / `staged`) |
| **Command** (slash) | many | `name()`, `run(args, &CmdCx) -> Outcome` | `commands-core`, `commands-markdown` |
| **EventSink** | many | `handle(&AgentEvent)`, `flush()` | `telemetry-langfuse`, `telemetry-jsonl` |
| **Executor** | 1 | `run(cmd, cwd, timeout, cancel) -> ExecResult`; removes the variables plugins declared secret (`SecretEnv`): provider keys always, credentials such as MCP tokens unless `keep_env` names them | `executor-local`, `executor-docker` |
| **Approver** | 1 (usually from the frontend) | `ask(&ApprovalRequest) -> Approval` | `repl` (interactive), `auto-deny`, `auto-allow` |
| **Frontend** | 1 | `run(SessionHandle) -> Result<()>` | `repl`, `print` (headless/JSON), later `tui` |
| **Service** | many, typed | shared state such as `FileState`, `PlanStore`, `PathGuard` | provided and consumed by plugins |

**Plugin trait:**

```rust
pub trait Plugin: Send + Sync {
    fn manifest(&self) -> PluginManifest;    // id, version, api_version, description, requires/provides
    fn register(&self, cx: &mut RegisterCx) -> anyhow::Result<()>;
    // RegisterCx: cx.config::<T>()?, cx.add_tool(..), cx.add_hook(..), cx.provide_service(..),
    // cx.add_secret_env("MY_API_KEY") (executors hide it from commands), ...
}
```

## 3. Three ways to extend

| Tier | Mechanism | Who it's for | Can provide |
|---|---|---|---|
| **1. Built-in** | Rust crates implementing kernel traits, compiled in, each behind a cargo feature | Core features, best performance | Anything |
| **2. External** | Any executable speaking **JSON-RPC 2.0 over stdio** (`plugin.toml` + a command). Any language. Runs in its own process, so a crash never takes down the agent | Third-party or personal plugins | Tools, hooks, prompt contributions, slash commands, event subscriptions |
| **3. Lightweight** | **MCP servers** (tools, via `rmcp`), **shell hooks** (a command gets JSON on stdin and decides by exit code or JSON output) and **markdown commands** (`.ch/commands/*.md`) | Power users, existing ecosystems | Tools, hooks, prompt commands |

Not doing: Rust dynamic libraries (`dlopen`), because Rust has no stable ABI and they're unsafe. **WASM components** (wasmtime + WIT) could be added later for sandboxed in-process plugins. Background: [rust-libraries-and-plugin-loading.md](rust-libraries-and-plugin-loading.md).

## 4. Harness components as plugins

| Component | Plugin(s) | Switch |
|---|---|---|
| Action space: full tools vs bash-only | `tools-fs` + `tool-web-fetch` on or off; `prompt-base` variant | `plugins.disable = ["tools-fs","tool-web-fetch"]` |
| Planning | `planning` (tool + system block + plan reminders) | enable or disable `planning` |
| Context management | `context` with `strategy = "staged"` and so on | `[plugins.context] strategy = ...` |
| Safety gates | `safety` (path guard, read-before-write, permission policy) | always on |
| Post-edit diagnostics | `diagnostics` (pre_tool, post_tool, before_model and turn_end hooks; [ADR 0003](adr/0003-diagnostics-new-findings-only.md)) | enable or disable |
| Stuck detection | `stuck` (hook: reminder, refusal, stop) | enable or disable |

## 5. Config and file locations

- Config merges in this order: built-in defaults → `~/.ch/config.toml` → `.ch/config.toml` (project) → `--profile <name>` → CLI flags.
- Project config settings that could loosen permissions, run commands, read paths or pick endpoints and credentials apply only after the user trusts them; trust is recorded per workspace for the exact values (`crates/ch-cli/src/trust.rs`, [ADR 0001](adr/0001-sandbox-and-agent-security-responsibilities.md)).
- External plugins load from `~/.ch/plugins/*/plugin.toml` (`external-host`, roadmap 7.2; the protocol is in `crates/ch-plugin-protocol`). *(Planned, roadmap 7.6)* `.ch/plugins/*/plugin.toml` in a project, after a trust prompt per plugin.
- Each plugin reads its own `[plugins.<id>]` table with `cx.config::<T>()`, and `T` rejects unknown keys (`#[serde(deny_unknown_fields)]`). The registry rejects a non-empty table for an enabled plugin that never reads its config, and a table whose id is no plugin's, so a misspelled setting is an error instead of silently doing nothing. `crates/ch-cli/tests/config.rs` checks this for every built-in plugin.
- Project instructions are read from `CH.md` / `AGENTS.md` in the repo root, and in parent directories up to the git root.
- Sessions are stored in `~/.ch/sessions/<project-hash>/<session-id>.jsonl`.

```toml
[model]
provider = "anthropic"          # which ModelProvider plugin
id = "..."
[model.summarizer]              # optional separate model for context summaries
provider = "anthropic"
id = "..."

[plugins]
enable  = ["tools-fs", "tool-bash", "tool-web-fetch", "planning", "context", "stuck", "diagnostics", "telemetry-langfuse"]
disable = []

[plugins.executor-local]
keep_env = ["GITHUB_TOKEN"]      # give a hidden server token back to commands (gh needs it)

[plugins.context]
strategy = "staged"             # none | elide | summarize | staged
soft = 0.60
hard = 0.85
recent = 0.30

[[mcp_servers]]                  # handled by the mcp-bridge plugin; also read from .mcp.json
name = "github"                  # tools become mcp__github__<tool>
command = "github-mcp-server"
args = ["stdio"]
env = { GITHUB_TOKEN = "${GITHUB_TOKEN}" }   # the only variables it gets besides PATH, HOME, ...;
                                             # ${VAR}s read here are hidden from bash commands
read_only_tools = ["get_issue"]  # exact names; the server's own hints are ignored

[[mcp_servers]]
name = "docs"
url = "https://docs.example.com/mcp"
headers = { Authorization = "Bearer ${DOCS_TOKEN}" }

[[hooks]]                        # handled by the hooks-shell plugin
event = "post_tool"
match = { tool = "edit_file", path = "*.rs" }
command = "cargo fmt -- {path}"
```

## 6. Crate layout

```
coding-harness/
├── Cargo.toml                       # workspace
├── crates/
│   ├── ch-kernel/                   # types, events, plugin traits, registry, session, turn pipeline
│   ├── ch-plugin-protocol/          # JSON-RPC message types for external plugins (shared)
│   ├── ch-plugin-sdk/               # helper crate for writing external plugins in Rust
│   ├── ch-cli/                      # the `ch` binary: config loading, plugin wiring, picks frontend
│   ├── ch-eval/                     # eval runner: `ch -p` per task × config cell in Docker, a credential proxy, a report
├── plugins/
│   ├── provider-anthropic/   provider-openai/    provider-scripted/ (tests)
│   ├── tools-fs/             tool-bash/          tool-web-fetch/
│   ├── safety/               stuck/              diagnostics/       planning/
│   ├── context/              prompt-base/        project-instructions/
│   ├── commands-core/        commands-markdown/
│   ├── executor-local/       executor-docker/
│   ├── frontend-repl/        frontend-print/     (later) frontend-tui/
│   ├── mcp-bridge/           external-host/      hooks-shell/
│   └── telemetry-langfuse/   telemetry-jsonl/
├── prompts/                         # prompt templates used by prompt-base, planning, context, stuck
├── examples/plugins/                # sample external plugins (Python + Rust)
├── eval/                            # ch-eval's tasks (tasks/) and Docker images (docker/)
└── tests/fixtures/                  # toy repos for end-to-end tests
```

Each plugin crate depends only on `ch-kernel` (plus `tools-fs` on `safety`, whose services it uses). `ch-cli` links the plugins in, one cargo feature each. Plugins find each other at runtime through the registry, not through crate dependencies: `tool-bash`, for example, gets its executor from `Cx::executor`. `ch-eval` runs the `ch` binary and reads its JSON output, so it measures what users run; of the other crates it uses only `ch-kernel`, for its config and pricing types, and `provider-anthropic`, for the beta headers its proxy lets through.

```mermaid
flowchart TD
    cli["ch-cli<br/>the ch binary"]
    kernel["ch-kernel"]
    testkit["ch-testkit<br/>dev-dependency"]

    subgraph plugins["plugins/* · one cargo feature each"]
        providers["provider-anthropic<br/>provider-openai<br/>provider-scripted"]
        safety["safety"]
        toolsfs["tools-fs"]
        others["tool-bash · tool-web-fetch<br/>executor-local"]
        prompt["prompt-base<br/>project-instructions"]
        commands["commands-core<br/>commands-markdown"]
        frontends["frontend-repl<br/>frontend-print"]
    end

    cli --> kernel
    cli --> plugins
    providers --> kernel
    safety --> kernel
    toolsfs --> kernel
    toolsfs -->|"PathGuard, FileState"| safety
    others --> kernel
    prompt --> kernel
    commands --> kernel
    frontends --> kernel
    testkit --> kernel
```

## 7. Main crates

`tokio`, `tokio-util` (cancellation), `futures`, `async-trait`, `serde`/`serde_json`, `schemars`, `toml`, `thiserror`/`anyhow`, `clap`, `reqwest` (rustls, streaming), `eventsource-stream` (SSE), `reedline` (line editor), `crossterm`, `indicatif`, `termimad` (markdown in the terminal), `similar` (diffs), `ignore`, `globset`, `grep-regex`/`grep-searcher`, `sha2`, `htmd`, `rmcp` (MCP), `opentelemetry` + `opentelemetry-otlp` + `tracing-opentelemetry` (Langfuse), `tracing`, `tempfile`, `insta`.

## 8. Design defaults

These are starting values. Every one is a config setting, and the eval runner (`ch-eval`, [ADR 0005](adr/0005-eval-runner.md)) is how we tune them per model.

| Setting | Default |
|---|---|
| Max steps per turn | 300 |
| Output cap per model call | 16,384 tokens |
| Tool result truncation | 24k chars. With `spill` (on by default) the full output is saved to `<session dir>/spill/` and the model gets head, tail, the omitted line range and the path, to read the rest with `read_file`/`grep_text` ([ADR 0002](adr/0002-spill-oversized-tool-output.md)); without it the middle is cut |
| Parallel read-only tool calls | up to 8 |
| Context: soft threshold (trim) | 0.60 × usable window; a trim goes down to 0.40 and runs only if it frees at least 0.10 |
| Context: hard threshold (summarize) | 0.85 × usable window |
| Context: verbatim recent window | 0.30 × usable window, at least 2 steps |
| Stuck: reminder / refuse / stop / malformed | 5 identical calls / after 2 identical failures with the same error / 8 identical calls failed or refused / 3 responses with only malformed calls |
| Bash timeout | 120s default, 600s max |

**Context strategies** (`plugins.context.strategy`):

| Strategy | Elide bulky tool output | Summarize old turns |
|---|---|---|
| `none` | – | – |
| `elide` | ✓ | – |
| `summarize` | – | ✓ |
| `staged` (default) | ✓ first | ✓ when a trim wouldn't bring it below the hard threshold |

The design is in [ADR 0004](adr/0004-context-management.md), with notes on where the implementation differs. For a session that was trimmed or summarized, turn this off with `strategy = "none"`, which keeps rendering the earlier compactions; disabling the plugin sends the raw history, which new accounts reject.

- The history is never changed. The view is computed from it and a small, append-only compaction log, so between compactions each request extends the last one and the prompt cache and signed thinking stay valid.
- The view is split into a **preamble** (the first user message, whose blocks are never edited), a **recent window** (verbatim) and the **middle**.
- Above `soft`, the middle is trimmed in one large batch: superseded `update_plan` inputs first, then long tool results, long tool inputs and old reminders. A trim rewrites the cache from its first edit, so it is rare and large, not a little on every step. A result's stub names a file the model can read back with `read_file` or `grep_text`: spill's file, or a copy in `<session dir>/context/elided/`.
- Above `hard`, the middle is summarized by the agent's own model, sent its last request up to the summarized steps, which the cache holds; a separate `[model.summarizer]` gets them as a transcript instead. A summary is kept only if it frees `min_free` (on `/compact` and an overflow, anything), and after one that isn't made, the next try waits for growth or the next turn. `/compact [instructions]` and an overflow trim under `elide` and summarize under `summarize` and `staged`. Each summary is **appended** to the first user message as a new `<context-summary>` block, never rewritten, and the steps it covers are left out of the view; the two oldest are merged when the summaries' own text passes `max_summary_share`. Headings: `Goal / User messages / Files touched / Done / Pending / Errors & fixes / Current state / Next step`, keeping exact paths, function names and error strings. The user's messages (escaped, and cut at 2,000 characters with a saved copy) and the latest plan, when its update was summarized, are copied next to it.
- A compaction drops the signed thinking blocks it invalidates, the same way every time.
- On overflow before any output, the session compacts once and sends the step again with only the view recomputed. A second overflow, or a compaction that changes nothing, ends the turn.
- No recall tool: the existing file tools read the elided output.

**Planning:** an `update_plan(plan)` tool. Each item has `content`, `status` (`pending | in_progress | completed`) and `activeForm`. The complete list is re-sent on every update and exactly one item is `in_progress`. The current plan is kept outside the history (the `PlanStore` service, saved as `plan.json` next to the session) and injected as a `<system-reminder>` on the first model call of each turn. Like every reminder, it is then kept in the history, so later requests repeat it unchanged; while no step is open, that reminder is a one-line nudge to plan multi-step work instead. Within a turn, the model's own latest `update_plan` call carries the plan, but while a step is open, the plan is added again as a reminder `refresh_after_steps` model calls (default 10) after the model last saw it, so a long turn (a whole `ch -p` task is one) doesn't lose it. Each refresh the model doesn't follow with an update doubles the wait for the next, because every copy stays in the history until context management trims old reminders. The refresh only appends, so the prompt cache and signed thinking are unaffected. The tool result is only a count, but each `update_plan` call stays in the history with its full list, so superseded calls are the first thing context management (6.4) elides when it compacts. Eliding rewrites earlier messages, so it happens only at a compaction, never on every step.

**Tools:**

| Tool | Read-only | Key behavior |
|---|---|---|
| `read_file(path, offset, limit)` | ✓ | Line-numbered output. Records a `full_read` only when the whole file was read |
| `edit_file(path, old_text, new_text, replace_all)` | | Exact-match string replace. Must be unique unless `replace_all`. Without an exact match (and without `replace_all`), a strict whitespace fallback: if `old_text`, its lines trimmed, occurs exactly once and one swap of indentation (trailing whitespace ignored) turns it into the file's lines there, the edit is applied with `new_text` re-indented the same way. Lines `new_text` leaves unchanged keep the file's bytes. It is refused when `new_text` only changes indentation and `old_text`'s had to be shifted, or when a re-indented line would be indented further with whitespace the file's indentation there doesn't use. Otherwise the error shows the file's matching or closest lines. Returns a diff. Requires a prior full read |
| `write_file(path, content, overwrite)` | | New files freely. Overwriting needs `overwrite=true` and a prior full read |
| `list_files(path, recursive)` | ✓ | Tree with sizes. Caps entries. Filters `.git`, `node_modules`, `.venv`, `__pycache__`, `target` |
| `glob_files(pattern, path)` | ✓ | Files only. No match returns empty, not an error |
| `grep_text(query, path, include)` | ✓ | ripgrep-backed. Output as `path:line:text`. Skips binaries |
| `bash(command, timeout_seconds, cwd)` | | `/bin/sh -c`. A nonzero exit sets `is_error`. Deny list (`rm -rf /`, `sudo`, `git push`, `reset --hard`…) |
| `web_fetch(url, format)` | ✓ | HTML converted to markdown. Size cap. HTTP errors become recoverable errors. Same-site redirects only; names that resolve to private addresses are refused |
| `update_plan(plan)` | | From the `planning` plugin |

- Tool descriptions state **When / Protocol / Error modes / Side effects**. Every error message suggests the fix (for example, "is a directory → use list_files").
- **Bash-only mode:** the file and search tools are removed, the prompt gets a "Working with only a shell" block, and it tells the model that nothing validates its edits, so it should read the file back after changing it.
- Files changed through `bash` must not bypass read-before-write: the content hash is re-checked at edit time.

**Safety (always on):** see [ADR 0001](adr/0001-sandbox-and-agent-security-responsibilities.md) for what the agent protects and what a sandbox must. A path guard (resolve symlinks, reject anything outside the workspace root); a file-state tracker `{path: (hash, full_read)}` that rejects edits to files never fully read or changed since the last read; an allow / ask / deny permission layer (read-only commands such as `git status/diff/log`, `ls`, `rg`, `cat` are allowed, destructive ones denied); tool errors returned as observations so the loop never crashes.

**Telemetry per run:** success, cost (tokens × price), turns, tool calls, **termination reason** (done / step limit / overflow / stopped by a hook, such as `stuck` / prompt blocked / refused / cancelled / error), peak context ÷ window, elision and summary counts, whether any file was edited, and how many times an already-edited file was re-patched.

## 9. Testing strategy

- **Kernel:** fake plugins only, to prove the kernel doesn't depend on any concrete plugin.
- **Plugins:** unit tests for each plugin, plus the shared conformance suites for Tools, Hooks and Providers.
- **End to end:** `provider-scripted` + `frontend-print` + fixture repos; prompt snapshots with `insta`.
- **Live:** `#[ignore]` tests run with API keys; small and cheap.
- **Evals:** `ch-eval run` ([ADR 0005](adr/0005-eval-runner.md), [eval/README.md](../eval/README.md)) runs the task suite in `eval/tasks/` with `ch -p` in a container per run, across a matrix of configs, and reports pass rates, cost and harness signals per config. It measures a change to plugins or settings when someone runs it (it needs Docker and a model API key, so CI doesn't); the suite is small for now. A change compiled into `ch`, such as a prompt, takes two builds, a run of each into its own output directory (`--ch`), and `ch-eval compare`, which first checks that both ran the same tasks with the same settings, to put them side by side. Its own logic is tested without Docker or a model; pipeline tests drive `ch -p` with the scripted provider and, through the credential proxy, with the Anthropic provider against a fake API; the Docker smoke tests are `#[ignore]`d.
