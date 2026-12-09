# Nausicaa

The mandatory invariants live in `agent-harness-core`. Filesystem context, memory, process execution, provider integration, background work, the JSON-RPC control plane, and the terminal UI are optional crates. Applications can embed only the core or compose a complete local coding agent through the feature-gated `agent-harness` facade.

This README covers setup and public usage. Read [ARCHITECTURE.md](ARCHITECTURE.md) for implemented boundaries and failure semantics, [AGENTS.md](AGENTS.md) for contribution instructions, and [ROADMAP.md](ROADMAP.md) for verified milestones and the conditions for future work. Optional deterministic task acceptance and explicit model-boundary resumption are available.

## Table of contents

- [Design goals](#design-goals)
- [Architecture](#architecture)
- [Workspace crates](#workspace-crates)
- [Core safety invariants](#core-safety-invariants)
- [Runtime lifecycle](#runtime-lifecycle)
- [Getting started](#getting-started)
- [Using Nausicaa as a library](#using-nausicaa-as-a-library)
- [Context, skills, and memory](#context-skills-and-memory)
- [Workspace tools and process isolation](#workspace-tools-and-process-isolation)
- [Persistence and crash recovery](#persistence-and-crash-recovery)
- [JSON-RPC app server](#json-rpc-app-server)
- [Task acceptance](#task-acceptance)
- [Background task ledger](#background-task-ledger)
- [OpenAI-compatible provider details](#openai-compatible-provider-details)
- [Development and verification](#development-and-verification)
- [Current limitations](#current-limitations)
- [Repository layout](#repository-layout)

## Design goals

Nausicaa is built around three ideas:

1. **Keep authority outside the prompt.** Project instructions, skills, memories, and model responses provide context, but only Rust policy objects decide which tools are visible and executable.
2. **Make side effects explicit and recoverable.** A tool first normalizes a request into a `CanonicalAction`. Approval and execution use that exact value, and every model-emitted tool call receives a durable receipt.
3. **Keep product choices optional.** The core has no dependency on a particular model provider, terminal library, process sandbox, memory store, or application server.

This makes the core useful both as a small embedding library and as the foundation of the included TUI.

## Architecture

The runtime is divided into replaceable boundaries around a small agent loop:

```text
Client / control plane
        |
        v
  thread + turn API
        |
        v
  compile context  <----- rules / skills / advisory memory
        |
        v
   project tools   <----- policy + optional parent capability ceiling
        |
        v
     call model    <----- provider-neutral ModelAdapter
        |
        v
 normalize tool call into CanonicalAction
        |
        v
 policy re-check -> hooks -> exact-action approval, if required
        |
        v
 persist execution-start -> executor boundary -> persist receipt
        |                                         |
        +----------- next model context <---------+

Every durable transition is appended to the EventStore before observers see it.
```

The main extension seams are:

- `ModelAdapter` for model providers.
- `ContextCompiler` for prompt and transcript construction.
- `Tool`, `ToolRegistry`, and `ToolExecutor` for capabilities and execution backends.
- `ToolPolicy` and `ApprovalProvider` for authorization.
- `EventStore` and `EventObserver` for persistence and event delivery.
- `Hook` for deterministic checks before model calls and around tool execution.

## Workspace crates

| Package | Facade feature/module | Responsibility |
| --- | --- | --- |
| `agent-harness-core` | Always available as `agent_harness::core` | Thread/turn loop, model and tool protocols, capability projection, exact approval, hooks, cancellation, events, durable receipts, and recovery. |
| `agent-harness` | N/A | Feature-gated facade. It enables no optional features by default. |
| `agent-harness-context-fs` | `context-fs` / `context_fs` | Hierarchical `AGENTS.md` rules, skill discovery and selection, transcript compaction, optional archived output retrieval, and context-size enforcement. |
| `agent-harness-memory` | `memory` / `memory` | In-memory or JSONL advisory memory, lexical recall, and a frozen recall snapshot for each turn. |
| `agent-harness-executor-process` | `process-executor` / `process_executor` | Workspace-scoped file tools plus explicit local and Linux Bubblewrap process runners. |
| `agent-harness-provider-openai` | `provider-openai` / `provider_openai` | OpenAI-compatible Chat Completions with optional streaming and a replaceable HTTP transport. |
| `agent-harness-eval` | Standalone CLI; optional `live` feature | Paired offline core/task fixtures, retained evidence and metrics; opt-in pinned provider runs. |
| `agent-harness-task` | `task` / `task` | Immutable criteria, exact-content acceptance, attempt budgets, retained artifacts, and a versioned task journal. |
| `agent-harness-task-ledger` | `task-ledger` / `task_ledger` | Idempotent background-task submission, worker leases, heartbeat, cancellation, recovery, and delivery acknowledgement. |
| `agent-harness-app-server` | `app-server` / `app_server` | Line-oriented JSON-RPC 2.0 thread and turn control plane. |
| `agent-harness-tui` | `tui` / `tui` | Crossterm UI, background turns, event display, cancellation, and interactive exact-action approval. |

`agent-harness-core` does not depend on any of the optional crates or on a TUI framework.

## Core safety invariants

### Capability projection is fail-closed

Policy access has three levels:

| Access | Model visibility | Execution behavior |
| --- | --- | --- |
| `Deny` | The tool definition is omitted from the model request. | A fabricated or stale call is denied and receives a receipt. |
| `Ask` | The tool definition is visible. | Execution requires an `ApprovalProvider` decision. |
| `Allow` | The tool definition is visible. | Execution can proceed without interactive approval. |

`CapabilityPolicy::deny_by_default()` denies every tool that is not explicitly granted. The runtime computes an effective projection from registered tools and policy. If a parent capability projection is supplied for a child agent, each child grant is restricted by the corresponding parent grant; a child cannot expand its parent's authority.

Visibility is not the only check. The effective projection is checked again when a tool call is handled, so a model cannot gain access by emitting the name of a hidden tool.

### Approval binds to a normalized action

Tools have separate `prepare` and `execute` phases:

1. `prepare` validates model arguments, resolves paths and defaults, describes effect and retry safety, and returns a `PreparedToolCall` containing a `CanonicalAction`.
2. Hooks, audit events, and an approver inspect that canonical action.
3. An approval is accepted only if the returned action is exactly equal to the prepared action.
4. `execute` receives the already prepared value rather than the original model arguments.

This prevents a tool from presenting one path, timeout, scope, or command for approval and silently executing another.

### Execution is explicit

`AgentRuntime` uses `RejectingExecutor` by default. Registering a tool is therefore not enough to make it executable. An embedding application must deliberately install an executor, such as `DirectExecutor` for trusted in-process tools or a custom process/container/remote boundary.

`DenyAllApprovals` is also the default approval provider. A tool with `Ask` access remains denied until an application supplies an approval implementation.

### Receipts are part of the protocol

Every accepted model-emitted call is closed with a `ToolReceipt`, including unknown tools, denied actions, malformed arguments, failed executions, cancelled calls that have not started, and actions whose outcome cannot be determined after a crash. Structurally invalid model responses, such as responses that reuse a call ID, fail the turn before those calls enter the transcript.

| Receipt status | Meaning |
| --- | --- |
| `succeeded` | Execution returned a value. |
| `failed` | Arguments or execution failed with a known result. |
| `denied` | Policy, a hook, approval, or cancellation before preparation prevented execution. |
| `unknown` | Execution started, but no durable result exists; the side effect may have happened. |

A successful tool result is not sent to the model until its receipt has been accepted by the event store. If execution crossed the executor boundary but receipt persistence fails, the runtime returns `ReceiptPersistenceUnknown` instead of continuing as though the outcome were known.

### Prompts are context, not authority

Directory rules, selected skill bodies, recalled memory, and volatile prompt segments are delivered to the model. They do not enter the policy engine and cannot change the capability projection. Memory is explicitly labelled advisory when added to a prompt.

## Runtime lifecycle

A turn proceeds as follows:

1. Verify that the thread exists and prevent concurrent turns on the same thread within the runtime.
2. Recover interrupted protocol edges for that thread without replaying external actions.
3. Persist `TurnStarted` and the user message.
4. Rebuild the transcript from durable user, assistant, and receipt events.
5. Project the registered tools through policy and the optional parent capability ceiling.
6. Compile context for the current iteration and run `before_model` hooks.
7. Persist context/model-request events, invoke the `ModelAdapter`, validate tool-call IDs, and persist the assistant message.
8. Validate the stop reason: only `EndTurn` without tool calls completes successfully, and only `ToolUse` with calls can proceed to execution. Truncated or unrecognized stops fail the turn; partial output remains in the event log and any accepted calls receive denied receipts.
9. For each tool call, check registration and policy, prepare the canonical action, and run `before_tool` hooks.
10. If access is `Ask`, persist the approval request and resolution and require an exact action match.
11. Persist `ToolExecutionStarted`, cross the configured executor boundary, and durably append the resulting receipt.
12. Run `after_tool` hooks, add the receipt to the transcript, and begin the next model iteration.

The default limit is 32 model iterations per turn. Call IDs must be non-empty and unique for the entire turn. Hook failures and terminal turn states are also recorded as events.

`MaxTokens` and `Other` return `RuntimeError::IncompleteModelResponse`; contradictory stop reasons and tool calls return `InvalidModelResponse`. The runtime does not automatically continue a truncated response. Cancellation is checked again after a model response, so a cancellation received during the model call cannot become successful completion.

Cancellation is cooperative. The runtime checks the token before model iterations and tool calls, tools receive the same token in `ToolExecutionContext`, and any remaining unhandled calls receive denied receipts before the turn is marked cancelled.

## Getting started

### Prerequisites

- Rust with Cargo. The verified reliability baseline uses Rust 1.98.0; the workspace declares a 1.85 minimum that has not yet been validated by an MSRV check.
- `curl` on `PATH` when using the included provider transport.
- Linux and `bwrap` when using the TUI's default shell runner.
- An OpenAI-compatible Chat Completions endpoint and model name for live model calls.

### Run the API-free TUI demo

This mode requires neither credentials nor Bubblewrap because tools are disabled:

```bash
cargo run -p agent-harness-tui -- --demo --no-tools --workspace .
```

The demo model echoes user input. It is a terminal and event-flow smoke test, not a model-quality demonstration.

If dependencies are already cached, add Cargo's `--offline` flag:

```bash
cargo run -p agent-harness-tui --offline -- --demo --no-tools --workspace .
```

### Run the minimal core example

The example registers an in-process `echo` tool, uses a scripted model, records events in memory, and verifies that the durable receipt appears in the next model request:

```bash
cargo run -p agent-harness-core --example minimal
```

The complete source is in [`crates/harness-core/examples/minimal.rs`](crates/harness-core/examples/minimal.rs).

### Connect the TUI to a live endpoint

```bash
export HARNESS_API_URL="https://api.openai.com/v1/chat/completions"
export HARNESS_MODEL="<model-name>"
export HARNESS_API_KEY="<token>"

cargo run -p agent-harness-tui -- --workspace .
```

`OPENAI_API_KEY` is used as a fallback when `HARNESS_API_KEY` is absent. The default endpoint is `https://api.openai.com/v1/chat/completions`, so `HARNESS_API_URL` is optional for that endpoint.

For the validated DeepSeek setup, keep the key in the host configuration directory:

```sh
export HARNESS_API_URL="https://api.deepseek.com/chat/completions"
export HARNESS_MODEL="deepseek-flash"
export HARNESS_API_KEY="$(cat "${XDG_CONFIG_HOME:-$HOME/.config}/nausicaa/deepseek.key")"
cargo run -p agent-harness-tui --offline
```

The TUI takes the **complete endpoint**, so the base URL `https://api.deepseek.com`
needs `/chat/completions` appended. See the
[DeepSeek validation report](crates/provider-openai/reports/2026-09-12-deepseek.md)
for observed streaming, cancellation and phase timings. Do not put the key in
repository configuration or command arguments. The TUI trims surrounding key
whitespace, including the CR left by `$(cat ...)` on CRLF files. Interior CR/LF
remains invalid and is rejected before any HTTP request is sent.

### TUI options and controls

```text
--demo                Use the built-in offline demo model
--workspace <path>    Set the workspace and event-store location
--endpoint <url>      Set the OpenAI-compatible Chat Completions URL
--model <name>        Set the provider model name
--request-timeout <s> Model request deadline (1–600 seconds; default 120)
--max-output-tokens <n> Completion cap (1–131072; default 4096)
--temperature <n>     Sampling temperature (0–2; omitted by default)
--max-model-iterations <n> Requests per turn (1–128; default 32)
--history-groups <n>  Complete transcript groups retained (1–2000; default 200)
--no-stream           Disable SSE for endpoints that only support JSON replies
--no-tools            Do not register the workspace tools
--unsafe-local-exec   Run shell commands directly on the host
-h, --help            Show command help
```

Command-line values take precedence over environment settings. Request options also
accept `HARNESS_REQUEST_TIMEOUT`, `HARNESS_MAX_OUTPUT_TOKENS`,
`HARNESS_TEMPERATURE`, `HARNESS_MAX_MODEL_ITERATIONS`, and
`HARNESS_HISTORY_GROUPS`; endpoint/model use `HARNESS_API_URL`/`HARNESS_MODEL`.
API keys are read from `HARNESS_API_KEY` and then `OPENAI_API_KEY`. Invalid,
missing, duplicate, and unknown options fail before opening the terminal or network.

The TUI now sends a default `max_completion_tokens` cap of 4096; previous versions
left output uncapped by the client. Providers must support that field and the
selected value. Temperature is omitted unless supplied. Timeout is a whole-model-
request deadline, not a shell timeout or a whole-turn budget. Increasing it does
not reduce endpoint latency. Transcript groups are not a token budget.

Inside the TUI:

- Enter sends a message when no turn is active.
- `/cancel` requests cancellation of the active turn.
- Ctrl-C cancels an active turn and stays in the UI; when idle it exits.
- `/quit`, `/exit`, or Escape exits (Escape denies an approval when one is shown).
- `y` approves the displayed canonical action.
- `n` or Escape denies a pending approval.

The default tool policy is:

| Tool | Access | Notes |
| --- | --- | --- |
| `read_file` | `Allow` | Reads a UTF-8 file under the workspace after path validation. |
| `write_file` | `Ask` | Displays the normalized path and full canonical arguments before approval. |
| `shell` | `Ask` | Uses Bubblewrap by default, with no network and the workspace as its only writable host bind. |

TUI events are stored at `<workspace>/.agent-harness/events.jsonl`.

### Inspect a saved TUI turn

The interactive header shows the thread ID, and each turn-start entry shows
its turn ID. To find IDs in an older journal, list the saved turn starts with
`jq` from the workspace root:

```sh
jq -Rr 'fromjson? | select(.event.type == "turn_started") | [.thread_id, .turn_id] | @tsv' .agent-harness/events.jsonl
```

After closing the live session, pass both IDs to the terminal status command:

```sh
cargo run -p agent-harness-tui --offline -- status THREAD_ID TURN_ID --workspace .
```

The command prints JSON with the state and `unknown_call_ids`. It requires an
existing journal and opens it read-only, without starting a model, registering
tools, or running recovery. On Linux and macOS it reports a lock error while
another cooperating process owns the journal. It reads complete records before
an incomplete final JSON value and leaves the original bytes in place.
A `resumable` result identifies a saved model boundary. Use the app server for
explicit recovery or continuation.

### Live TUI progress

Live requests use SSE by default; use `--no-stream` for endpoints without SSE.
The live preview is labelled **draft (unvalidated)** and keeps only the latest
64 KiB. A validated durable assistant message replaces it; interrupted drafts are
cleared and never replayed. Tool arguments are not streamed into execution.
The status line shows elapsed request/turn time and waiting, receiving, approval,
tool-execution or cancelling state. Cancellation also denies pending approvals.
Exit requests cancellation and waits up to two seconds for the turn worker.
Built-in shell runners observe cancellation during execution. Legacy adapters and
custom blocking runners may take longer to stop.

Each finished model request shows DNS/TCP/TLS durations, elapsed time to first
byte and first text, and total request time. `unknown` means no measurement, not
zero. First byte may be headers or keepalives, and these measurements cannot split
upstream queue time from inference. They help distinguish connection overhead
from time spent waiting for visible output; they do not make a slow endpoint faster.

The same request metrics are appended to
`<workspace>/.agent-harness/request-metrics.jsonl` (version 1), with thread/turn/
iteration identity and completed/failed/cancelled outcome. This separate diagnostic
file excludes prompts, generated text, tool arguments and credentials. It is
best-effort, not fsynced execution evidence; write errors are shown in the UI.
Completed HTTP requests do not establish task acceptance. Existing event journals
need no migration. UI progress coalesces tokens and retains at most 16 pending
request summaries; the metric file is not rotated automatically.

> **Warning:** `--unsafe-local-exec` selects `LocalProcessRunner`. Shell commands then inherit host-level process access and are not sandboxed. The conspicuous option name is intentional.

## Using Nausicaa as a library

The facade always exposes the core and enables optional planes through features:

```toml
[dependencies]
agent-harness = { path = "crates/harness", features = [
    "context-fs",
    "memory",
    "process-executor",
    "provider-openai",
] }
```

Within this repository the path above is correct. External path users should point it at their local checkout. Enable everything with `features = ["full"]`, or depend directly on individual workspace crates.

The facade maps features to modules such as `agent_harness::context_fs`, `agent_harness::process_executor`, and `agent_harness::provider_openai`.

### Minimum runtime assembly

`AgentRuntime::new` requires five application choices:

| Input | Purpose |
| --- | --- |
| `Arc<dyn ModelAdapter>` | Converts compiled context and visible tools into a model response. |
| `Arc<dyn EventStore>` | Durably appends and reloads runtime events. |
| `Arc<dyn ContextCompiler>` | Builds ordered prompt segments and transcript messages. |
| `ToolRegistry` | Holds tool schemas and implementations. An empty registry is valid. |
| `Arc<dyn ToolPolicy>` | Projects registered tools to `Deny`, `Ask`, or `Allow`. |

Optional builder methods install policy context, a parent capability ceiling, an approval provider, an executor, hooks, observers, and `RuntimeConfig`.

The basic control flow is:

```rust
let runtime = AgentRuntime::new(model, store, compiler, tools, policy)
    .with_executor(executor);

let thread_id = runtime.start_thread()?;
let outcome = runtime.run_turn(&thread_id, "Do the work").await?;
println!("{}", outcome.content);
```

The core does not select an async runtime. Its public model, approval, executor, and tool boundaries return `BoxFuture`, allowing the embedding application to choose its own executor. The default provider path runs supervised curl requests on worker threads and wakes its future; an optional native reqwest transport runs on the host's Tokio runtime. Process runners still block internally but check a cancellation token signalled from another thread.

### Implementing a tool

A custom `Tool` should:

1. Return a stable name, description, and JSON input schema from `definition`.
2. Reject invalid model arguments in `prepare`.
3. Resolve aliases, defaults, paths, scope, effect kind, and retry safety before returning a `CanonicalAction`.
4. Preserve the original call ID and tool name.
5. Execute only the prepared action and honor cooperative cancellation where practical.

Tool registration rejects empty or duplicate names. A tool implementation cannot make itself visible; visibility still comes from effective policy.

## Context, skills, and memory

### Filesystem context compiler

`FsContextCompiler` constructs context deterministically from:

1. configured stable prompt segments;
2. directory rules from project root to the current directory;
3. a compact index of discovered skills;
4. the complete bodies of explicitly selected skills;
5. configured volatile segments; and
6. an explicit compaction notice when older transcript groups were omitted.

For each directory, `AGENTS.override.md` takes precedence over `AGENTS.md`. Only one is loaded from that directory. Rule paths are canonicalized, the current directory must remain under the project root, and symlinked rule files cannot escape the root.

A skill root may contain Markdown files or child directories containing `SKILL.md`. The scanner uses `name` and `description` frontmatter when present, with basic path and first-prose-line fallbacks. Every discovered skill contributes only its summary to the index; full text is loaded only for names in `selected_skills`.

Transcript compaction keeps complete groups from the end of the conversation. An assistant message containing tool calls and its following receipts form one indivisible group, so compaction does not intentionally separate a request from its result. The compiler reports how many groups were omitted and never invents a semantic summary. An optional character budget fails context compilation when the retained prompt and transcript are still too large.

### Long tool outputs

`ExternalOutputCompiler` replaces large tool `output` values in cloned model
context with version-1 archive references before inner compilation. It preserves
call IDs, receipt status, action, errors and the original durable receipt. For
example, compose a filesystem compiler and an archive outside the tool workspace:

```rust
let archive = Arc::new(OutputArchive::new("/host/private/task-outputs", 16 * 1024 * 1024)?);
let compiler = ExternalOutputCompiler::new(base_compiler, archive.clone(), 4096);
// If using task acceptance, wrap this with TaskContextCompiler as the outermost layer.
tools.register(ReadOutputTool::new(archive))?;
// The host must separately grant read_output access through its normal policy.
```

These types are re-exported by `agent_harness::context_fs`. `read_output` accepts
`call_id`, optional byte `offset` (default 0), and `limit` (default 2048; 4–4096).
It reads only the current thread's archive. Pages report `text`, `next_offset`,
`total_bytes`, and `eof`; join text pages to recover the serialized JSON output.
UTF-8 boundaries are preserved. Retrieval pages are not externalized again.

Snapshots are immutable under `(thread_id, call_id)` and survive reopening.
Conflicts and storage failures fail context compilation. The archive requires a
trusted exclusively owned directory and filesystem hard links; IDs over 96 UTF-8
bytes are rejected rather than truncated. The host owns retention and cleanup of
unpublished `.pending-*` files after a crash. This reduces request size, not the
core event store's memory usage. Compaction can still omit old reference-bearing
groups; there is no automatic archive search/index or garbage collection.

### Advisory memory

`agent-harness-memory` provides `InMemoryStore` and append-only `JsonlMemoryStore`. The default recall algorithm ranks records by case-insensitive lexical overlap, an exact-phrase bonus, recency, and stable ID ordering.

`MemoryContextCompiler` decorates another compiler. On the first compile of a turn it recalls records using the latest user message, then freezes that result for every subsequent model iteration in the same turn. Memory writes during a turn therefore become visible only to later turns. Recalled text is added as an advisory prompt segment and has no path to tool policy or approval.

## Workspace tools and process isolation

`register_workspace_tools` installs three tools:

### `read_file`

- Accepts a non-empty relative path without `..` or absolute components.
- Canonicalizes the existing target and requires it to be a file inside the workspace.
- Reads UTF-8 content only.
- Uses a 1 MiB default limit, configurable through `ReadFileTool`.
- Produces a read-only, safely retryable canonical action.

### `write_file`

- Accepts a relative path, UTF-8 content, and optional `create_directories` flag.
- Rejects paths whose existing target or nearest existing ancestor resolves outside the workspace.
- Rechecks the target immediately before writing, including after creating parent directories.
- Uses a 1 MiB default content limit, truncates or creates the file, and calls `sync_data`.
- Produces a workspace-write, idempotent canonical action.

### Optional editing tools

`register_editing_tools(&mut tools, &workspace)` adds three tools separately from
`register_workspace_tools`. Embedders must explicitly grant their tool names;
registration alone grants no access. The TUI registers both sets unless
`--no-tools` is set, permits the two readers, and asks approval for `apply_patch`.

| Tool | Arguments | Behavior |
| --- | --- | --- |
| `read_file_page` | `path`, optional byte `offset` (default 0), `limit` (default 4096; 4–16384) | Returns UTF-8 `content`, `total_bytes`, and nullable `next_offset`; follow that offset to avoid splitting characters. |
| `search_files` | `paths` (1–32 explicit relative files), `query` (nonempty single-line literal, at most 1024 bytes) | Case-sensitive search; returns up to 100 matching lines with relative path, one-based line, zero-based byte offset and an excerpt of at most 200 characters, plus `truncated`. |
| `apply_patch` | `path`, `old_text`, `new_text` | Replaces exactly one occurrence in an existing file; empty, missing or ambiguous old text fails, including overlapping matches. |

All three accept UTF-8 regular files up to 1 MiB and revalidate prepared paths at
execution. Pages are live reads, not retained snapshots; concurrent changes can
invalidate a continuation. Search does not recurse or interpret regexes. Use the
returned byte offset with `read_file_page` for more context.

For example, `apply_patch` arguments
`{"path":"src/lib.rs","old_text":"return 1;","new_text":"return 2;"}`
prepare an action containing the canonical path, exact old/new fragments and full
`before`/`after` snapshots for review. Execution compares the entire file with
`before`, then writes only the prepared `after`. A changed file requires a new
call and approval. The resulting file is also limited to 1 MiB. Patches are marked
unsafe to retry; a write, truncate or sync error returns an unknown outcome.

This is optimistic conflict detection, not a filesystem transaction. Hosts must
serialize other writers; changes between the final comparison and write cannot
be excluded. Each call changes one file in place (including other hard links to
that inode); multi-file work uses separate calls and receipts, without rollback.
A crash may leave a partial write. Existing `write_file` behavior and registration
are unchanged. There are no event-format migrations; replay preserves the new
canonical arguments as ordinary JSON and never re-executes them automatically.

### `shell`

- Runs `/bin/sh -lc <command>` in the workspace.
- Uses a 30-second default timeout clamped to a 120-second default maximum.
- Captures stdout and stderr separately and reports exit code, timeout, and truncation flags.
- Produces a workspace-write action marked unsafe to retry.

The TUI configures a 1 MiB output cap for each process stream.

On Unix, process runners create a separate process group and kill its remaining members on cancellation, timeout or when the foreground command exits. Output pipes are drained without blocking, with at most a 250 ms cleanup window after termination begins; streams still open at that point are marked truncated. Background processes should use a separately managed execution instead of being orphaned from a foreground shell. A descendant that deliberately creates a new session can escape local process-group cleanup; bounded output draining still returns, but OS sandboxing is required for stronger containment.

`ProcessRunner::run_controlled` accepts the turn cancellation token. Built-in local
and Bubblewrap runners check it between bounded pipe-drain batches (10 ms polling),
then terminate the owned process group on Unix using the existing 250 ms cleanup
window. Non-Unix cancellation kills only the direct child and schedules reaping.
These are bounded polling/cleanup intervals, not a hard real-time guarantee.
The runner remains synchronous; a host must signal cancellation from another
thread, as the TUI does. Custom runners should override `run_controlled`; the
legacy default only checks before and after `run`.

A cancelled running shell returns `ProcessError::Cancelled`, mapped by `ShellTool`
to `ToolError::OutcomeUnknown`. Core persists an `Unknown` receipt before
`TurnCancelled`, closes unexecuted accepted calls as denied, and never retries the
interrupted command automatically. Effects already made are not rolled back.
Captured output is not returned on cancellation; inspect artifacts and reconcile
unknown effects explicitly. Existing receipt/event formats need no migration;
exhaustive matches on the two public error enums need their new variants handled.

The opt-in Linux cancellation integration test requires installed `bwrap` and
permitted user namespaces:

```sh
cargo test -p agent-harness-executor-process --offline bubblewrap_cancellation -- --ignored
```

`BubblewrapRunner` is the default TUI backend. It unshares namespaces, does not share the network namespace by default, clears the environment, mounts `/usr`, `/bin`, `/lib`, and `/lib64` read-only when present, provides isolated `/proc`, `/dev`, and `/tmp`, and makes the workspace its only writable host bind. Additional read-only binds and network access must be enabled explicitly in code.

`LocalProcessRunner` is an explicit unsandboxed alternative. File path and symlink checks reduce accidental workspace escape for `read_file` and `write_file`, but path validation alone is not equivalent to operating-system isolation.

## Persistence and crash recovery

The core includes `MemoryEventStore` for tests and ephemeral embeddings and `JsonlEventStore` for local persistence. Each JSONL append is written, flushed, and `sync_data`'d before it is reported as successful. Observers are notified only after that append succeeds.

`JsonlEventStore::open` repairs an unterminated final record only when parsing fails due to unexpected EOF. It first durably archives the raw tail beside the log as `<log>.torn-<event-id>`, then truncates to the valid prefix. `recovered_tail_path()` exposes the archive path for that open. A complete final JSON record missing only its newline is preserved and the newline restored. Other corruption, including malformed newline-terminated records, remains an error. After an append I/O failure, that store instance rejects further writes until reopened. This tail-repair behavior currently applies to the core event store, not the separate memory or task-ledger JSONL stores.

Important runtime events include thread and turn boundaries, user and assistant messages, compiled-context metadata, approval requests and decisions, prepared actions, execution starts, receipts, hook failures, cancellation, and terminal turn results. Replaying user, assistant, and receipt events reconstructs the model transcript.

Recovery deliberately closes incomplete protocol edges without replaying side effects:

| Last durable state for a call | Recovery result |
| --- | --- |
| Assistant requested the call, but preparation was not recorded | Record a failed receipt: interrupted before preparation. |
| `ToolPrepared` exists, but `ToolExecutionStarted` does not | Record a failed receipt: execution is known not to have begun. |
| `ToolExecutionStarted` exists, but no receipt exists | Record an `unknown` receipt because the action may have happened. |
| A receipt already exists | Leave the call unchanged. |

Every interrupted open turn is then marked failed. `run_turn` performs recovery before starting new work on the thread, and callers can invoke recovery explicitly through the core API or app server.

`AgentRuntime::recover` shares the per-thread guard with turn execution,
including across runtimes backed by the same built-in event store. On Linux
and macOS a JSONL event store also holds an exclusive advisory file lock until
close. The lower-level `recover_thread` API requires the caller to ensure
exclusive ownership.

Embedders can use `run_resumable_turn` and later `resume_turn` with the original
thread and turn IDs. Call resume before starting new work on the thread or
invoking terminal recovery. A durable model boundary can continue under the
host's current policy. Interrupted approval, incomplete batches and unknown
receipts require explicit recovery. Version 1 excludes hooks and process-local
task budgets. The app server exposes the same opt-in boundary through JSON-RPC.

## JSON-RPC app server

`AppServer::serve` reads one JSON-RPC 2.0 value per line and writes one response per line. Requests without an `id` are treated as notifications and produce no response. This crate is a library; the workspace does not currently ship a standalone app-server binary.

| Method | Parameters | Result |
| --- | --- | --- |
| `server/health` | `{}` | `{ "status": "ok" }` |
| `thread/start` | `{}` | A newly generated `thread_id`. |
| `thread/events` | `thread_id`, optional `after_sequence` | Durable event envelopes with sequences strictly greater than the cursor. Supply the last seen sequence when polling for new events. |
| `thread/recover` | `thread_id` | Receipts created and turns failed during recovery. |
| `turn/start` | `thread_id`, `input`, optional `resumable` | A generated `turn_id`. Pass `resumable: true` to write v1 continuation metadata. |
| `turn/status` | `turn_id`, optional `thread_id` | With both IDs, returns journal and ownership status and `unknown_call_ids`. The turn-ID-only form returns the legacy process-local worker state. |
| `turn/resume` | `thread_id`, `turn_id` | Schedules explicit continuation of an eligible turn. The worker rechecks eligibility under the same thread guard used by recovery. |
| `turn/cancel` | `turn_id` | Confirms that cooperative cancellation was requested. |

Example request:

```json
{"jsonrpc":"2.0","id":1,"method":"thread/start","params":{}}
```

Example response shape:

```json
{"jsonrpc":"2.0","id":1,"result":{"thread_id":"thread-generated-id"}}
```

After reconnecting to the same event store, query `turn/status` with both IDs.
The response reports `running` while the core owns that journaled turn,
`completed`, `failed`, or `cancelled` for terminal events, and `resumable` or
`recovery_required` for interrupted turns. A turn becomes visible when its
start event is durable. `unknown_call_ids` includes interrupted executions
without receipts and recorded unknown receipts, including after recovery.
Querying status only reads the journal. Clients can fetch details with
`thread/events` and explicitly call `turn/resume` or `thread/recover`. The
turn-ID-only status also exposes worker failures before the initial journal
write, including a continuation rejected after scheduling.

The server uses standard JSON-RPC codes for parse errors, invalid requests, unknown methods, invalid parameters, and internal runtime errors.

## Task acceptance

Enable facade feature `task` or depend on `agent-harness-task`. The core turn API
remains unchanged. A trusted host can record independent acceptance:

```rust
use agent_harness_task::{ArtifactRef, Budget, Criterion, TaskJournal, TaskSpec};

let mut task = TaskJournal::create("task.jsonl", TaskSpec {
    objective: "Produce a greeting".into(),
    criteria: vec![Criterion {
        id: "greeting".into(),
        artifact_id: "greeting.txt".into(),
        expected: "hello\n".into(),
    }],
    budget: Budget { max_attempts: 2 },
})?;
task.start_attempt("host-generated-core-turn-id")?; // before generation
// Run the core turn; collect all its receipts and independently read artifacts.
task.verify(vec![ArtifactRef {
    id: "greeting.txt".into(),
    content: std::fs::read_to_string("greeting.txt")?,
}], receipts)?;
println!("{:?}: {:?}", task.state().status, task.state().remaining_work);
```

`receipts` above is the complete `Vec<ToolReceipt>` from the associated core turn.
Only `NeedsRepair` permits another attempt; supply `remaining_work` as advisory
context while keeping the same policy. The last attempt still gets verified.
Missing, duplicate or mismatching required artifacts cannot succeed; unknown
receipts block the task. All supplied receipts and UTF-8 snapshots are retained.
`TaskJournal::open` replays validated version-1 records; an interrupted running
attempt must be reconciled by the host or explicitly blocked, never blindly retried.
The host owns exclusive journal access and snapshot retention. This separate
format changes no existing core or task-ledger records.

Wrap a compacting compiler with `TaskContextCompiler::new(inner, &spec)` to pin
the immutable objective and required criteria in every request. Use it as the
outermost compiler, scoped to one task. Its segment is advisory context and does
not grant tools. It adds content after the inner compiler's character check;
combine it with final provider-request accounting when enforcing a token window.

Run the paired offline baseline with a new output directory:

```sh
cargo run -p agent-harness-eval --offline -- --output /tmp/nausicaa-eval-v1
```

See [the evaluation guide](crates/eval/README.md) for metric definitions, retained
evidence, development/held-out fixtures, and explicit opt-in live configuration.
The scripted suite measures acceptance behavior, not live model quality.

## Background task ledger

`JsonlTaskLedger` is a separate durable primitive for work that outlives an interactive turn. It supports:

- idempotent submission keyed by an application-provided string;
- oldest-first pending-task claims;
- worker identity, leases, and heartbeats;
- success, failure, and cancellation terminal states;
- `unknown` recovery when a running worker lease expires; and
- explicit acknowledgement that a terminal result was delivered.

The normal state flow is:

```text
pending --claim--> running --succeed/fail--> succeeded/failed
   |                  |                         |
   +----cancel--------+------cancel----------> cancelled
                      |
                      +--expired lease-------> unknown

terminal state -> delivery pending -> delivery acknowledged
```

Submitting the same idempotency key returns the original task even if the new payload differs. Claiming increments the attempt count. An expired running lease becomes `unknown`, not `pending`, because its side effects may already have happened and automatic replay would be unsafe.

`heartbeat`, `succeed`, and `fail` require a `LeaseToken` from the claimed task and the current time in Unix milliseconds supplied by the trusted host. Both worker identity and claim attempt must match, and `now_unix_ms` must be strictly earlier than the current expiry. Heartbeats must extend that expiry; an expired lease cannot be revived even before `recover_expired` runs. The token identifies a claim, not an authenticated user. Existing serialized ledger records remain compatible because tokens are derived from the existing worker and attempt fields.

The worker API now takes `(task_id, token, now_unix_ms, ...)`; migrate callers that previously passed only a task ID or worker name. In this example, `ledger` is an existing `JsonlTaskLedger` and `now_ms()` reads the trusted host clock:

```rust
if let Some(task) = ledger.claim_next("worker-1", now_ms(), 30_000)? {
    let token = task.lease_token().expect("claimed task has a lease");
    let now = now_ms();
    ledger.heartbeat(&task.id, &token, now, now + 60_000)?;
    ledger.succeed(&task.id, &token, now_ms(), serde_json::json!({ "ok": true }))?;
}
```

The ledger is a storage/state-machine component. It does not include a resident worker service, gateway, scheduler, or channel router.

## OpenAI-compatible provider details

`OpenAiCompatibleAdapter` maps ordered prompt segments to system messages, transcript entries to user/assistant/tool messages, and visible `ToolDefinition` values to Chat Completions function tools. It maps provider tool calls, finish reasons, and token usage back into the core protocol.

`OpenAiConfig` supports endpoint, model, optional bearer key, optional organization, timeout, and additional request-body fields. The included `CurlTransport` accepts only HTTP(S) URLs and sends its generated curl configuration—including headers and request body—through stdin instead of exposing the bearer token in process arguments. `HttpTransport` can be replaced for another HTTP stack or for deterministic tests.

For a model-specific final request budget, install a trusted `RequestTokenCounter`
with `OpenAiCompatibleAdapter::with_request_budget(RequestBudget {
context_window_tokens, reserved_output_tokens }, counter)`. The counter receives
the exact final JSON body, including mapped messages, tool schemas, extension
fields and output cap. The adapter checks input usage against the window minus
the reserved output allowance before calling the transport. There is no built-in
universal tokenizer; the counter must reject unsupported models or fields.

With this option enabled, a missing output cap becomes `max_completion_tokens`
equal to the reservation. An existing positive `max_tokens` or
`max_completion_tokens` may be smaller, but conflicting, invalid or oversized caps
fail without transport or retry. Accounting errors and over-budget requests also
fail without transport. This is a per-request window guard, not a cumulative task
cost budget or automatic compaction. Existing callers remain unbudgeted by default.

`extra_body` cannot provide `tools`, legacy `functions` or `function_call` schemas;
register tools and grant access through the runtime instead. When no projected
tools remain, `tool_choice` is removed too. This closes a model-visibility gap for
empty projections; execution policy checks remain in force.

The default adapter path runs curl on a worker thread. Opt into SSE with
`.with_streaming(true)` and attach a `ModelProgressObserver` using
`AgentRuntime::with_model_observer`. Text deltas are unvalidated previews; only a
complete HTTP response with a finish reason and `[DONE]` becomes a model response.
Incomplete streams never expose tool fragments to execution. Non-streaming is
the adapter default. Model retries are opt-in at the runtime boundary.

`ModelAdapter::complete_controlled` accepts cancellation and progress observers;
its default delegates to legacy `complete`. Curl observes cancellation (including
a dropped request future), kills the child and arranges reaping. Custom transports
must override `post_json_controlled` to support streaming or in-flight cancellation.
Request diagnostics expose DNS, TCP and TLS durations, first-byte and first-text
elapsed times, and total host elapsed time. First byte includes headers/keepalives;
it is not first model text or a measurement of upstream queue time. Missing timings
are unknown, especially on cancellation or transport failure.

### Task budgets and model retries

For one task, create a `TaskBudget` from its total duration, verification
reserve, and generation token limit. Install the same budget handle with
`AgentRuntime::with_task_budget` and
`OpenAiCompatibleAdapter::with_task_budget`. Install the adapter's
`RequestTokenCounter` first. Use `verification_remaining()` to bound the
host verifier. Each admitted request reserves counted input and the output
cap for every requested choice, including when the provider later fails to
return usage.

Use `AgentRuntime::with_model_retry` to install a `ModelRetryPolicy` and
a host `RetryTimer`. The runtime retries eligible model errors within the
same logical iteration. Existing turns remain single-attempt per iteration
unless the embedding enables the policy.

### Native asynchronous transport

Enable provider feature `reqwest-transport`, or facade feature `provider-reqwest`,
then use `OpenAiCompatibleAdapter::new_async(config, Arc::new(ReqwestTransport::new()?))`.
This uses reqwest/Rustls without a per-request blocking worker or curl process.
The host must poll it on a Tokio runtime with I/O and time enabled, for example
`tokio::runtime::Builder::new_current_thread().enable_all().build()?`.
`ReqwestTransport`'s rustdoc includes a complete compilable example. The core
remains runtime-independent; other native implementations can implement
`AsyncHttpTransport` without enabling reqwest.

The constructor reuses the same model mapping, policy-projected tool schemas,
final request budget and `.with_streaming(true)` option. The TUI and existing
`new(config, transport)` callers continue using their configured blocking transport;
`full` does not implicitly choose a native runtime or change the TUI backend.
Facade defaults still enable no optional features.

Native requests enforce the configured deadline (zero retains the curl path's
one-second minimum), poll cancellation every 10 ms while waiting for network I/O,
and drop the in-flight response on cancellation or future abandonment. Polling
and timeout responsiveness depend on the host driving Tokio and returning from
observers promptly. Normal completion requires the entire HTTP body and, for
SSE, a finish reason and `[DONE]`; partial tool calls never enter the transcript.
Response retention is capped at 8 MiB and SSE frames retain their 1 MiB limit.

Redirects, client retries and idle connection pooling are disabled. This makes
request ownership explicit; it does not cancel remote generation or refund
provider usage. DNS resolution may still use Tokio's resolver facilities; this
is async HTTP I/O, not a guarantee that every library operation is thread-free.
HTTPS uses Rustls with WebPKI roots. Custom roots, client injection, proxy controls
and native TUI selection are outside this slice.

Diagnostics retain total and first-text elapsed time. DNS/TCP/TLS and the exact
first wire-byte time are unavailable and remain `None`; an abandoned future
reports cancellation with total time and unknown phases. Protocol errors and
cancellation are nonretryable. I/O errors and HTTP 429/5xx can be retried by
the opt-in runtime policy. HTTP error excerpts are bounded;
request URLs are removed from reqwest I/O errors. These are diagnostic changes,
not durable event/schema migrations. Existing APIs and serialized history remain
compatible.

The lockfile retains `idna_adapter` 1.2.0 and compatible ICU dependencies because
a newer transitive `yoke-derive` release failed the actual Rust 1.85 build despite
compatible metadata. Revalidate the minimum toolchain when updating dependencies.
Local HTTP tests cover successful JSON/SSE, cancellation before headers and during
streaming, future abandonment, incomplete tool streams, deadlines, status handling,
response limits, header validation and final request budgets; live TLS/model
quality and hosted macOS results are not established by these fixtures.

## Development and verification

Format, lint, test, and build documentation for every crate and feature:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --offline -- -D warnings
cargo test --workspace --all-features --offline
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --offline
```

Remove `--offline` when dependencies are not already cached. CI first runs
`cargo fetch --locked`, then uses `--locked --offline` for builds and tests.

The minimum supported Rust version is **1.85.0**, tested with the committed lockfile
on Linux. To reproduce that check:

```sh
rustup toolchain install 1.85.0 --profile minimal
cargo +1.85.0 check -p agent-harness --no-default-features --locked --offline
cargo +1.85.0 test --workspace --all-features --locked --offline
```

[CI](.github/workflows/ci.yml) configures Rust 1.85.0 and stable tests on Ubuntu
24.04 and macOS 15, plus formatting, strict Clippy and rustdoc on Linux stable.
The Linux 1.85.0 and stable commands were verified locally; macOS/hosted workflow
results require an actual CI run and are not claimed by this local check. Windows
is outside this initial tested platform matrix.

Default jobs need no live credentials or Bubblewrap. The manual workflow's
`bubblewrap` input enables a separate Linux lifecycle integration job. It probes
namespace availability and fails explicitly if the runner cannot provide it;
it does not disable host security settings or count an unavailable sandbox as a
passing test. That job runs the existing cancellation integration check, not a
comprehensive sandbox containment audit. Workflow labels and boolean inputs follow
[GitHub's workflow syntax](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-syntax).

The core integration tests cover capability restriction, exact-action approval, receipt ordering, abnormal model stops, cancellation, exclusive recovery, durable JSONL replay and torn-tail repair, and hierarchical rules. Optional crates test deterministic compaction, process-group cleanup and bounded output, lease ownership/expiry, and their adapters and state machines. Process tests require Unix process and local IPC facilities; a restricted environment may need an appropriately permitted test runner. Default tests do not require live model credentials.

## Current limitations

- Normal turn completion is not independent task acceptance. The optional task layer checks exact artifact contents supplied by a trusted host; it is not a general code evaluator or automatic scheduler. The paired offline evaluation runner measures this narrow baseline.
- The included provider supports Chat Completions and optional SSE over curl or optional native reqwest/Tokio. Bounded model retries and cumulative task time/token budgets are opt-in. The host supplies a timer, final-request counter, and verification deadline enforcement.
- Deterministic compaction drops complete old message groups and records the count; it does not generate a semantic summary. The character cap is an approximate byte-size check. Optional final provider-request budgeting requires a trusted model-specific token counter; optional output externalization retains original durable receipts and requires explicitly authorized retrieval.
- On Linux and macOS the core JSONL event log has one cooperating process owner. The memory and task-ledger journals still require host-coordinated file ownership.
- Only the core event store repairs incomplete final JSONL records; the memory and task-ledger stores still reject malformed tails.
- Bubblewrap is the only included operating-system sandbox and is Linux-specific. Container, VM, SSH, and cloud-sandbox executors remain extension points.
- Cancellation interrupts built-in curl requests. Built-in shell runners also check cancellation while running. Legacy model adapters, custom blocking transports and custom runners may only observe it after their blocking operation returns.
- The app server's background-turn status table is process-local even when runtime events use durable storage.
- The task ledger has recovery semantics but no resident gateway, routing layer, or distributed worker implementation.
- Parent/child capability intersection is implemented, but a complete subagent/worktree scheduler is not included.
- Workspace path and symlink validation are defense-in-depth checks, not substitutes for a process sandbox.
- Rust 1.85.0 is verified locally on Linux. The hosted matrix tests Linux with Rust 1.85.0 and stable. [GitHub Actions results](https://github.com/Ceskoslov/Nausicaa/actions/workflows/ci.yml)

## Repository layout

```text
crates/
├── harness-core/       # Mandatory safety and agent-loop core
├── harness/            # Feature-gated facade
├── context-fs/         # Optional project rules, skills, and compaction
├── memory/             # Optional advisory long-term memory
├── executor-process/   # Optional file tools and process backends
├── provider-openai/    # Optional OpenAI-compatible adapter
├── eval/               # Paired task acceptance evaluation CLI
├── task/               # Optional deterministic task acceptance
├── task-ledger/        # Optional durable background-task state machine
├── app-server/         # Optional JSON-RPC control plane
└── tui/                # Optional Crossterm library and executable
```

All workspace packages declare `MIT OR Apache-2.0` licensing.
