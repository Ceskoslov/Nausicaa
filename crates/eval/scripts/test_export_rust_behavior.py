import json
import tempfile
import unittest
from pathlib import Path

from export_rust_behavior import FIXTURES, MODES, SUITE, export, read, write


def verification(exit_code, *, compile_exit=0, timeout=False, stderr=""):
    def result(code, timed_out, diagnostics):
        return {"exit_code": code, "timed_out": timed_out, "stderr": diagnostics,
                "stderr_truncated": False}

    return {
        "version": 1,
        "compile": {"command": "rustc --edition=2024 checks.rs -o checks", "timeout_ms": 10_000,
                    "result": result(compile_exit, False, "")},
        "test": {"command": "./checks", "timeout_ms": 2_000,
                 "result": result(exit_code, timeout, stderr) if compile_exit == 0 else None},
        "passed": compile_exit == 0 and exit_code == 0 and not timeout,
    }


class BehaviorExportTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        runs = []
        for fixture_path in sorted(FIXTURES.glob("*.json")):
            fixture = json.loads(fixture_path.read_bytes())
            for mode, suffix in MODES.items():
                run = self.root / f"{fixture['id']}-{suffix}" / "behavior-1"
                run.mkdir(parents=True)
                (run / "checks.rs").write_text("fn main() {}")
                (run / "lib.rs").write_text(fixture["proposals"][0])
                write(run / "verification.json", verification(0))
                runs.append({
                    "fixture": fixture, "mode": mode, "model": "scripted-v1",
                    "attempts": 1, "turn_errors": [], "unknown_receipts": 0,
                    "live_model": False, "reported_success": True, "verified_success": True,
                })
        self.summary = {"schema_version": 1, "fixture_suite": SUITE, "runs": runs}
        self.verification = self.root / "clamp-repair-core/behavior-1/verification.json"

    def export(self, destination):
        write(self.root / "summary.json", self.summary)
        output = self.root / destination
        export(self.root, output, "test-revision")
        return output

    def reject(self, destination, detail):
        with self.assertRaisesRegex(ValueError, "see verification-report.json"):
            self.export(destination)
        output = self.root / destination
        report = read(output / "verification-report.json")
        self.assertIn(detail, report["cases"][0]["errors"][0])
        for mode in MODES:
            self.assertFalse((output / f"{mode}.json").exists())

    def test_host_assertion_is_a_failed_behavior_case(self):
        write(self.verification, verification(
            101, stderr="\nthread 'main' panicked at checks.rs:4:1:\nassertion failed\n"
        ))
        core = next(run for run in self.summary["runs"]
                    if run["fixture"]["id"] == "clamp-repair" and run["mode"] == "core_only")
        core["verified_success"] = False
        output = self.export("assertion")
        report = read(output / "verification-report.json")
        self.assertEqual(report["cases"][0]["attempts"][0]["outcome"], "assertion_failed")
        core = read(output / "core_only.json")
        task = read(output / "task.json")
        self.assertFalse(core["cases"][0]["verified_success"])
        self.assertEqual(core["cases"][0]["fixture_sha256"], task["cases"][0]["fixture_sha256"])

    def test_infrastructure_failures_and_missing_evidence_stop_export(self):
        write(self.verification, verification(None, compile_exit=1))
        self.reject("compile", "compile_error")
        write(self.verification, verification(None, timeout=True))
        self.reject("timeout", "run_error")
        write(self.verification, verification(101, stderr="panicked elsewhere"))
        self.reject("unexpected-exit", "run_error")
        self.verification.unlink()
        self.reject("missing", "verification.json")

    def test_verifier_change_between_modes_stops_export(self):
        (self.verification.parent / "checks.rs").write_text("fn main() { assert!(true); }")
        with self.assertRaisesRegex(ValueError, "see verification-report.json"):
            self.export("changed")
        report = read(self.root / "changed/verification-report.json")
        self.assertEqual(report["cases"][1]["errors"], ["fixed verifier differs between runs or attempts"])


if __name__ == "__main__":
    unittest.main()
