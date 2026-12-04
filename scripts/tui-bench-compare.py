#!/usr/bin/env python3
"""Compare RB_FRAME_BENCH reports; negative changes mean less elapsed time."""

import argparse
import json
import math
import statistics
import sys
from pathlib import Path


KEY_FIELDS = (
    "workload", "message_count", "width", "height", "scenario", "backend",
    "sample_count", "warmup_draws", "renderer_error_probe",
)


def reports(path):
    lines = Path(path).read_text().splitlines()
    if not any(line.startswith("test result: ok. 1 passed; 0 failed;") for line in lines):
        raise ValueError("missing successful benchmark test result; capture the complete output")
    if any(line.startswith("test result: FAILED") for line in lines):
        raise ValueError("benchmark test failed")
    groups = {}
    for line in lines:
        marker = "RB_FRAME_BENCH "
        if marker not in line:
            continue
        record = json.loads(line.split(marker, 1)[1])
        if record["schema_version"] != 1:
            raise ValueError("unsupported benchmark schema")
        if record["diagnostics"] or record["render_failures"] or record["rows"] <= 0:
            raise ValueError("report contains renderer failures or missing rows")
        # New suites may add fixture sizes or setup modes. Do not silently
        # compare different workloads just because the legacy fields match.
        measured_fields = {"schema_version", "metrics", "repetition", "rows", "diagnostics", "render_failures"}
        extra = {k: v for k, v in record.items() if k not in KEY_FIELDS and k not in measured_fields}
        key = tuple(record[field] for field in KEY_FIELDS) + (json.dumps(extra, sort_keys=True),)
        group = groups.setdefault(key, {})
        repetition = record["repetition"]
        if repetition in group:
            raise ValueError("duplicate repetition; use one benchmark invocation per file")
        group[repetition] = record
    if not groups:
        raise ValueError("no RB_FRAME_BENCH reports found")
    return groups


def compare(before, after, metric, statistic):
    if before.keys() != after.keys():
        raise ValueError("workloads/settings differ; compare the same benchmark matrix")
    rows = []
    for key in sorted(before):
        old, new = before[key], after[key]
        if old.keys() != new.keys():
            raise ValueError("repetitions differ")
        if any(old[r]["rows"] != new[r]["rows"] for r in old):
            raise ValueError("rendered row counts differ; check correctness before comparing")
        values = []
        for group in (old, new):
            samples = [r["metrics"][metric][statistic] for r in group.values()]
            if any(not math.isfinite(v) or v < 0 for v in samples):
                raise ValueError("invalid timing value")
            values.append(statistics.median(samples))
        baseline, candidate = values
        change = f"{(candidate / baseline - 1) * 100:+.1f}%" if baseline else "n/a"
        workload, messages, width, height, scenario, *_ = key
        rows.append(
            f"{workload:12} {messages:6} {width}x{height:<4} {scenario:30} "
            f"{baseline:11.1f} {candidate:11.1f} {change:>8}"
        )
    return rows


def cold_reports(path):
    lines = Path(path).read_text().splitlines()
    begins, ends, records = [], [], []
    for line in lines:
        for marker, target in (("RB_COLD_PROBE_BEGIN ", begins), ("RB_COLD_PROBE_END ", ends), ("RB_COLD_PROBE ", records)):
            if marker in line:
                target.append(json.loads(line.split(marker, 1)[1]))
    if len(begins) != 1 or len(ends) != 1 or not records:
        raise ValueError("missing or ambiguous cold-probe boundaries")
    if begins[0]["records"] != len(records) or ends[0]["records"] != len(records):
        raise ValueError("incomplete cold probe")
    failed = sum(r["status"] == "failed" for r in records)
    if ends[0]["failed"] != failed:
        raise ValueError("cold-probe failure count differs")
    expected_result = "test result: FAILED. 0 passed; 1 failed;" if failed else "test result: ok. 1 passed; 0 failed;"
    if not any(line.startswith(expected_result) for line in lines):
        raise ValueError("cold-probe test result does not match its records")
    groups = {}
    for record in records:
        if record["schema_version"] != 1 or record["status"] not in ("failed", "rendered"):
            raise ValueError("invalid cold-probe record")
        if not math.isfinite(record["elapsed_us"]) or record["elapsed_us"] < 0:
            raise ValueError("invalid cold-probe timing")
        if record["status"] == "rendered" and (record["rows"] <= 0 or any(record[field] for field in ("draw_error", "terminal_error", "protected_errors", "diagnostics", "budget_exceeded"))):
            raise ValueError("cold probe claims success despite rendering errors")
        key = tuple(record[field] for field in ("workload", "message_count", "width", "height", "fixture_sha256"))
        group = groups.setdefault(key, {})
        repetition = record["repetition"]
        if repetition in group:
            raise ValueError("duplicate cold-probe repetition")
        group[repetition] = record
    return groups


def compare_cold(before, after):
    if before.keys() != after.keys():
        raise ValueError("cold-probe workloads differ")
    lines = []
    for key in sorted(before):
        old, new = before[key], after[key]
        if old.keys() != new.keys():
            raise ValueError("cold-probe repetitions differ")
        successes = [sum(r["status"] == "rendered" for r in group.values()) for group in (old, new)]
        total = len(old)
        label = f"{key[0]} {key[1]} messages {key[2]}x{key[3]}"
        if successes == [total, total]:
            if any(old[r]["rows"] != new[r]["rows"] for r in old):
                raise ValueError("cold-probe rendered row counts differ")
            b, a = (statistics.median(r["elapsed_us"] for r in group.values()) for group in (old, new))
            change = f"{(a / b - 1) * 100:+.1f}%" if b else "n/a"
            lines.append(f"{label}: median {b:.1f} -> {a:.1f} us ({change})")
        else:
            lines.append(f"{label}: rendered {successes[0]}/{total} -> {successes[1]}/{total}; no speedup ratio for failed renders")
    return lines


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before")
    parser.add_argument("after")
    parser.add_argument("--cold", action="store_true", help="compare failure-aware RB_COLD_PROBE outcomes")
    parser.add_argument("--metric", default="handler_draw_us")
    parser.add_argument("--statistic", choices=("p50", "p95", "p99", "mean", "max"), default="p95")
    args = parser.parse_args()
    try:
        if args.cold:
            print("\n".join(compare_cold(cold_reports(args.before), cold_reports(args.after))))
            return 0
        rows = compare(reports(args.before), reports(args.after), args.metric, args.statistic)
    except (OSError, ValueError, KeyError, TypeError) as error:
        parser.exit(2, f"comparison refused: {error}\n")
    print(f"{args.metric}: median of each run's {args.statistic}, in microseconds (not pooled)")
    print(f"{'workload':12} {'msgs':>6} {'size':9} {'scenario':30} {'before':>11} {'after':>11} {'change':>8}")
    print("\n".join(rows))
    print("Compare only successful runs with identical fixtures, builds and machine conditions.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
