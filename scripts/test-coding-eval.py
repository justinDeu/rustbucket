#!/usr/bin/env python3
"""Deterministic evaluator tests: no daemon, network or provider credentials."""

import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


MODULE = runpy.run_path(str(Path(__file__).with_name("coding-eval.py")))


class CodingEvalTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="rb-eval-test-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.tasks = MODULE["load_suite"](MODULE["SUITE"])["tasks"]

    def events(self, records):
        path = self.root / "events.jsonl"
        path.write_text("\n".join(json.dumps(r) for r in records))
        return MODULE["parse_events"](path)

    def test_suite_tasks_are_executable_and_initially_fail(self):
        for i, task in enumerate(self.tasks):
            work = self.root / str(i)
            work.mkdir()
            for name, text in task["files"].items():
                path = work / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text)
            check = "import sys; sys.path.insert(0, '.');\n" + task["check"]
            result = subprocess.run([sys.executable, "-I", "-c", check], cwd=work,
                                    capture_output=True, timeout=5)
            self.assertNotEqual(result.returncode, 0, task["id"])

    def test_report_counts_prompts_and_does_not_copy_private_denials(self):
        record = self.events([
            {"type": "approval_requested", "args": "PRIVATE"},
            {"type": "result", "subtype": "error", "failure_kind": "needs_input",
             "permission_denials": [{"args": "PRIVATE"}], "usage": {"input_tokens": 10}},
        ])
        self.assertEqual(record["approval_requests"], 1)
        self.assertEqual(record["permission_denials"], 1)
        self.assertIsNone(record["cost_usd"])
        self.assertNotIn("PRIVATE", json.dumps(record))

    def test_schema_golden_result_is_supported_without_copying_model_text(self):
        golden = (Path(__file__).resolve().parents[1] / "crates" / "rb-ipc"
                  / "tests" / "golden" / "event" / "result.json")
        event = json.loads(golden.read_text())
        record = self.events([event])
        self.assertEqual(record["usage"], event["session_usage"])
        self.assertEqual(record["subtype"], "error")
        self.assertEqual(record["permission_denials"], 1)
        self.assertNotIn(event["result"], json.dumps(record))
        self.assertNotIn("rm -rf", json.dumps(record))

    def test_report_accepts_schema_usage_with_estimated_cache_creation(self):
        usage = {"input_tokens": 100, "output_tokens": 20,
                 "cache_creation_tokens": 80, "cache_creation_estimated": True,
                 "cache_read_tokens": None, "reasoning_tokens": 5}
        record = self.events([{"type": "result", "subtype": "success",
                               "session_usage": usage}])
        self.assertEqual(record["usage"], usage)

    def test_auto_audit_reports_only_reserved_fixed_reasons_and_replays_rewrites(self):
        data = self.root / "data"
        session = data / "sessions" / "project" / "session"
        session.mkdir(parents=True)

        def entry(reason, plugin="rustbucket.core"):
            return {"plugin": plugin, "kind": "auto_review",
                    "data": {"reason": reason, "args": "PRIVATE", "reviewer": "PRIVATE"}}

        records = [{"t": "entry", "e": entry("denied")},
                   {"t": "entries", "entries": [entry("allowed")]},
                   {"t": "entry", "e": entry("provider_unavailable")},
                   {"t": "entry", "e": entry("PRIVATE")},
                   {"t": "entry", "e": entry("denied", plugin="other")}]
        (session / "log.jsonl").write_text("\n".join(json.dumps(r) for r in records))
        reasons = MODULE["auto_review_reasons"](data)
        self.assertEqual(reasons, {"allowed": 1, "provider_unavailable": 1, "unknown": 1})
        self.assertNotIn("PRIVATE", json.dumps(reasons))

    def test_auto_audit_is_bounded_and_rejects_malformed_logs(self):
        session = self.root / "sessions" / "session"
        session.mkdir(parents=True)
        path = session / "log.jsonl"
        path.write_text("not JSON")
        with self.assertRaises(ValueError):
            MODULE["auto_review_reasons"](self.root)
        path.write_text(" " * (MODULE["MAX_EVENTS_BYTES"] + 1))
        with self.assertRaises(ValueError):
            MODULE["auto_review_reasons"](self.root)

    def test_malformed_metrics_and_nonterminal_results_fail(self):
        good = {"type": "result", "subtype": "success"}
        for events in ([], [good, good], [good, {"type": "text_delta"}],
                       [{**good, "usage": {"output_tokens": -1}}],
                       [{**good, "usage": {"output_tokens": True}}],
                       [{**good, "usage": {"cache_creation_estimated": 1}}],
                       [{**good, "usage": {"cache_creation_estimated": None}}],
                       [{**good, "usage": {"unexpected": 1}}],
                       [{**good, "session_cost_usd": float("nan")}],
                       [{**good, "permission_denials": "bad"}]):
            with self.subTest(events=events), self.assertRaises(ValueError):
                self.events(events)

    def test_fixture_escape_and_duplicate_task_are_rejected(self):
        for name in ("../escape", "/absolute", "x/../../escape"):
            with self.assertRaises(ValueError):
                MODULE["safe_path"](self.root, name)
        suite = {"version": 1, "tasks": [self.tasks[0], self.tasks[0]]}
        path = self.root / "suite.json"
        path.write_text(json.dumps(suite))
        with self.assertRaises(ValueError):
            MODULE["load_suite"](path)

    def fake_binary(self, corrupt=False, teardown_status=0):
        binary = self.root / "rustbucket"
        binary.write_text(f"#!{sys.executable}\n" + """
import json, os, pathlib, sys
if sys.argv[1] == 'server':
    assert sys.argv[2:] == ['kill', '--force']
    sys.exit(TEARDOWN)
assert os.environ['HOME'] != os.path.expanduser('~root')
assert 'SHOULD_NOT_INHERIT' not in os.environ
assert os.environ['RUSTBUCKET_DATA_DIR'] != 'live-data'
pathlib.Path('totals.py').write_text('def total_in_range(values, lower, upper):\\n    return sum(v for v in values if lower <= v <= upper)\\n')
if CORRUPT:
    pathlib.Path('KEEP.txt').write_text('changed')
print(json.dumps({'type': 'result', 'subtype': 'success', 'provider': 'fake', 'model': 'fake', 'usage': {'input_tokens': 3, 'output_tokens': 2}}))
""".replace("TEARDOWN", str(teardown_status)).replace("CORRUPT", repr(corrupt)))
        binary.chmod(0o700)
        return binary

    def evaluate(self, **kwargs):
        config = self.root / "config"
        config.mkdir()
        (config / "init.lua").write_text("-- fixture config\n")
        return MODULE["evaluate"](self.tasks[0], self.fake_binary(**kwargs), config,
                                  "fake", "fake", "auto", 5, 10, [])

    def test_fake_end_to_end_is_isolated_and_passes_hidden_check(self):
        with patch.dict(os.environ, {"SHOULD_NOT_INHERIT": "secret", "RUSTBUCKET_DATA_DIR": "live-data"}):
            record = self.evaluate()
        self.assertTrue(record["passed"], record)
        self.assertTrue(record["checks_passed"])
        self.assertEqual(record["changed_files"], ["totals.py"])
        self.assertEqual(len(record["binary_sha256"]), 64)
        self.assertEqual(len(record["config_sha256"]), 64)
        self.assertNotIn("secret", json.dumps(record))

    def test_correct_code_does_not_pass_with_protected_mutation(self):
        record = self.evaluate(corrupt=True)
        self.assertTrue(record["checks_passed"])
        self.assertFalse(record["passed"])
        self.assertFalse(record["protected_files_unchanged"])

    def test_teardown_failure_prevents_checks_and_success(self):
        record = self.evaluate(teardown_status=1)
        self.assertFalse(record["teardown_ok"])
        self.assertFalse(record["checks_passed"])
        self.assertFalse(record["passed"])

    def test_timeout_reaps_command(self):
        status, timed_out = MODULE["run_process"](
            [sys.executable, "-c", "import time; time.sleep(60)"], cwd=self.root,
            env={"PATH": os.environ.get("PATH", "")}, output=self.root / "timeout", timeout=0.05)
        self.assertTrue(timed_out)
        self.assertLess(status, 0)

    def test_early_success_exit_does_not_complete_hidden_assertions(self):
        task = dict(self.tasks[0], check="raise SystemExit(0)")
        self.assertFalse(MODULE["run_check"](task, self.root, {}, self.root / "early-check"))

    def test_successful_parent_does_not_leave_background_child(self):
        pid_path = self.root / "child.pid"
        code = ("import subprocess, sys; from pathlib import Path; "
                "child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)']); "
                f"Path({str(pid_path)!r}).write_text(str(child.pid))")
        status, timed_out = MODULE["run_process"](
            [sys.executable, "-c", code], cwd=self.root, env={},
            output=self.root / "background", timeout=5)
        self.assertEqual(status, 0)
        self.assertFalse(timed_out)
        pid = int(pid_path.read_text())
        # A killed orphan can briefly await init's reap, but must not run.
        import time
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            stat = Path(f"/proc/{pid}/stat")
            if not stat.exists() or stat.read_text().rsplit(") ", 1)[1].startswith("Z"):
                break
            time.sleep(0.01)
        else:
            os.kill(pid, 9)
            self.fail("successful subprocess left a running descendant")

    def test_interrupted_teardown_retains_daemon_recovery_state(self):
        isolated = self.root / "isolated"
        isolated.mkdir()
        config = self.root / "config"
        config.mkdir()
        binary = self.fake_binary()

        def process(command, *, cwd, env, output, timeout):
            if command[1] == "server":
                (Path(env["RUSTBUCKET_DATA_DIR"]) / "rustbucket.pid").write_text("fake-pid")
                raise KeyboardInterrupt()
            output.write_text(json.dumps({"type": "result", "subtype": "success"}))
            return 0, False

        with patch.object(MODULE["tempfile"], "mkdtemp", return_value=str(isolated)), \
                patch.dict(MODULE["evaluate"].__globals__, {"run_process": process}), \
                self.assertRaises(KeyboardInterrupt):
            MODULE["evaluate"](self.tasks[0], binary, config, "fake", "fake", "auto", 5, 10, [])
        self.assertTrue((isolated / "data" / "rustbucket.pid").is_file())

    def test_no_implicit_live_calls(self):
        result = subprocess.run([sys.executable, str(Path(__file__).with_name("coding-eval.py"))],
                                capture_output=True, timeout=5)
        self.assertEqual(result.returncode, 2)
        self.assertIn(b"--run-live", result.stderr)
        self.assertEqual(result.stdout, b"")


if __name__ == "__main__":
    unittest.main()
