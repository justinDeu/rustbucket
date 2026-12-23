#!/usr/bin/env python3
"""Record a scripted rb-harness session in a real terminal on a private display."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess as sp
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
HARNESS = [str(ROOT / "target/debug/rb-harness"), "--name", "record"]
TERMINALS = {
    "ghostty": [
        "ghostty", "--title=Rustbucket", "--config-default-files=false", "--gtk-single-instance=false",
        "--window-width=92", "--window-height=23", "--shell-integration=none",
        "--quit-after-last-window-closed=true", "-e",
    ],
    "kitty": [
        "kitty", "--title", "Rustbucket", "--config", "NONE", "-o", "linux_display_server=x11",
        "-o", "remember_window_size=no", "-o", "initial_window_width=90c",
        "-o", "initial_window_height=20c", "-o", "shell_integration=disabled",
    ],
}


def typing():
    steps = [[0, "prompt", "Show me how the typing speed changes."]]
    for delay, text in [
        (200, "The first letter appears right away. As the model sends a few words at a time, "
              "the cursor moves across the line at a steady pace."),
        (58, "\n\nWhen the model speeds up, the cursor picks up speed too. Even if a whole "
             "sentence arrives in one go, you can still see it unfold across the screen."),
        (205, "\n\nAs the stream slows down again, the typing settles back into a gentler rhythm."),
    ]:
        for packet in re.findall(r"(?:\s*\S+){1,3}", text):
            steps.append([delay, "say", "--partial", "--", packet])
    steps[-1].remove("--partial")
    return steps


def scroll():
    text = "\n\n".join(f"Step {n} of the build" for n in range(1, 25))
    text += "\n\n```mermaid\nflowchart LR\n Build --> Test --> Release\n```\n\nBuild complete."
    steps = [[0, "prompt", "Show the build pipeline."], [80, "say", text]]
    for direction in ["wheel-up", "wheel-down"] * 2:
        for i in range(5):
            steps.append([800 if i == 0 else 45, "mouse", direction, "32", "10"])
    return steps


def read_steps(path):
    steps = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(steps, list) or not steps:
        raise ValueError("expected an array of recording steps")
    for n, step in enumerate(steps, 1):
        if not (isinstance(step, list) and len(step) >= 2 and type(step[0]) is int
                and 0 <= step[0] <= 60000 and all(isinstance(arg, str) for arg in step[1:])
                and step[1] in {"prompt", "say", "think", "key", "type", "mouse", "theme", "cmd"}):
            raise ValueError(f"step {n} needs [delay_ms, verb, ...string arguments]")
    return steps


def replay(steps, send, now=time.monotonic, sleep=time.sleep):
    # Schedule the start of each packet relative to the previous start.
    # Ignore the overhead of dispatching a verb, without banking missed ticks.
    last = now()
    for delay, *args in steps:
        sleep(max(0, last + delay / 1000 - now()))
        last = now()
        send(*args)


def verb(*args):
    return sp.check_output([*HARNESS, *args], text=True, timeout=40)


@contextlib.contextmanager
def running(command, **kwargs):
    with sp.Popen(command, **kwargs) as process:
        try:
            yield process
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except sp.TimeoutExpired:
                    process.kill()


def capture(terminal, theme, steps, output):
    command = [*TERMINALS[terminal], *HARNESS, "start", "--theme", theme]
    with running(command) as app:
        deadline = time.monotonic() + 15
        while True:
            if app.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError(f"{terminal} did not start rb-harness (check user namespaces)")
            if sp.run([*HARNESS, "ping"], capture_output=True, timeout=5).returncode == 0:
                break
            time.sleep(0.1)
        try:
            if any(step[1] == "mouse" for step in steps):
                verb("cmd", "/mouse on")
            verb("wait", "--toasts")
            # Record only the emulator window. Let X supply its actual pixel
            # size, including decorations, then crop to even dimensions for H.264.
            windows = sp.check_output(
                ["xdotool", "search", "--onlyvisible", "--class", terminal], text=True
            ).splitlines()
            if len(windows) != 1:
                raise RuntimeError(f"expected one visible {terminal} window, found {len(windows)}")
            ffmpeg = [
                "ffmpeg", "-loglevel", "error", "-f", "x11grab", "-draw_mouse", "0",
                "-framerate", "60", "-window_id", windows[0], "-i", os.environ["DISPLAY"],
                "-vf", "crop=trunc(iw/2)*2:trunc(ih/2)*2", "-c:v", "libx264", "-preset",
                "veryfast", "-crf", "16", "-threads", "3", "-pix_fmt", "yuv420p",
                "-movflags", "+faststart", "-progress", "pipe:1", "-y", output,
            ]
            # A pipe left unread during a long script can stall the encoder.
            with tempfile.TemporaryFile() as progress, running(
                ffmpeg, stdin=sp.PIPE, stdout=progress
            ) as encoder:
                deadline = time.monotonic() + 10
                while not os.fstat(progress.fileno()).st_size:
                    if encoder.poll() is not None or time.monotonic() >= deadline:
                        raise RuntimeError("FFmpeg failed to capture the first frame")
                    time.sleep(0.02)
                time.sleep(0.35)
                replay(steps, verb)
                time.sleep(1)
                if app.poll() is not None or encoder.poll() is not None:
                    raise RuntimeError("terminal or FFmpeg stopped during recording")
                encoder.communicate(b"q", timeout=10)
                if encoder.returncode:
                    raise RuntimeError(f"FFmpeg exited with status {encoder.returncode}")
        finally:
            if app.poll() is None:
                verb("stop")


def record(terminal, theme, steps, output):
    # Each emulator gets its own X server, session bus, config, and harness
    # socket. A failed capture must leave an existing recording intact.
    with tempfile.TemporaryDirectory() as tmp:
        env = {key: os.environ[key] for key in ("PATH", "LANG", "LC_ALL") if key in os.environ}
        env.update(HOME=tmp, XDG_RUNTIME_DIR=tmp, GDK_BACKEND="x11",
                   GTK_A11Y="none", LIBGL_ALWAYS_SOFTWARE="1", GSK_RENDERER="gl")
        with tempfile.TemporaryDirectory(dir=output.parent) as staging:
            clip = Path(staging) / "recording.mp4"
            task = Path(tmp) / "steps.json"
            task.write_text(json.dumps(steps))
            command = [
                "xvfb-run", "-a", "-s", "-screen 0 1920x1080x24 +extension GLX",
                "dbus-run-session", "--", sys.executable, str(Path(__file__).resolve()),
                "--capture", terminal, theme, str(task), str(clip),
            ]
            result = sp.run(command, env=env, stdout=sp.PIPE, stderr=sp.STDOUT, text=True)
            if result.returncode:
                raise RuntimeError(result.stdout.strip())
            clip.replace(output)
            print(output, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("terminal", choices=[*TERMINALS, "both"], nargs="?", default="both")
    parser.add_argument("--theme", default="rustbucket")
    scene = parser.add_mutually_exclusive_group()
    scene.add_argument("--scene", choices=["typing", "scroll"], default="typing")
    scene.add_argument("--script", type=Path, help="JSON array of [delay_ms, verb, ...args]")
    parser.add_argument("--out-dir", type=Path, default=ROOT / "target/recordings")
    args = parser.parse_args()
    terminals = list(TERMINALS) if args.terminal == "both" else [args.terminal]
    programs = ["Xvfb", "xvfb-run", "xauth", "dbus-run-session", "xdotool", "ffmpeg", *terminals]
    missing = [name for name in programs if not shutil.which(name)]
    if missing:
        parser.error("missing programs: " + ", ".join(missing))
    if not Path(HARNESS[0]).is_file():
        parser.error("build the harness with just build -p rb-harness")
    if args.script:
        name, steps = args.script.stem, read_steps(args.script)
    else:
        name = args.scene
        steps = typing() if name == "typing" else scroll()
    args.out_dir.mkdir(parents=True, exist_ok=True)
    for terminal in terminals:
        record(terminal, args.theme, steps, args.out_dir / f"{name}-{terminal}.mp4")


if __name__ == "__main__":
    try:
        if sys.argv[1:2] == ["--capture"]:
            _, _, terminal, theme, task, clip = sys.argv
            capture(terminal, theme, read_steps(Path(task)), Path(clip))
        else:
            main()
    except (OSError, ValueError, RuntimeError, sp.SubprocessError) as error:
        sys.exit(f"tui-record: {error}")
