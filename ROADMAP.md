# Nausicaa roadmap

Nausicaa is an embeddable runtime for hosts that need tool authority, durable
execution receipts, and explicit recovery. The core and the default facade
remain usable without a provider, an app server, or an evaluator.

## Verified baseline

- The core projects tools through policy, binds approval to the prepared
  action, and persists execution-start and receipts. Journal replay preserves
  unknown outcomes. The app server exposes read-only turn status and explicit
  model-boundary continuation.
- The TUI exposes saved thread and turn status without starting a session.
  The restart test reopens terminal history, an eligible model boundary, and
  executions with missing or unknown receipts. Inspection starts no model or
  tools and leaves the JSONL bytes intact, including an incomplete final record.
- The release-build journal growth probe compares baseline and candidate with
  identical 50,005- and 250,005-event fixtures. It records restart, status,
  cursor and full-read latency, peak memory, and journal size.
  See the [measurements and reproduction steps](crates/app-server/JOURNAL_PROBE.md).
- Incremental app-server event reads select the requested suffix in the
  built-in stores before cloning events. The
  [cursor follow-up](crates/app-server/JOURNAL_PROBE.md#cursor-read-follow-up)
  repeats the release probe with the same journals and verifies the RPC
  results. Tests cover multi-thread filtering, cursor bounds, and replay
  after torn-tail repair.
- Journal-backed status reads clone only the target turn in the built-in
  stores, and line-oriented event responses serialize directly to the writer.
  The [status and full-response follow-up](crates/app-server/JOURNAL_PROBE.md#turn-status-and-full-response-follow-up)
  verifies the same RPC results and journal digests. At 250,005 events, median
  status fell from 83.29 ms to 2.94 ms, median full read from 985.89 ms to
  128.37 ms, and peak RSS from 1,081.5 MiB to 273.5 MiB on the fixture.
- The fixed exact-content and Rust behavior suites run offline. The Teto
  compatibility workflow checks paired release and hold for exact-content
  evidence. It also checks Rust behavior case verdicts and byte-identical scores
  from saved artifacts. Rust behavior scores are diagnostic.
- Ohmu has a separate candidate compatibility job and owns publication
  reconciliation. The evidence workflow scores a pinned Ohmu producer against
  versioned annotations. It also reads the pinned producer's journals with the
  candidate's TUI status command and verifies their bytes and completed turn
  results. These checks exercise the integration without adding dependencies
  to the runtime.
- The [Ohmu publication restart check](ARCHITECTURE.md#ohmu-publication-restart-check)
  kills a worker after durable execution-start, before the publish effect and
  again after a committed publication. The restarted runtime preserves unknown
  receipts, and Ohmu resolves the committed operation by ID. Recovery runs no
  model or tools.

See [architecture](ARCHITECTURE.md), the [evaluation guide](crates/eval/README.md),
and the [compatibility workflow](.github/workflows/teto.yml). The prior roadmap
with its acceptance history is available with `git show ba6ead8:ROADMAP.md`.

## Work with a host or evaluator

| Trigger | Owner and acceptance |
| --- | --- |
| A host workload identifies a journal size or latency limit | Reproduce the workload with the same inputs on baseline and candidate before choosing an index or retention feature. Include legacy replay and interrupted-write tests if the storage format changes. |
| Another host names an operation that survives its worker | The execution backend owns the durable operation ID and reconciliation. Apply the Ohmu restart check's two interruption points and require an authoritative result or a visible unknown outcome without another execution. |
| A host needs budgeted continuation across restart | The host supplies durable budget state. Verify restored accounting with fault injection before expanding v1 continuation. Keep old logs readable and document reader upgrade order before emitting new event types. |
| A release decision needs evidence from a live model | Nausicaa owns runtime evidence. Pin the deployment, token counter, fixture, and environment. Record coverage, false completion, usage, cost, and latency on held-out cases. Teto owns scoring and calibrated thresholds when saved evidence is sufficient. |
| An Ohmu release requires a runtime change | Ohmu owns its Git pin. Verify a single source per runtime crate, the candidate workflow, and replay of the previous supported journals before updating the pin. |

Use saved artifacts and revision digests for evaluator integration. Introduce a
transport only when a named consumer needs asynchronous delivery and can verify
idempotency and artifact access. Evaluation verdicts carry no tool or publication
authority. Keep core, JSONL, and minimum-toolchain checks independent of those
integrations.
