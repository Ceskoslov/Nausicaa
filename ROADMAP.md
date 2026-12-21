# Nausicaa roadmap

Nausicaa is an embeddable runtime for hosts that need tool authority, durable
receipts, and explicit recovery. The default facade has no optional features.

## Baseline as of 2026-12-21

- Policy projection, exact-action approval, and durable execution receipts
  govern tool calls. Explicit recovery preserves unknown outcomes and model
  continuation checks a recorded boundary. Ohmu reconciles publication by its
  own operation ID. [Architecture](ARCHITECTURE.md#durable-state-and-recovery)
- Offline TUI inspection validates the journal while retaining the requested
  turn. On the 250,005-event fixture, median peak RSS went from 109.4 MiB to
  2.9 MiB, with identical status JSON and unchanged journal bytes.
  App-server cursor, status, and full-read improvements have separate
  measurements. [Journal probe](crates/app-server/JOURNAL_PROBE.md)
- Offline compatibility CI checks paired release and hold with Teto, scores
  Rust behavior as diagnostic evidence, and replays the pinned Ohmu producer's
  journals. [Evaluation guide](crates/eval/README.md) ·
  [Compatibility workflow](.github/workflows/teto.yml)

## Next · Measure the limits of journal reads

Extend the offline probe with a deterministic mixed-thread fixture containing
both short and long turns. Measure writer reopen, offline inspection of an
old and a latest turn, and app-server status, cursor, and full reads. Report
time and peak RSS per operation and show how results change with target-turn
size. Retain fixture parameters and digests and compare outputs and journal
bytes across revisions. Keep the single-thread fixture as a reference. Use the
results and a named host's latency or memory limit to select any storage change.

## Work that needs a host or evaluator

| Trigger | Acceptance |
| --- | --- |
| A host reports a journal size, memory, or latency limit | Reproduce the workload across baseline and candidate and measure against the host's limit. A storage format change must preserve legacy replay and survive interrupted writes. |
| A host needs budgeted continuation after restart | The host provides durable accounting. Inject interruption at reservation and settlement boundaries and verify the restored budget before extending continuation. Document reader upgrade order for new events. |
| A backend has an operation that survives its worker | The backend owns durable operation identity and reconciliation. Interrupt before and after the effect and require an authoritative result or a visible unknown outcome, with no second execution. |
| A release needs live-model evidence | Pin deployment, token counter, fixture, and environment. Nausicaa records runtime evidence for coverage, false completion, usage, cost, and latency. Teto owns scoring and threshold calibration. |
| Ohmu needs a runtime update | Ohmu owns the dependency pin. Check single-source dependencies, run its candidate workflow, and replay journals from the previous supported producer before updating. |

Use saved artifacts and revision digests at evaluation boundaries. A named
consumer and demonstrated idempotency and authorized artifact access are
prerequisites for adding a transport. Evaluation verdicts carry no tool or
publication authority. Keep the core, JSONL, and minimum-toolchain checks
independent of integrations.

[Ohmu plan](https://github.com/Ceskoslov/Ohmu/blob/main/docs/PLAN.md) ·
[Teto roadmap](https://github.com/Ceskoslov/Teto/blob/master/ROADMAP.md).
