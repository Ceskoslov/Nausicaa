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

## Reproduce

From the repository root, use the same driver source for both revisions.
The benchmark writes only synthetic data in a temporary directory.

```bash
set -euo pipefail
probe_dir=$(mktemp -d)
probe_source=$PWD/crates/app-server/examples/journal_probe.rs
probe_example=crates/app-server/examples/journal_probe.rs

for revision in dd259c8 7e5f186; do
  git worktree add --detach "$probe_dir/$revision" "$revision"
  mkdir -p "$probe_dir/$revision/crates/app-server/examples"
  cp "$probe_source" "$probe_dir/$revision/$probe_example"
  cargo build --release --offline -p agent-harness-app-server --example journal_probe \
    --manifest-path "$probe_dir/$revision/Cargo.toml" \
    --target-dir "$probe_dir/$revision/target"
done

for turns in 10000 50000; do
  journal="$probe_dir/$turns.jsonl"
  "$probe_dir/7e5f186/target/release/examples/journal_probe" generate "$journal" "$turns"
  sha256sum "$journal"
done

for run in 1 2 3; do
  revisions=(dd259c8 7e5f186)
  if [ "$run" -eq 2 ]; then
    revisions=(7e5f186 dd259c8)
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

for revision in dd259c8 7e5f186; do
  rm "$probe_dir/$revision/$probe_example"
  git worktree remove "$probe_dir/$revision"
done
rm "$probe_dir/10000.jsonl" "$probe_dir/50000.jsonl"
rmdir "$probe_dir"
```
