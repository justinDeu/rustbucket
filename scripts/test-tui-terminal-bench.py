#!/usr/bin/env python3
"""Focused stdlib tests; no build, daemon or user configuration."""
import copy
import fcntl
import os
import pty
import runpy
import select
import termios
import threading
import time
import types
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

bench = types.SimpleNamespace(**runpy.run_path(str(Path(__file__).with_name("tui-terminal-bench.py"))))


class BenchTests(unittest.TestCase):
    def marker(self, **changes):
        fields = dict(phase="flush", seq=1, ns=123, input_len=1, errors=0,
                      protected_errors=0, diagnostics=0, server_deltas=0, frames=1)
        fields.update(changes)
        return bench.PREFIX + json.dumps(fields).encode() + b"\x07"

    def test_fragmented_and_chatter(self):
        parser = bench.Markers()
        data = b"test harness\x1b[2J" + self.marker() + b"unreported text"
        result = []
        for byte in data:
            result.extend(parser.feed(bytes([byte])))
        self.assertEqual(len(result), 1)
        self.assertEqual(result[0]["seq"], 1)
        self.assertNotIn(b"unreported text", parser.buffer)

    def test_ack_precedes_the_next_frame_even_when_a_read_splits_its_marker(self):
        output = bytearray()
        terminal = types.SimpleNamespace(write=lambda data, deadline: output.extend(data))
        first, second = self.marker(), self.marker(seq=2)
        parser = bench.Markers()
        frames = bench.forward_frames(parser, first + second[:-3], terminal, 1)
        self.assertEqual(next(frames)["seq"], 1)
        self.assertEqual(output, first)
        self.assertEqual(list(frames), [])
        rest = list(bench.forward_frames(parser, second[-3:], terminal, 1))
        self.assertEqual(rest[0]["seq"], 2)
        self.assertEqual(output, first + second)

    def test_errors_fail_closed(self):
        for key in ("errors", "protected_errors", "diagnostics"):
            with self.assertRaises(ValueError):
                bench.Markers().feed(self.marker(**{key: 1}))
        with self.assertRaises(ValueError):
            bench.Markers().feed(self.marker(ns="123"))
        with self.assertRaises(ValueError):
            bench.Markers().feed(bench.PREFIX + b"x" * 4097)

    def test_percentiles(self):
        self.assertEqual(bench.summary([1, 2, 3, 4])["p50"], 2)
        self.assertEqual(bench.summary([1, 2, 3, 4])["p99"], 4)
        for values in ([], [-1], [float("nan")], [float("inf")]):
            with self.assertRaises(ValueError):
                bench.summary(values)

    def test_config(self):
        a = bench.config(["--histories", "2,3", "--samples", "2", "--stream-ms", "4"])
        self.assertEqual(a.histories, [2, 3])
        self.assertEqual(a.stream_ms, 4)
        for args in (["--histories", "0"], ["--samples", "0"], ["--modes", "live"],
                     ["--stream-ms", "-1"], ["--histories", "2,2"], ["--modes", "burst,burst"]):
            with self.assertRaises(SystemExit):
                bench.config(args)

    def test_required_counters(self):
        for key in ("server_deltas", "frames"):
            for value in (-1, None, 1.5, True):
                with self.assertRaises(ValueError):
                    bench.Markers().feed(self.marker(**{key: value}))
            marker = json.loads(self.marker()[len(bench.PREFIX):-1])
            del marker[key]
            with self.assertRaises(ValueError):
                bench.Markers().feed(bench.PREFIX + json.dumps(marker).encode() + b"\x07")

    def report(self):
        settings = vars(bench.config(["--histories", "2", "--samples", "2", "--repetitions", "1"]))
        del settings["binary"], settings["compare"], settings["output"]
        rows = [{k: v for k, v in zip(("queue_delay_us", "handler_to_flush_us", "inject_to_output_us"),
                                     (1, 2, 3))} for _ in range(2)]
        cases = [dict(history_turns=2, history_messages=4, mode=m, repetition=0,
                      inserted_characters=2, errors=0, protected_errors=0, diagnostics=0,
                      server_deltas=0, frames=2, samples=rows,
                      metrics_us={k: bench.summary([r[k] for r in rows]) for k in rows[0]})
                 for m in settings["modes"]]
        return dict(schema_version=2, benchmark="tui-terminal-latency", measurement_layer="pty_transport",
                    clock="CLOCK_MONOTONIC", fixture="synthetic-cache-markdown-v1",
                    settings=settings, probe_overhead_included=True, cases=cases)

    def test_compare_keyed(self):
        before, after = self.report(), self.report()
        after["cases"].reverse()
        result = bench.compare_reports(before, after)
        self.assertEqual(len(result["cases"]), 2)
        self.assertEqual(result["cases"][0]["metrics_us"]["queue_delay_us"]["p95"]["delta"], 0)

    def test_compare_mismatch_and_incomplete(self):
        before = self.report()
        for key in ("schema_version", "fixture", "measurement_layer", "clock", "settings"):
            after = copy.deepcopy(before)
            after[key] = None
            with self.assertRaises(ValueError):
                bench.compare_reports(before, after)
        mutations = [lambda r: r["cases"].pop(),
                     lambda r: r["cases"].append(copy.deepcopy(r["cases"][0])),
                     lambda r: r["cases"][0]["samples"].pop(),
                     lambda r: r["cases"][0].update(errors=1),
                     lambda r: r["cases"][0].update(repetition=1),
                     lambda r: r["cases"][0]["samples"][0].update(queue_delay_us=float("nan"))]
        for mutate in mutations:
            after = copy.deepcopy(before)
            mutate(after)
            with self.assertRaises(ValueError):
                bench.compare_reports(before, after)
        before["settings"]["stream_ms"] = 1
        with self.assertRaises(ValueError):
            bench.compare_reports(before, before)

    def test_mock_emulator_fifo_and_restore(self):
        master, slave = pty.openpty()
        saved = termios.tcgetattr(slave)
        flags = fcntl.fcntl(slave, fcntl.F_GETFL)
        finished = threading.Event()
        queries = []

        def emulator():
            data = b""
            while not finished.is_set():
                if select.select([master], [], [], 0.05)[0]:
                    data += os.read(master, 4096)
                    while b"\x1b[6n" in data:
                        head, data = data.split(b"\x1b[6n", 1)
                        queries.append(head)
                        os.write(master, b"\x1b[I\x1b[<35;85;24M\x1b[12;")
                        time.sleep(0.002)
                        os.write(master, b"34R")
        thread = threading.Thread(target=emulator)
        thread.start()
        try:
            with bench.TerminalAck(slave, slave) as terminal:
                for text in (b"synthetic frame one", b"synthetic frame two"):
                    terminal.write(text, time.monotonic() + 1)
                    start = time.monotonic_ns()
                    self.assertGreaterEqual(terminal.barrier(time.monotonic() + 1), start)
            self.assertEqual(queries, [b"synthetic frame one", b"synthetic frame two"])
            self.assertEqual(termios.tcgetattr(slave), saved)
            self.assertEqual(fcntl.fcntl(slave, fcntl.F_GETFL), flags)
        finally:
            finished.set()
            thread.join(timeout=1)
            os.close(master)
            os.close(slave)

    def test_ack_rejects_input_beside_automatic_reports(self):
        for unexpected in (b"x", b"\x1b[<64;3;4M", b"\x1b[<0;3;4M"):
            master, slave = pty.openpty()
            try:
                with bench.TerminalAck(slave, slave) as terminal:
                    os.write(master, b"\x1b[I" + unexpected)
                    with self.assertRaises(ValueError):
                        terminal.barrier(time.monotonic() + 1)
            finally:
                os.close(master)
                os.close(slave)

    def test_ack_timeout_interrupt_restore(self):
        master, slave = pty.openpty()
        try:
            saved = termios.tcgetattr(slave)
            flags = fcntl.fcntl(slave, fcntl.F_GETFL)
            for interrupt in (False, True):
                with self.assertRaises(KeyboardInterrupt if interrupt else TimeoutError):
                    with bench.TerminalAck(slave, slave) as terminal:
                        if interrupt:
                            os.write(master, b"\x03")
                        terminal.barrier(time.monotonic() + 0.05)
                self.assertEqual(termios.tcgetattr(slave), saved)
                self.assertEqual(fcntl.fcntl(slave, fcntl.F_GETFL), flags)
            with self.assertRaises(TimeoutError):
                with bench.TerminalAck(slave, slave) as terminal:
                    terminal.write(b"x" * 1000000, time.monotonic() + 0.05)
        finally:
            os.close(master)
            os.close(slave)

    def test_protocol_driver_streaming(self):
        with tempfile.TemporaryDirectory() as directory:
            fake = Path(directory) / "driver"
            source = f"#!{sys.executable}\n" + '''import os, json, time, tty
tty.setraw(0)
def emit(phase, seq, size, deltas, frames):
    fields = dict(phase=phase, seq=seq, ns=time.monotonic_ns(), input_len=size,
                  errors=0, protected_errors=0, diagnostics=0, server_deltas=deltas, frames=frames)
    os.write(1, b"\\x1b]777;rb-latency;" + json.dumps(fields).encode() + b"\\x07")
emit("ready", 0, 0, 10, 1)
for seq in range(1, int(os.environ["RB_LATENCY_SAMPLES"]) + 1):
    os.read(0, 1)
    emit("dequeue", seq, seq-1, 10, seq)
    emit("flush", seq, seq, 10, seq+1)
'''
            fake.write_text(source)
            fake.chmod(0o700)
            a = bench.config(["--samples", "2", "--timeout", "2"])
            result = bench.run_case(fake, a, 1, "paced", 0)
            self.assertEqual(result["frames"], 2)
            self.assertEqual(result["server_deltas"], 0)
            a.stream_ms = 1
            with self.assertRaises(ValueError):
                bench.run_case(fake, a, 1, "burst", 0)
            fake.write_text(source.replace('emit("flush", seq, seq, 10, seq+1)',
                                           'emit("flush", seq, seq, 10+seq, seq+1)').replace(
                                           'emit("dequeue", seq, seq-1, 10, seq)',
                                           'emit("dequeue", seq, seq-1, 9+seq, seq)'))
            result = bench.run_case(fake, a, 1, "paced", 0)
            self.assertEqual(result["server_deltas"], 2)

    def test_stop_process_group(self):
        child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"],
                                 start_new_session=True)
        bench.stop(child)
        self.assertIsNotNone(child.poll())

    def test_timeout_and_cleanup(self):
        with tempfile.TemporaryDirectory() as directory:
            fake = Path(directory) / "driver"
            fake.write_text("#!/bin/sh\nexec sleep 60\n")
            fake.chmod(0o700)
            a = bench.config(["--timeout", "1", "--samples", "1"])
            with self.assertRaises(TimeoutError):
                bench.run_case(fake, a, 1, "paced", 0)


if __name__ == "__main__":
    unittest.main()
