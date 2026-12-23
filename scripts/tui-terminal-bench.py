#!/usr/bin/env python3
"""Linux PTY transport latency, NOT compositor/physical pixel latency.

Default OSC observation proves only that bytes reached the PTY reader.
--emulator-ack explicitly forwards synthetic output to the current TTY and uses
DSR replies as an emulator parsing/transport upper bound, NOT pixel latency.
No terminal is launched. Run comparisons with --compare BEFORE.json AFTER.json.
"""
import argparse
import errno
import fcntl
import json
import math
import os
from pathlib import Path
import pty
import re
import select
import shlex
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
import tty

TEST = "runtime::lifecycle::latency_probe::terminal_latency_driver"
PREFIX = b"\x1b]777;rb-latency;"
ROOT = Path(__file__).resolve().parent.parent


class Markers:
    """Incremental bounded parser; discard terminal bytes and harness chatter."""
    def __init__(self):
        self.buffer = b""

    def feed(self, data):
        self.buffer += data
        result = []
        while True:
            start = self.buffer.find(PREFIX)
            if start < 0:
                keep = next((n for n in range(len(PREFIX) - 1, 0, -1)
                             if self.buffer.endswith(PREFIX[:n])), 0)
                self.buffer = self.buffer[-keep:] if keep else b""
                break
            self.buffer = self.buffer[start:]
            end = self.buffer.find(b"\x07", len(PREFIX))
            if end < 0:
                if len(self.buffer) > 4096:
                    raise ValueError("oversize probe marker")
                break
            try:
                value = json.loads(self.buffer[len(PREFIX):end])
            except (ValueError, UnicodeError):
                raise ValueError("invalid probe marker") from None
            fields = ("seq", "ns", "input_len", "errors", "protected_errors", "diagnostics",
                      "server_deltas", "frames")
            if (not isinstance(value, dict) or value.get("phase") not in ("ready", "dequeue", "flush")
                    or any(type(value.get(k)) is not int or value[k] < 0 for k in fields)):
                raise ValueError("invalid probe fields")
            if any(value[k] for k in ("errors", "protected_errors", "diagnostics")):
                raise ValueError("driver reported errors")
            result.append(value)
            self.buffer = self.buffer[end + 1:]
        return result


def summary(values):
    if not values or any(type(v) not in (int, float) or not math.isfinite(v) or v < 0 for v in values):
        raise ValueError("empty, nonfinite or negative latency sample")
    values = sorted(values)
    return {**{f"p{p}": values[math.ceil(len(values) * p / 100) - 1] for p in (50, 95, 99)},
            "max": values[-1], "mean": sum(v / len(values) for v in values)}


def positive(value):
    n = int(value)
    if n <= 0:
        raise argparse.ArgumentTypeError("must be positive")
    return n


def config(argv=None):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--output", type=Path, help="write clean JSON here (required for live emulator mode)")
    p.add_argument("--compare", nargs=2, type=Path, metavar=("BEFORE", "AFTER"))
    p.add_argument("--emulator-ack", action="store_true", help="explicit live TTY forwarding and DSR barrier")
    p.add_argument("--binary", type=Path, help="explicit optimized rb-tui unit-test binary")
    p.add_argument("--histories", default="100,300,600", help="comma-separated positive turn counts")
    p.add_argument("--samples", type=positive, default=30)
    p.add_argument("--repetitions", type=positive, default=3)
    p.add_argument("--modes", default="paced,burst")
    p.add_argument("--pace-ms", type=positive, default=20)
    p.add_argument("--stream-ms", type=int, default=0, help="0 disables synthetic delta producer")
    p.add_argument("--width", type=positive, default=120)
    p.add_argument("--height", type=positive, default=40)
    p.add_argument("--timeout", type=positive, default=60, help="per-child deadline, including setup")
    a = p.parse_args(argv)
    try:
        a.histories = [positive(x) for x in a.histories.split(",")]
    except (ValueError, argparse.ArgumentTypeError):
        p.error("invalid histories")
    a.modes = a.modes.split(",")
    if len(set(a.histories)) != len(a.histories) or len(set(a.modes)) != len(a.modes):
        p.error("duplicate histories or modes")
    if any(m not in ("paced", "burst") for m in a.modes) or a.stream_ms < 0:
        p.error("invalid modes or stream interval")
    if a.emulator_ack and not a.output:
        p.error("--emulator-ack requires --output for uncontaminated JSON")
    if max(a.width, a.height) > 65535:
        p.error("terminal dimensions exceed PTY limit")
    return a


def binary_path(explicit):
    if explicit:
        return explicit.resolve(strict=True)
    # Cargo artifact metadata only, never guess/glob executables in target/.
    command = shlex.split(os.environ.get("RB_CARGO", "cargo")) + [
        "test", "--locked", "-p", "rb-tui", "--lib", "--release", "--no-run", "--message-format=json"]
    built = subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE, text=True, check=True)
    candidates = []
    for line in built.stdout.splitlines():
        item = json.loads(line)
        if (item.get("reason") == "compiler-artifact" and item.get("target", {}).get("name") == "rb_tui"
                and item.get("profile", {}).get("test") and item.get("executable")):
            candidates.append(Path(item["executable"]))
    if len(candidates) != 1:
        raise ValueError("cargo did not identify exactly one rb-tui test executable")
    return candidates[0]


def stop(child):
    if child.poll() is None:
        os.killpg(child.pid, signal.SIGTERM)
        try:
            child.wait(timeout=1)
        except subprocess.TimeoutExpired:
            os.killpg(child.pid, signal.SIGKILL)
            child.wait(timeout=5)


def forward_frames(parser, data, terminal, deadline):
    """Pause at each complete marker so its DSR precedes the next frame.

    A PTY read can end midway through a later OSC. Sending the DSR after
    that whole read would put it inside the OSC, where it can be ignored.
    """
    if not terminal:
        yield from parser.feed(data)
        return
    start = 0
    while start < len(data):
        end = data.find(b"\x07", start)
        stop = len(data) if end == -1 else end + 1
        part = data[start:stop]
        terminal.write(part, deadline)
        yield from parser.feed(part)
        start = stop


def run_case(binary, a, history, mode, repetition, terminal=None):
    injections, dequeues, samples = {}, {}, {}
    parser = Markers()
    ready = False
    baseline = latest = None
    next_send = None
    deadline = time.monotonic() + a.timeout
    with tempfile.TemporaryDirectory(prefix="rb-pty-") as root:
        # Deliberately whitelist environment: no credentials, provider settings,
        # config overrides or inherited session/plugin paths reach the child.
        env = {"PATH": os.defpath, "TERM": "xterm-256color", "LANG": "C.UTF-8",
               "HOME": root, "TMPDIR": root, "RB_TEST_TMPDIR": root,
               "RUSTBUCKET_CONFIG_DIR": root + "/config", "RUSTBUCKET_DATA_DIR": root + "/data",
               "XDG_CONFIG_HOME": root, "XDG_DATA_HOME": root, "XDG_STATE_HOME": root,
               "RB_LATENCY_DRIVER": "1", "RB_LATENCY_SAMPLES": str(a.samples),
               "RB_LATENCY_HISTORY": str(history), "RB_LATENCY_STREAM_MS": str(a.stream_ms)}
        master, slave = pty.openpty()
        child = None
        try:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", a.height, a.width, 0, 0))
            child = subprocess.Popen([str(binary), TEST, "--exact", "--ignored", "--nocapture", "--test-threads=1"],
                                     stdin=slave, stdout=slave, stderr=slave, env=env, cwd=root,
                                     start_new_session=True)
            os.close(slave)
            slave = None
            while True:
                if terminal:
                    terminal.check_input()
                now = time.monotonic()
                if now >= deadline:
                    raise TimeoutError("PTY driver deadline exceeded")
                if ready and len(injections) < a.samples and now >= next_send:
                    count = a.samples - len(injections) if mode == "burst" else 1
                    stamp = time.monotonic_ns()
                    written = os.write(master, b"x" * count)
                    for _ in range(written):
                        injections[len(injections) + 1] = stamp
                    next_send = now + a.pace_ms / 1000
                wait = min(0.05, deadline - now)
                if ready and len(injections) < a.samples:
                    wait = min(wait, max(0, next_send - time.monotonic()))
                readable, _, _ = select.select([master], [], [], wait)
                if readable:
                    try:
                        data = os.read(master, 65536)
                    except OSError as e:
                        if e.errno != errno.EIO:
                            raise
                        data = b""
                    observed = time.monotonic_ns()
                    if not data:
                        break
                    for m in forward_frames(parser, data, terminal, deadline):
                        seq = m["seq"]
                        if latest and any(m[k] < latest[k] for k in ("server_deltas", "frames")):
                            raise ValueError("probe counters regressed")
                        latest = m
                        if m["phase"] == "ready":
                            if ready or seq != 0 or m["input_len"] != 0:
                                raise ValueError("invalid readiness")
                            baseline = m
                            ready, next_send = True, time.monotonic()
                        elif m["phase"] == "dequeue":
                            if seq not in injections or seq in dequeues or m["input_len"] != seq - 1:
                                raise ValueError("invalid dequeue sequence")
                            dequeues[seq] = m["ns"]
                        elif seq not in samples:
                            if seq not in dequeues or m["input_len"] != seq:
                                raise ValueError("invalid flush sequence")
                            samples[seq] = {"queue_delay_us": (dequeues[seq] - injections[seq]) / 1000,
                                            "handler_to_flush_us": (m["ns"] - dequeues[seq]) / 1000,
                                            "inject_to_output_us": (observed - injections[seq]) / 1000}
                            if terminal:
                                ack = terminal.barrier(deadline)
                                samples[seq]["inject_to_terminal_ack_us"] = (ack - injections[seq]) / 1000
            child.wait(timeout=max(0.01, deadline - time.monotonic()))
            if child.returncode != 0 or len(samples) != a.samples:
                raise ValueError("driver failed or incomplete samples (terminal text suppressed)")
            server_deltas = latest["server_deltas"] - baseline["server_deltas"]
            frames = latest["frames"] - baseline["frames"]
            if a.stream_ms > 0 and server_deltas == 0:
                raise ValueError("streaming case processed no server deltas during measurement")
        finally:
            if child is not None:
                stop(child)
            os.close(master)
            if slave is not None:
                os.close(slave)
    rows = [samples[n] for n in range(1, a.samples + 1)]
    return {"history_turns": history, "history_messages": history * 2, "mode": mode,
            "repetition": repetition, "inserted_characters": len(samples),
            "errors": 0, "protected_errors": 0, "diagnostics": 0,
            "server_deltas": server_deltas, "frames": frames,
            "samples": rows, "metrics_us": {k: summary([r[k] for r in rows]) for k in rows[0]}}


class TerminalAck:
    """One outstanding DSR at a time: replies are consumed in FIFO order.

    The barrier covers all output forwarded so far, possibly several frames.
    It measures parsing/transport plus scheduling, never display presentation.
    """
    def __init__(self, input_fd=0, output_fd=1):
        self.input_fd, self.output_fd = input_fd, output_fd
        self.saved = None
        self.flags = {}
        self.active = False
        self.buffer = b""

    def __enter__(self):
        if (not os.isatty(self.input_fd) or not os.isatty(self.output_fd)
                or os.ttyname(self.input_fd) != os.ttyname(self.output_fd)):
            raise ValueError("emulator ack requires stdin/stdout on the same TTY")
        self.saved = termios.tcgetattr(self.input_fd)
        self.flags = {fd: fcntl.fcntl(fd, fcntl.F_GETFL)
                      for fd in (self.input_fd, self.output_fd)}
        try:
            tty.setraw(self.input_fd, termios.TCSANOW)
            for fd, flags in self.flags.items():
                fcntl.fcntl(fd, fcntl.F_SETFL, flags | os.O_NONBLOCK)
            self.active = True
        except BaseException:
            self.__exit__(None, None, None)
            raise
        return self

    def __exit__(self, *_):
        try:
            # A killed child may not have disabled its terminal modes. Best effort,
            # nonblocking: restoration must not hang behind a stopped emulator.
            if self.active:
                self.active = False
                try:
                    os.write(self.output_fd, b"\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1049l\x1b[?25h\x1b[0m")
                except OSError:
                    pass
            if self.saved is not None:
                termios.tcsetattr(self.input_fd, termios.TCSANOW, self.saved)
        finally:
            for fd, flags in self.flags.items():
                fcntl.fcntl(fd, fcntl.F_SETFL, flags)

    def check_input(self):
        if select.select([self.input_fd], [], [], 0)[0]:
            data = os.read(self.input_fd, 4096)
            if b"\x03" in data:
                raise KeyboardInterrupt
            if not data:
                raise ValueError("terminal input closed")
            # Ghostty reports current focus and pointer position when the
            # driver enables tracking. Neither is a DSR or an injected key.
            # Preserve clicks, wheels, keystrokes and malformed input.
            self.buffer = re.sub(rb"\x1b\[(?:[IO]|<35;[0-9]+;[0-9]+M)", b"", self.buffer + data)
            if len(self.buffer) > 128:
                raise ValueError("unexpected terminal input")

    def write(self, data, deadline):
        while data:
            self.check_input()
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("terminal output deadline exceeded")
            if select.select([], [self.output_fd], [], min(remaining, 0.05))[1]:
                try:
                    data = data[os.write(self.output_fd, data):]
                except BlockingIOError:
                    pass

    def barrier(self, deadline):
        self.check_input()
        if self.buffer:
            raise ValueError("unsolicited terminal reply/input")
        self.write(b"\x1b[6n", deadline)
        while True:
            self.check_input()
            match = re.fullmatch(rb"\x1b\[[1-9][0-9]*;[1-9][0-9]*R", self.buffer)
            if match:
                self.buffer = b""
                return time.monotonic_ns()
            if self.buffer:
                partial_dsr = re.fullmatch(rb"\x1b(?:\[(?:[0-9]*(?:;[0-9]*)?)?)?", self.buffer)
                partial_motion = re.fullmatch(rb"\x1b\[<(?:3|35|35;[0-9]*(?:;[0-9]*)?)?", self.buffer)
                if not (partial_dsr or partial_motion):
                    raise ValueError("invalid terminal reply/input")
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("terminal ack deadline exceeded")
            select.select([self.input_fd], [], [], min(remaining, 0.05))


def compare_reports(before, after):
    """Validate complete keyed repetitions and compare each case, never pool modes."""
    identity = ("schema_version", "benchmark", "measurement_layer", "clock", "fixture",
                "settings", "probe_overhead_included")
    if any(k not in before or k not in after or before[k] != after[k] for k in identity):
        raise ValueError("incompatible terminal reports")
    if (before["schema_version"] != 2 or before["benchmark"] != "tui-terminal-latency"
            or before["clock"] != "CLOCK_MONOTONIC"
            or before["measurement_layer"] not in ("pty_transport", "emulator_ack")):
        raise ValueError("unsupported terminal report")
    settings = before["settings"]
    for name in ("samples", "repetitions", "pace_ms", "width", "height", "timeout"):
        if type(settings.get(name)) is not int or settings[name] <= 0:
            raise ValueError("invalid report settings")
    if type(settings.get("stream_ms")) is not int or settings["stream_ms"] < 0:
        raise ValueError("invalid streaming settings")
    histories, modes = settings["histories"], settings["modes"]
    if (not histories or not modes or len(set(histories)) != len(histories)
            or len(set(modes)) != len(modes)
            or any(type(h) is not int or h <= 0 for h in histories)
            or any(m not in ("paced", "burst") for m in modes)):
        raise ValueError("invalid case settings")
    ack = before["measurement_layer"] == "emulator_ack"
    if settings.get("emulator_ack") is not ack:
        raise ValueError("inconsistent measurement layer")
    expected = {(h, m, r) for h in histories for m in modes for r in range(settings["repetitions"])}
    metrics = {"queue_delay_us", "handler_to_flush_us", "inject_to_output_us"}
    if ack:
        metrics.add("inject_to_terminal_ack_us")

    def validated(report):
        cases = {}
        for case in report["cases"]:
            key = (case["history_turns"], case["mode"], case["repetition"])
            if key not in expected or key in cases:
                raise ValueError("duplicate or unexpected case")
            if (case["history_messages"] != key[0] * 2
                    or case["inserted_characters"] != settings["samples"]
                    or len(case["samples"]) != settings["samples"]):
                raise ValueError("incomplete case samples")
            for name in ("errors", "protected_errors", "diagnostics", "server_deltas", "frames"):
                if type(case.get(name)) is not int or case[name] < 0:
                    raise ValueError("missing/invalid case counters")
            if (any(case[k] for k in ("errors", "protected_errors", "diagnostics"))
                    or settings["stream_ms"] > 0 and case["server_deltas"] == 0):
                raise ValueError("failed or inactive streaming case")
            if any(set(row) != metrics for row in case["samples"]):
                raise ValueError("incomplete sample metrics")
            calculated = {k: summary([row[k] for row in case["samples"]]) for k in metrics}
            if calculated != case["metrics_us"]:
                raise ValueError("inconsistent summaries")
            cases[key] = calculated
        if set(cases) != expected:
            raise ValueError("incomplete repetitions")
        return cases

    left, right = validated(before), validated(after)
    return {"benchmark": "tui-terminal-latency-comparison", "settings": settings,
            "measurement_layer": before["measurement_layer"],
            "cases": [{"history_turns": h, "mode": m, "repetition": r,
                       "metrics_us": {metric: {stat: {
                           "before": value, "after": right[(h, m, r)][metric][stat],
                           "delta": right[(h, m, r)][metric][stat] - value}
                           for stat, value in stats.items()}
                           for metric, stats in left[(h, m, r)].items()}}
                      for h, m, r in sorted(expected)]}


def main():
    a = config()
    if a.compare:
        encoded = json.dumps(compare_reports(*(json.loads(p.read_text()) for p in a.compare)),
                             sort_keys=True, allow_nan=False)
        if a.output:
            a.output.write_text(encoded + "\n")
        else:
            print(encoded)
        return
    binary = binary_path(a.binary)
    settings = {k: v for k, v in vars(a).items() if k not in ("binary", "compare", "output")}
    terminal = TerminalAck() if a.emulator_ack else None
    try:
        if terminal:
            terminal.__enter__()
        cases = [run_case(binary, a, h, m, r, terminal) for h in a.histories
                 for m in a.modes for r in range(a.repetitions)]
    finally:
        if terminal:
            terminal.__exit__(None, None, None)
    report = {"schema_version": 2, "benchmark": "tui-terminal-latency",
              "measurement_layer": "emulator_ack" if terminal else "pty_transport",
              "clock": "CLOCK_MONOTONIC",
              "fixture": "synthetic-cache-markdown-v1", "settings": settings,
              "probe_overhead_included": True, "cases": cases}
    encoded = json.dumps(report, sort_keys=True, allow_nan=False)
    if a.output:
        a.output.write_text(encoded + "\n")
    else:
        print(encoded)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, TimeoutError, OSError, subprocess.SubprocessError) as error:
        # Do not print terminal output or arbitrary exception payloads.
        raise SystemExit("terminal benchmark failed: " + type(error).__name__) from None
