# Journal growth probe

Measured on 2026-12-03 in WSL2 (Linux 6.6.87.2, x86_64), with an AMD Ryzen 5
7500F, 12 logical CPUs, 15 GiB of guest RAM, and ext4 storage. Both binaries used
the Cargo release profile and rustc 1.98.0 (`88d9e12ae`). The baseline runtime is
`dd259c8`; the candidate is `7e5f186`, which adds offline TUI inspection and
shares the JSONL parser with the normal writer.

The probe repeats the earlier roadmap's release-build reopen and line-oriented
app-server measurements. Its deterministic fixture puts all events on one
thread. Each historical turn contains turn start, user input, model request,
assistant response, and completion. Four final events leave the latest turn at
a resumable model boundary. Both revisions read the same files at each size.

| Events | Bytes | SHA-256 |
| ---: | ---: | --- |
| 50,005 | 11,939,887 | `069286be0d839ad046b0530641db96d3b0565f8fbe693ffbfc3eda3780fc065b` |
| 250,005 | 59,889,892 | `d11c4c7eacf3672fd2ff3f8410ecf1940a702e5c20cfc5e6aec9ce4f7a7cede6` |

## Measurements

Each process opens the existing file once. Restart timing covers the JSONL
open and replay, with the file warmed in the OS cache. For each RPC, the driver
runs one warmup and then takes the median of 20 requests. Latency includes
line-protocol request parsing and response serialization into a reusable
buffer. The cursor returns the last 20 events. The full read returns the
entire thread. GNU Time reports peak RSS for the whole driver process,
including replay, RPC response objects, and the output buffer.

The table reports the median across three processes per revision and fixture.
The second round reverses the baseline and candidate run order.

| Events | Runtime | Restart (ms) | Status (ms) | Cursor (ms) | Full read (ms) | Peak RSS (MiB) |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 50,005 | baseline | 43.50 | 5.09 | 5.79 | 236.83 | 221.5 |
| 50,005 | candidate | 41.24 | 5.14 | 5.85 | 204.27 | 221.6 |
| 250,005 | baseline | 199.26 | 75.15 | 74.78 | 935.43 | 1,081.4 |
| 250,005 | candidate | 201.73 | 75.39 | 75.45 | 949.63 | 1,081.3 |

At 250,005 events, the candidate's 20-event cursor read took about as long as
turn status. Both paths load the full thread before selecting the requested
turn or cursor range. The full read reached 949.63 ms, and peak RSS during
the probe was about 1.06 GiB. The single-thread, warm-cache fixture quantifies
growth for this event mix. A host workload and its latency or memory limit
will determine whether indexing or retention is warranted.

## Cursor read follow-up

The 2026-12-09 rerun compares `5ede48f` with `f2ddb57` on the same WSL2
environment and toolchain described above. It uses the same driver, two fixture
digests, and sampling procedure. The candidate takes the sequence suffix under
the store lock and clones only the matching thread events in that suffix.

| Events | Runtime | Restart (ms) | Status (ms) | Cursor (ms) | Full read (ms) | Peak RSS (MiB) |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 50,005 | baseline | 41.28 | 5.38 | 6.21 | 224.49 | 221.6 |
| 50,005 | candidate | 40.89 | 5.31 | 0.04 | 235.00 | 221.5 |
| 250,005 | baseline | 202.13 | 78.83 | 78.30 | 1,001.80 | 1,081.3 |
| 250,005 | candidate | 207.47 | 82.08 | 0.04 | 946.21 | 1,081.4 |

The driver verifies the result of the 20-event cursor read, the resumable turn
status, and the full read count in each process. The fixture digests were
identical before and after the runs. Peak RSS includes the full read and its
response buffer. The probe measures recent-cursor polling on one thread.
Thread existence can still require scanning the in-memory journal. Status and
full reads still load the thread's history.

## Turn status and full-response follow-up

On 2026-12-11, the same driver and fixture digests were used to compare
`3013b0e` with `5959204` on WSL2 with rustc 1.98.0. The candidate combines
target-turn projection in the built-in stores with direct serialization of
`thread/events` into the buffered line response. The table reports medians
from three processes per revision and fixture. The final candidate was run
after the baseline and the status-only candidate rather than interleaved with
them.

| Events | Runtime | Restart (ms) | Status (ms) | Cursor (ms) | Full read (ms) | Peak RSS (MiB) |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 50,005 | baseline | 43.51 | 5.51 | 0.05 | 244.96 | 221.7 |
| 50,005 | candidate | 41.92 | 0.20 | 0.01 | 14.21 | 61.6 |
| 250,005 | baseline | 209.65 | 83.29 | 0.04 | 985.89 | 1,081.5 |
| 250,005 | candidate | 212.31 | 2.94 | 0.01 | 128.37 | 273.5 |

The intermediate status-only revision, `5388ccc`, reported 0.23 ms and
3.26 ms for the respective status calls. Each run verified the same cursor
and full-read counts and the same resumable status. Both journal digests were
unchanged. Status still scans in-memory events, JSONL replay still retains
history, and a full read still clones the thread and includes the caller's
response buffer in the probe's peak RSS.

## Read-only TUI inspection follow-up

On 2026-12-21, release TUI binaries from `69fcaad` and `cc0dd5e` inspected
the same latest resumable turn on both synthetic journals. The run used WSL2
and rustc 1.98.0. Each result is the median of five fresh processes, with
alternating revision order and the input warmed before each process. GNU Time
reports wall time at 10 ms resolution and whole-process peak RSS.

| Events | Runtime | Wall time (ms) | Peak RSS (MiB) |
| ---: | --- | ---: | ---: |
| 50,005 | baseline | 50 | 24.0 |
| 50,005 | candidate | 30 | 3.0 |
| 250,005 | baseline | 260 | 109.4 |
| 250,005 | candidate | 150 | 2.9 |

The status JSON matched byte for byte, and journal digests matched before and
after inspection. The candidate still parses every record for validation.
This measurement covers offline inspection of a small target turn. Writer
replay and RPC timings are measured separately above.

To repeat, build `cargo build --release --offline -p agent-harness-tui` in an
isolated worktree for each revision. Generate the fixtures as shown below and
place each one at `.agent-harness/events.jsonl` inside a separate temporary
workspace. Warm the file before each run and pass that workspace to both
binaries.

```bash
/usr/bin/time -f 'wall %e s, peak RSS %M KiB' \
  "$tui" status thread_synthetic_history turn_paused_at_model_boundary \
  --workspace "$workspace"
```

## Reproduce the app-server measurements

From the repository root, use the same driver source for both revisions.
The benchmark writes only synthetic data in a temporary directory. Set the
revision pair below to `dd259c8` and `7e5f186` to repeat the original comparison.
Use `3013b0e` and `5959204` to compare the status and full-response changes.

```bash
set -euo pipefail
baseline=5ede48f
candidate=f2ddb57
probe_dir=$(mktemp -d)
probe_source=$PWD/crates/app-server/examples/journal_probe.rs
probe_example=crates/app-server/examples/journal_probe.rs

for revision in "$baseline" "$candidate"; do
  worktree="$probe_dir/$revision"
  git worktree add --detach "$worktree" "$revision"
  mkdir -p "$worktree/crates/app-server/examples"
  cp "$probe_source" "$worktree/$probe_example"
  cargo build --release --offline -p agent-harness-app-server --example journal_probe \
    --manifest-path "$worktree/Cargo.toml" \
    --target-dir "$worktree/target"
  if git -C "$worktree" ls-files --error-unmatch "$probe_example" >/dev/null 2>&1; then
    git -C "$worktree" restore -- "$probe_example"
  else
    rm "$worktree/$probe_example"
  fi
done

for turns in 10000 50000; do
  journal="$probe_dir/$turns.jsonl"
  "$probe_dir/$candidate/target/release/examples/journal_probe" generate "$journal" "$turns"
  sha256sum "$journal"
done

for run in 1 2 3; do
  revisions=("$baseline" "$candidate")
  if [ "$run" -eq 2 ]; then
    revisions=("$candidate" "$baseline")
  fi
  for turns in 10000 50000; do
    journal="$probe_dir/$turns.jsonl"
    cat "$journal" > /dev/null
    for revision in "${revisions[@]}"; do
      printf '%s %s %s\n' "$run" "$revision" "$turns"
      /usr/bin/time -f 'peak RSS %M KiB' \
        "$probe_dir/$revision/target/release/examples/journal_probe" probe "$journal" "$turns"
    done
  done
done
sha256sum "$probe_dir/10000.jsonl" "$probe_dir/50000.jsonl"

for revision in "$baseline" "$candidate"; do
  git worktree remove "$probe_dir/$revision"
done
rm "$probe_dir/10000.jsonl" "$probe_dir/50000.jsonl"
rmdir "$probe_dir"
```
