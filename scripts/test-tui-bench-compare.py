#!/usr/bin/env python3
"""Run with python3 scripts/test-tui-bench-compare.py; no third-party packages."""

import copy
import json
from pathlib import Path
import runpy
import tempfile
import unittest


compare_module = runpy.run_path(str(Path(__file__).with_name("tui-bench-compare.py")))
reports = compare_module["reports"]
compare = compare_module["compare"]


def record(repetition=0, elapsed=100):
    return {
        "schema_version": 1, "workload": "synthetic", "message_count": 30,
        "width": 120, "height": 40, "scenario": "typing", "backend": "TestBackend",
        "sample_count": 10, "warmup_draws": 3, "renderer_error_probe": True,
        "repetition": repetition, "rows": 200, "diagnostics": 0, "render_failures": 0,
        "metrics": {"handler_draw_us": {"p95": elapsed}},
    }


class CompareTests(unittest.TestCase):
    def load(self, records, success=True):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "run.log"
            text = "\n".join("RB_FRAME_BENCH " + json.dumps(r) for r in records)
            if success:
                text += "\ntest result: ok. 1 passed; 0 failed; 0 ignored;\n"
            path.write_text(text)
            return reports(path)

    def test_median_of_run_percentiles(self):
        before = self.load([record(0, 100), record(1, 300)])
        after = self.load([record(0, 50), record(1, 150)])
        lines = compare(before, after, "handler_draw_us", "p95")
        self.assertEqual(len(lines), 1)
        self.assertIn("200.0", lines[0])
        self.assertIn("100.0", lines[0])
        self.assertIn("-50.0%", lines[0])

    def test_rejects_incomplete_or_failed_runs(self):
        for records, success in [([], True), ([record()], False), ([record(), record()], True)]:
            with self.subTest(records=len(records), success=success), self.assertRaises(ValueError):
                self.load(records, success)
        for field in ("diagnostics", "render_failures"):
            bad = record()
            bad[field] = 1
            with self.assertRaises(ValueError):
                self.load([bad])

    def test_rejects_different_workloads_or_rows(self):
        before = self.load([record()])
        for field in ("message_count", "rows", "sample_count", "width", "repetition"):
            bad = record()
            bad[field] += 1
            with self.subTest(field=field), self.assertRaises(ValueError):
                compare(before, self.load([bad]), "handler_draw_us", "p95")

    def test_rejects_different_extended_fixture_parameters(self):
        before_record = record()
        before_record["fixture"] = {"items": 100, "setup": "incremental"}
        after_record = copy.deepcopy(before_record)
        after_record["fixture"]["items"] = 200
        with self.assertRaises(ValueError):
            compare(self.load([before_record]), self.load([after_record]), "handler_draw_us", "p95")
        same = copy.deepcopy(before_record)
        same["fixture"] = {"setup": "incremental", "items": 100}
        self.assertIn("+0.0%", compare(self.load([before_record]), self.load([same]), "handler_draw_us", "p95")[0])

    def test_zero_and_invalid_timings(self):
        zero = self.load([record(elapsed=0)])
        self.assertIn("n/a", compare(zero, zero, "handler_draw_us", "p95")[0])
        for value in (-1, float("inf"), float("nan")):
            bad = copy.deepcopy(zero)
            next(iter(bad.values()))[0]["metrics"]["handler_draw_us"]["p95"] = value
            with self.assertRaises(ValueError):
                compare(zero, bad, "handler_draw_us", "p95")


class ColdCompareTests(unittest.TestCase):
    def record(self, status="rendered", elapsed=100):
        return {
            "schema_version": 1, "workload": "log_prefix", "message_count": 4500,
            "fixture_sha256": "a" * 64,
            "width": 120, "height": 40, "repetition": 0, "status": status,
            "elapsed_us": elapsed, "rows": 500 if status == "rendered" else 0,
            "draw_error": False, "terminal_error": False, "protected_errors": 0,
            "diagnostics": 0 if status == "rendered" else 1,
            "budget_exceeded": status == "failed",
        }

    def load(self, record, complete=True):
        failed = int(record["status"] == "failed")
        text = 'RB_COLD_PROBE_BEGIN {"records":1}\n'
        text += "RB_COLD_PROBE " + json.dumps(record) + "\n"
        if complete:
            text += "RB_COLD_PROBE_END " + json.dumps({"records": 1, "failed": failed}) + "\n"
        text += "test result: FAILED. 0 passed; 1 failed;\n" if failed else "test result: ok. 1 passed; 0 failed;\n"
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "cold.log"
            path.write_text(text)
            return compare_module["cold_reports"](path)

    def test_failed_to_rendered_is_not_a_speed_ratio(self):
        before, after = self.load(self.record("failed", 1000)), self.load(self.record())
        line = compare_module["compare_cold"](before, after)[0]
        self.assertIn("rendered 0/1 -> 1/1", line)
        self.assertIn("no speedup ratio", line)
        self.assertNotIn("%", line)

    def test_successful_renderings_compare_time(self):
        line = compare_module["compare_cold"](self.load(self.record()), self.load(self.record(elapsed=50)))[0]
        self.assertIn("-50.0%", line)

    def test_rejects_different_replay_contents(self):
        before, after = self.record(), self.record()
        after["fixture_sha256"] = "b" * 64
        with self.assertRaises(ValueError):
            compare_module["compare_cold"](self.load(before), self.load(after))

    def test_rejects_truncation_and_false_success(self):
        with self.assertRaises(ValueError):
            self.load(self.record("failed"), complete=False)
        bad = self.record()
        bad["diagnostics"] = 1
        with self.assertRaises(ValueError):
            self.load(bad)


if __name__ == "__main__":
    unittest.main()
