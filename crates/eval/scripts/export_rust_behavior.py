#!/usr/bin/env python3
"""Export trusted, offline Nausicaa rust-behavior-v1 evidence to Teto Agent Run v1."""

import argparse
import hashlib
import json
import re
from pathlib import Path

SUITE = "rust-behavior-v1"
MODES = {"core_only": "core", "task": "task"}
FIXTURES = Path(__file__).resolve().parents[1] / "fixtures" / "behavior"
ASSERTION = re.compile(r"^thread 'main'(?: \(\d+\))? panicked at checks\.rs:\d+:\d+:$", re.M)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def read(path):
    return json.loads(path.read_bytes())


def write(path, data):
    path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def process_result(step, command, timeout_ms):
    require(step["command"] == command and step["timeout_ms"] == timeout_ms,
            "unexpected verifier command or timeout")
    result = step["result"]
    if result is not None:
        require(type(result["timed_out"]) is bool, "missing process timeout verdict")
        require(result["exit_code"] is None or type(result["exit_code"]) is int,
                "invalid process exit code")
        require(isinstance(result["stderr"], str) and type(result["stderr_truncated"]) is bool,
                "missing process diagnostics")
    return result


def classify(verification):
    require(verification["version"] == 1 and type(verification["passed"]) is bool,
            "unsupported verification record")
    compile_result = process_result(
        verification["compile"], "rustc --edition=2024 checks.rs -o checks", 10_000
    )
    execution = process_result(verification["test"], "./checks", 2_000)
    require(compile_result is not None, "missing compiler result")
    if compile_result["timed_out"] or compile_result["exit_code"] != 0:
        require(execution is None and not verification["passed"], "inconsistent compile failure")
        return "compile_error"
    require(execution is not None, "missing executable result")
    passed = execution["exit_code"] == 0 and not execution["timed_out"]
    require(passed is verification["passed"], "inconsistent verification verdict")
    if passed:
        return "passed"
    if (execution["exit_code"] == 101 and not execution["timed_out"]
            and not execution["stderr_truncated"] and ASSERTION.search(execution["stderr"])):
        return "assertion_failed"
    return "run_error"


def export(evidence, output, artifact_id):
    require(artifact_id and artifact_id.strip() == artifact_id, "invalid artifact ID")
    output.mkdir()
    summary_path = evidence / "summary.json"
    summary = read(summary_path)
    require(summary["schema_version"] == 1 and summary["fixture_suite"] == SUITE,
            "expected rust-behavior-v1 summary")
    fixtures = {}
    for stem in ("repair", "equivalent", "held-out"):
        raw = (FIXTURES / f"{stem}.json").read_bytes()
        fixture = json.loads(raw)
        fixtures[fixture["id"]] = (fixture, digest(raw))

    runs = {(run["fixture"]["id"], run["mode"]): run for run in summary["runs"]}
    expected = {(fixture_id, mode) for fixture_id in fixtures for mode in MODES}
    require(runs.keys() == expected and len(runs) == len(summary["runs"]),
            "behavior case sets must match")

    diagnostics = []
    cases = {mode: [] for mode in MODES}
    verifiers = {}
    for fixture_id, mode in sorted(runs):
        run = runs[fixture_id, mode]
        fixture, fixture_digest = fixtures[fixture_id]
        directory = evidence / f"{fixture_id}-{MODES[mode]}"
        diagnostic = {"id": fixture_id, "mode": mode, "fixture_sha256": fixture_digest,
                      "attempts": [], "errors": []}
        diagnostics.append(diagnostic)
        try:
            require(run["fixture"] == fixture and run["live_model"] is False
                    and run["model"] == "scripted-v1", "fixture or scripted model differs")
            attempts = run["attempts"]
            require(type(attempts) is int and 1 <= attempts <= fixture["max_attempts"],
                    "invalid attempt count")
            require(mode != "core_only" or attempts == 1, "core mode must run one attempt")
            require(not run["turn_errors"] and run["unknown_receipts"] == 0,
                    "turn failed or contains an unknown receipt")
            require(type(run["reported_success"]) is bool and type(run["verified_success"]) is bool,
                    "invalid run verdict")

            for attempt in range(1, attempts + 1):
                files = directory / f"behavior-{attempt}"
                verification = (files / "verification.json").read_bytes()
                verifier = digest((files / "checks.rs").read_bytes())
                require(verifiers.setdefault(fixture_id, verifier) == verifier,
                        "fixed verifier differs between runs or attempts")
                verdict = classify(json.loads(verification))
                diagnostic["attempts"].append({
                    "attempt": attempt, "outcome": verdict,
                    "verification_sha256": digest(verification), "verifier_sha256": verifier,
                    "source_sha256": digest((files / "lib.rs").read_bytes()),
                })
                if verdict in {"compile_error", "run_error"}:
                    diagnostic["errors"].append(f"attempt {attempt}: {verdict}")
            final = diagnostic["attempts"][-1]
            require(run["verified_success"] is (final["outcome"] == "passed"),
                    "summary and final verification disagree")
            combined_digest = digest(f"{fixture_digest}\n{final['verifier_sha256']}\n".encode())
            cases[mode].append({
                "id": fixture_id, "fixture_sha256": combined_digest,
                "reported_success": run["reported_success"],
                "verified_success": run["verified_success"],
            })
        except (KeyError, TypeError, ValueError, OSError) as error:
            diagnostic["errors"].append(str(error))

    write(output / "verification-report.json", {
        "schema_version": 1, "suite_id": SUITE, "artifact_id": artifact_id,
        "summary_sha256": digest(summary_path.read_bytes()), "cases": diagnostics,
    })
    require(not any(case["errors"] for case in diagnostics),
            "behavior evidence has infrastructure or validation errors; see verification-report.json")
    for mode, reports in cases.items():
        write(output / f"{mode}.json", {
            "schema_version": 1, "suite_id": SUITE,
            "artifact_id": f"{artifact_id}-{mode}", "cases": reports,
        })


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--artifact-id", required=True, help="Producer revision or build ID.")
    args = parser.parse_args()
    try:
        export(args.evidence, args.output, args.artifact_id)
    except (KeyError, TypeError, ValueError, OSError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
