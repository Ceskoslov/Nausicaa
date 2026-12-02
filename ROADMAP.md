# Nausicaa roadmap

Nausicaa is an embeddable runtime for hosts that need tool authority, durable
execution receipts, and explicit recovery. The core and the default facade
remain usable without a provider, an app server, or an evaluator.

## Verified baseline

- The core projects tools through policy, binds approval to the prepared
  action, and persists execution-start and receipts. Journal replay preserves
  unknown outcomes. The app server exposes read-only turn status and explicit
  model-boundary continuation.
- The fixed exact-content and Rust behavior suites run offline. The Teto
  compatibility workflow checks paired release and hold for exact-content
  evidence. It also checks Rust behavior case verdicts and byte-identical scores
  from saved artifacts. Rust behavior scores are diagnostic.
- Ohmu has a separate candidate compatibility job and owns publication
  reconciliation. The evidence workflow scores a pinned Ohmu producer against
  versioned annotations. These checks exercise the integration without adding
  dependencies to the runtime.

See [architecture](ARCHITECTURE.md), the [evaluation guide](crates/eval/README.md),
and the [compatibility workflow](.github/workflows/teto.yml). The prior roadmap
with its acceptance history is available with `git show ba6ead8:ROADMAP.md`.

## Next standalone work

### Read-only TUI restart status

Use the journal-derived status already available to the app server. Let a user
identify a saved thread and turn and inspect its state before choosing recovery
or continuation. Verify terminal history, an eligible model boundary, and an
unknown receipt after reopening the log. The inspection path must issue zero
model and tool calls and append zero journal events. Keep explicit recovery and
continuation in the app server until the TUI has a concrete interaction for each.

### Measure journal growth before adding an index

Reproduce the [prior journal probe](https://github.com/Ceskoslov/Nausicaa/blob/ba6ead800f709514f09ee7bee9701e42fe0d097a/ROADMAP.md#d-surface-durable-local-status-and-explicit-continuation)
on a recorded machine with synthetic journals. Include restart time, status
latency, cursor reads, peak memory, and journal size. Use the same event mixes
for baseline and candidate. Add an index or retention feature only after a
host workload identifies a limit. Include legacy replay and interrupted-write
tests if the storage format changes.

## Work with a host or evaluator

| Trigger | Owner and acceptance |
| --- | --- |
| A host names an operation that survives its worker | The execution backend owns the durable operation ID and reconciliation. Kill the worker after execution-start and after the effect, reopen the journal, and show that recovery resolves an authoritative result or leaves it unknown without another execution. Ohmu publication is an existing reference. |
| A host needs budgeted continuation across restart | The host supplies durable budget state. Verify restored accounting with fault injection before expanding v1 continuation. Keep old logs readable and document reader upgrade order before emitting new event types. |
| A release decision needs evidence from a live model | Nausicaa owns runtime evidence. Pin the deployment, token counter, fixture, and environment. Record coverage, false completion, usage, cost, and latency on held-out cases. Teto owns scoring and calibrated thresholds when saved evidence is sufficient. |
| An Ohmu release requires a runtime change | Ohmu owns its Git pin. Verify a single source per runtime crate, the candidate workflow, and replay of the previous supported journals before updating the pin. |

Use saved artifacts and revision digests for evaluator integration. Introduce a
transport only when a named consumer needs asynchronous delivery and can verify
idempotency and artifact access. Evaluation verdicts carry no tool or publication
authority. Keep core, JSONL, and minimum-toolchain checks independent of those
integrations.
