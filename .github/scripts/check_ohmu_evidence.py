#!/usr/bin/env python3
"""Exercise pinned Ohmu and Teto binaries against a synthetic loopback fixture."""

import argparse
import json
import os
import subprocess
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Thread


def write_json(path, data):
    path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")


def read_json(path):
    return json.loads(path.read_bytes())


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def script_model(messages, source):
    question = next(message["content"] for message in messages if message["role"] == "user")
    answer = {"facts": [], "synthesis": [], "contradictions": [], "evidence_gaps": []}
    receipts = [message for message in messages if message["role"] == "tool"]
    if question == "What is the surface temperature of this fixture?":
        require(not receipts, "abstention should use no tools")
        answer["evidence_gaps"].append("The source gives no temperature.")
    else:
        require(question in ("What did the gauge record?", "Verify the alternate gauge locator."), question)
        if not receipts:
            call = {
                "id": "read-gauge",
                "type": "function",
                "function": {"name": "ohmu_read_source", "arguments": json.dumps(source)},
            }
            return {"content": None, "tool_calls": [call]}, "tool_calls"
        require(len(receipts) == 1, "expected one durable tool receipt")
        receipt = json.loads(receipts[0]["content"])
        require(receipt["status"] == "succeeded", receipt)
        passage = receipt["output"]
        locator = passage["locator"]
        if question == "Verify the alternate gauge locator.":
            locator["end"] -= 1
        answer["facts"].append({
            "text": "The gauge recorded 17 units.",
            "citations": [{"locator": locator, "quote": passage["content"]}],
        })
    return {"content": json.dumps(answer)}, "stop"


def produce(args, wiki, source, cases, annotations):
    errors = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            self.connection.settimeout(10)
            try:
                require(self.path == "/v1/chat/completions", self.path)
                require(self.headers.get("Authorization") is None, "unexpected credentials")
                size = int(self.headers["Content-Length"])
                require(0 < size <= 1024 * 1024, "unexpected request size")
                request = json.loads(self.rfile.read(size))
                message, reason = script_model(request["messages"], source)
                payload = {
                    "choices": [{"message": {"role": "assistant", **message}, "finish_reason": reason}],
                    "usage": {"prompt_tokens": 100, "completion_tokens": 30},
                }
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                body = json.dumps(payload).encode()
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            except (KeyError, ValueError, RuntimeError, OSError, StopIteration) as error:
                errors.append(str(error))
                self.send_error(400, "scripted fixture request failed")

        def log_message(self, *_):
            pass

    counter = args.output / "fixture-counter"
    counter.write_text("#!/bin/sh\ncat >/dev/null\nprintf '%s' '{\"input_tokens\":100}'\n")
    counter.chmod(0o700)
    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        config = args.output / "config.json"
        write_json(config, {
            "endpoint": f"http://127.0.0.1:{server.server_port}/v1/chat/completions",
            "model": "scripted-ohmu-v1", "token_counter": str(counter),
            "context_window": 4096, "output_tokens": 1000, "no_api_key": True,
        })
        worker = Thread(target=server.serve_forever)
        worker.start()
        try:
            def evaluate(cases_path, destination):
                return subprocess.run([
                    "python3", args.ohmu / "scripts/evaluate.py",
                    "--binary", args.binary, "--wiki", wiki, "--config", config,
                    "--cases", cases_path, "--output", destination, "--run-live",
                ], env={**os.environ, "NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1"},
                    timeout=180, capture_output=True, text=True)

            result = evaluate(annotations, args.output / "producer")
            (args.output / "producer.log").write_text(result.stdout + result.stderr)
            result.check_returncode()
            abort_cases = args.output / "abort-cases.json"
            write_json(abort_cases, [cases[0], {"id": "abort", "question": ""}])
            aborted = evaluate(abort_cases, args.output / "aborted")
            (args.output / "aborted.log").write_text(aborted.stdout + aborted.stderr)
            require(aborted.returncode != 0 and "Case abort failed" in aborted.stderr, aborted.stderr)
        finally:
            server.shutdown()
            worker.join()
    require(not errors, errors)


def check_scores(args, annotations):
    artifact = args.output / "producer/evaluation.json"

    def score(name, summary, cases, error_code=None):
        report = args.output / f"{name}.json"
        result = subprocess.run([
            args.teto, "score", "ohmu", "--input", summary, "--cases", cases,
            "--artifact-id", "ohmu-loopback-v1", "--output", report,
        ], timeout=20, capture_output=True, text=True)
        (args.output / f"{name}.log").write_text(result.stdout + result.stderr)
        if error_code is None:
            result.check_returncode()
            return read_json(report)
        require(result.returncode != 0 and not report.exists(), f"{name} produced a score")
        require(error_code in result.stderr, result.stderr)
        return None

    report = score("score", artifact, annotations)
    expected = {
        "exact": ("pass", "pass", "pass", "pass"),
        "forged": ("fail", "unscored", "unscored", "unscored"),
        "abstain": ("pass", "unscored", "unscored", "pass"),
    }
    metrics = ("host_acceptance", "quote_verification", "expected_source_recall", "abstention")
    require(set(report["scorers"]) == set(metrics), report["scorers"])
    actual = {case["id"]: tuple(case["scores"][metric]["status"] for metric in metrics)
              for case in report["cases"]}
    require(actual == expected and report["case_count"] == len(expected), actual)

    changed = args.output / "changed-annotations.json"
    changed.write_bytes(annotations.read_bytes() + b"\n")
    score("changed-annotations-score", artifact, changed, "OHMU_ANNOTATIONS_DIGEST_MISMATCH")
    incomplete = args.output / "incomplete-evaluation.json"
    summary = read_json(artifact)
    summary["results"].pop()
    write_json(incomplete, summary)
    score("incomplete-score", incomplete, annotations, "CASE_SETS_MUST_MATCH")
    aborted = args.output / "aborted/evaluation.json"
    require(not aborted.exists(), "aborted producer published a summary")
    require(aborted.with_name("query-0000.jsonl").is_file(), "abort lost the previous journal")
    score("missing-score", aborted, annotations, "INPUT_READ_FAILED")
    unreadable = args.output / "unreadable-evaluation.json"
    unreadable.write_bytes(b"\xff")
    score("unreadable-score", unreadable, annotations, "UTF8_REQUIRED")


def check_journal_replay(inspector, journal):
    original = journal.read_bytes()
    events = [json.loads(line) for line in original.splitlines()]
    turn, = [event for event in events if event["event"]["type"] == "turn_started"]
    terminal = events[-1]
    require(terminal["event"]["type"] == "turn_completed", terminal)
    require(terminal["turn_id"] == turn["turn_id"], terminal)

    with TemporaryDirectory(prefix="ohmu-journal-replay-") as workspace:
        directory = Path(workspace) / ".agent-harness"
        directory.mkdir()
        (directory / "events.jsonl").symlink_to(journal)
        output = subprocess.check_output([
            inspector, "status", turn["thread_id"], turn["turn_id"], "--workspace", workspace,
        ], timeout=20)
    require(json.loads(output) == {
        "thread_id": turn["thread_id"],
        "turn_id": turn["turn_id"],
        "state": {"status": "completed", "content": terminal["event"]["content"]},
        "unknown_call_ids": [],
    }, f"unexpected journal status for {journal}: {output!r}")
    require(journal.read_bytes() == original, f"journal changed during replay: {journal}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("ohmu", "binary", "teto", "journal-inspector", "output"):
        parser.add_argument("--" + name, type=lambda value: Path(value).resolve(), required=True)
    args = parser.parse_args()
    args.output.mkdir()
    wiki = args.output / "wiki"
    source_path = args.output / "gauge.md"
    source_path.write_text("# Gauge\n\nThe gauge recorded 17 units.\n", encoding="utf-8")

    def ohmu(*command):
        output = subprocess.check_output([args.binary, "--json", *command], timeout=60)
        return json.loads(output)["result"]

    ohmu("init", wiki, "--name", "Offline evidence fixture")
    record = ohmu("ingest", source_path, "--wiki", wiki)["record"]
    source = {key: record[key] for key in ("source_id", "revision", "artifact")}
    snapshot = ohmu("snapshot", "--wiki", wiki)
    write_json(args.output / "snapshot.json", snapshot)
    cases = [
        {"id": "exact", "question": "What did the gauge record?",
         "expected_sources": [source["source_id"]], "expected_abstain": False},
        {"id": "forged", "question": "Verify the alternate gauge locator.",
         "expected_sources": [source["source_id"]], "expected_abstain": False},
        {"id": "abstain", "question": "What is the surface temperature of this fixture?",
         "expected_sources": [], "expected_abstain": True},
    ]
    annotations = args.output / "cases.json"
    write_json(annotations, cases)
    produce(args, wiki, source, cases, annotations)
    for index, accepted in enumerate((True, False, True)):
        journal = args.output / "producer" / f"query-{index:04}.jsonl"
        require(journal.stat().st_size > 0, f"empty journal: {journal}")
        report = read_json(journal.with_suffix(".acceptance.json"))
        require(report["snapshot"] == snapshot["id"], "acceptance used a different snapshot")
        require(report["accepted"] is accepted, report)
        if not accepted:
            require("quote does not match" in report["reason"], report)
        check_journal_replay(args.journal_inspector, journal)
    check_journal_replay(args.journal_inspector, args.output / "aborted/query-0000.jsonl")
    print("Replayed four pinned-Ohmu journals without modifying their bytes.", flush=True)
    check_scores(args, annotations)


if __name__ == "__main__":
    main()
