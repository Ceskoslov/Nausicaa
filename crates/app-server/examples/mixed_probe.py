"""Compare two release directories. See ../JOURNAL_PROBE.md."""
import hashlib
import json
from pathlib import Path
from statistics import median
import subprocess
import sys
import tempfile
import time

THREAD = "thread_synthetic_history"
TURNS = 10000
LATEST = TURNS - 4


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def mixed(seed, journal, long_target):
    with seed.open() as source, journal.open("x") as out:
        def emit(record, sequence, lane):
            record.update(id=f"event_{sequence:08}", sequence=sequence,
                          at_unix_ms=1800000000000 + sequence,
                          thread_id=THREAD if not lane else f"thread_background_{lane}")
            print(json.dumps(record, separators=(",", ":")), file=out)

        start = json.loads(next(source))
        for lane in range(4):
            emit(start, lane, lane)
        for index in range(TURNS):
            for offset in range(5):
                record = json.loads(next(source))
                if offset == 1 and index in (0, 1, LATEST, LATEST + 1):
                    if (index % 4 == 0) == long_target:
                        record["event"]["content"] = "x" * (4 << 20)
                emit(record, 4 + index * 5 + offset, index % 4)


def sample(build, workspace, journal, op, target, output):
    binary = build / "examples/journal_probe"
    if op == "offline":
        cmd = [build / "agent-harness-tui", "status", THREAD, target,
               "--workspace", workspace]
    else:
        cmd = [binary, "sample", journal, op, target]
    rss = workspace / "rss"
    with output.open("wb") as dest:
        start = time.perf_counter_ns()
        run = subprocess.run(["/usr/bin/time", "-o", rss, "-f", "%M", *cmd],
                             stdout=dest, stderr=subprocess.PIPE, check=True)
        ns = time.perf_counter_ns() - start if op == "offline" else int(run.stderr)
    return ns / 1e6, int(rss.read_text()) / 1024


def compare(root, builds, name, seed):
    workspace = root / name
    journal = workspace / ".agent-harness/events.jsonl"
    journal.parent.mkdir(parents=True)
    if name == "single":
        journal.hardlink_to(seed)
        latest, count, last = "turn_paused_at_model_boundary", TURNS * 5 + 5, TURNS * 5 + 4
    else:
        mixed(seed, journal, name == "long")
        latest, count, last = f"turn_history_{LATEST:08}", 1 + TURNS // 4 * 5, 4 + LATEST * 5 + 4
    original = digest(journal)
    print(name, journal.stat().st_size, original)
    old = "turn_history_00000000"
    cases = [("reopen", "-"), ("offline", old), ("offline", latest),
             ("status", old), ("status", latest),
             ("cursor", str(last - (20 if name == "single" else 80))), ("full", "-")]
    output = workspace / "response"
    for op, target in cases:
        samples = [[], []]
        expected = None
        for trial in range(3):
            for i in ([1, 0] if trial == 1 else [0, 1]):
                if digest(journal) != original:
                    raise ValueError("journal changed")
                samples[i].append(sample(builds[i], workspace, journal, op, target, output))
                actual = digest(output)
                if expected is None:
                    expected = actual
                    if op != "reopen":
                        data = json.loads(output.read_bytes())
                        result = data if op == "offline" else data["result"]
                        if op in ("cursor", "full"):
                            if len(result) != (20 if op == "cursor" else count) or result[-1]["sequence"] != last:
                                raise ValueError("wrong event range")
                        else:
                            state = "resumable" if target.startswith("turn_paused") else "completed"
                            if result["turn_id"] != target or result["state"]["status"] != state:
                                raise ValueError("wrong status")
                        del result, data
                elif actual != expected:
                    raise ValueError(f"{op} output changed")
        print(op, target, expected, *[f"{median(values):.4f}" for group in samples
                                      for values in zip(*group)], flush=True)
    if digest(journal) != original:
        raise ValueError("journal changed")


if __name__ == "__main__":
    baseline, candidate = map(Path, sys.argv[1:])
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        seed = root / "seed"
        subprocess.run([candidate / "examples/journal_probe", "generate", seed, str(TURNS)],
                       check=True)
        for name in ("single", "short", "long"):
            compare(root, [baseline, candidate], name, seed)
