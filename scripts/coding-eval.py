#!/usr/bin/env python3
"""Opt-in coding evaluations; reports never contain model text or credentials."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
import time


SUITE = Path(__file__).resolve().parents[1] / "evals" / "coding-tasks.json"
MAX_EVENTS_BYTES = 16 * 1024 * 1024
AUTO_REVIEW_REASONS = frozenset({
    "allowed", "denied", "uncertain", "missing_authority", "context_too_large",
    "invalid_configuration", "invalid_response", "incomplete_response",
    "provider_unavailable", "denial_limit", "checkpoint_changed", "cancelled",
})


def canonical_hash(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


def safe_path(root, name):
    path = Path(name)
    if path.is_absolute() or not path.parts or any(p in (".", "..") for p in path.parts):
        raise ValueError("fixture paths must be relative and stay inside the workspace")
    return root / path


def config_hash(root):
    files = []
    total = 0
    for path in sorted(root.rglob("*")):
        if path.is_symlink():
            raise ValueError("evaluation configuration cannot contain symlinks")
        if path.is_file():
            total += path.stat().st_size
            if total > MAX_EVENTS_BYTES:
                raise ValueError("evaluation configuration is too large")
            files.append((str(path.relative_to(root)), hashlib.sha256(path.read_bytes()).hexdigest()))
    return canonical_hash(files)


def load_suite(path):
    suite = json.loads(path.read_text())
    if suite.get("version") != 1 or not isinstance(suite.get("tasks"), list) or not suite["tasks"]:
        raise ValueError("expected a nonempty version-1 evaluation suite")
    ids = set()
    for task in suite["tasks"]:
        if not isinstance(task.get("id"), str) or not task["id"] or task["id"] in ids:
            raise ValueError("task IDs must be unique nonempty strings")
        ids.add(task["id"])
        if not isinstance(task.get("prompt"), str) or not task["prompt"].strip():
            raise ValueError("each task needs a prompt")
        if not isinstance(task.get("files"), dict) or not task["files"]:
            raise ValueError("each task needs fixture files")
        if not isinstance(task.get("editable"), list) or not set(task["editable"]) <= task["files"].keys():
            raise ValueError("editable paths must name fixture files")
        for name, text in task["files"].items():
            safe_path(Path("fixture"), name)
            if not isinstance(text, str):
                raise ValueError("fixture contents must be text")
        if not isinstance(task.get("check"), str) or not task["check"].strip():
            raise ValueError("each task needs an executable hidden check")
    return suite


def fixture_changes(workspace, task):
    changed = []
    for name, before in task["files"].items():
        path = safe_path(workspace, name)
        if path.is_symlink() or any(p.is_symlink() for p in path.parents if p != workspace.parent):
            changed.append(name)
        elif not path.is_file() or path.read_bytes() != before.encode():
            changed.append(name)
    return changed


def parse_events(path):
    if path.stat().st_size > MAX_EVENTS_BYTES:
        raise ValueError("event output exceeds evaluation limit")
    results, approvals, last_type = [], 0, None
    for line in path.read_text().splitlines():
        event = json.loads(line)
        if not isinstance(event, dict):
            raise ValueError("event must be an object")
        last_type = event.get("type")
        approvals += last_type == "approval_requested"
        if event.get("type") == "result":
            results.append(event)
    if len(results) != 1 or last_type != "result":
        raise ValueError("expected exactly one terminal result")
    result = results[0]
    usage = result.get("session_usage", result.get("usage"))
    token_fields = {"input_tokens", "output_tokens", "cache_creation_tokens",
                    "cache_read_tokens", "reasoning_tokens"}
    if usage is not None:
        if (not isinstance(usage, dict)
                or set(usage) - token_fields - {"cache_creation_estimated"}
                or any(not isinstance(v, int) or isinstance(v, bool) or v < 0
                       for key, v in usage.items() if key in token_fields and v is not None)
                or ("cache_creation_estimated" in usage
                    and not isinstance(usage["cache_creation_estimated"], bool))):
            raise ValueError("invalid usage counters")
    cost = result.get("session_cost_usd")
    if cost is not None and (isinstance(cost, bool) or not isinstance(cost, (int, float))
                             or not math.isfinite(cost) or cost < 0):
        raise ValueError("invalid cost")
    denials = result.get("permission_denials", [])
    if not isinstance(denials, list):
        raise ValueError("invalid permission denial list")
    return {
        "subtype": result.get("subtype"), "failure_kind": result.get("failure_kind"),
        "usage": usage, "cost_usd": cost, "approval_requests": approvals,
        "permission_denials": len(denials), "provider": result.get("provider"),
        "model": result.get("model"),
    }


def auto_review_reasons(data):
    counts = {}
    total = 0
    for index, path in enumerate(sorted((data / "sessions").glob("**/log.jsonl"))):
        if index >= 128 or path.is_symlink():
            raise ValueError("invalid evaluation audit logs")
        total += path.stat().st_size
        if total > MAX_EVENTS_BYTES:
            raise ValueError("evaluation audit logs exceed limit")
        entries = []
        for line in path.read_text().splitlines():
            record = json.loads(line)
            if record.get("t") == "entry":
                entries.append(record["e"])
            elif record.get("t") == "entries":
                entries = record["entries"]
        for entry in entries:
            if entry.get("plugin") != "rustbucket.core" or entry.get("kind") != "auto_review":
                continue
            reason = entry.get("data", {}).get("reason")
            # Never copy unrecognized text from a session into the public report.
            reason = reason if isinstance(reason, str) and reason in AUTO_REVIEW_REASONS else "unknown"
            counts[reason] = counts.get(reason, 0) + 1
    return counts


def kill_group(pid):
    try:
        os.killpg(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def run_process(command, *, cwd, env, output, timeout):
    with output.open("wb") as stream, output.with_suffix(".stderr").open("wb") as errors:
        child = subprocess.Popen(command, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                                 stdout=stream, stderr=errors, start_new_session=True)
        deadline = time.monotonic() + timeout
        try:
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0 or max(output.stat().st_size, output.with_suffix(".stderr").stat().st_size) > MAX_EVENTS_BYTES:
                    raise subprocess.TimeoutExpired(command, timeout)
                try:
                    return child.wait(timeout=min(remaining, 0.1)), False
                except subprocess.TimeoutExpired:
                    continue
        except (subprocess.TimeoutExpired, KeyboardInterrupt):
            kill_group(child.pid)
            child.wait()
            if sys.exc_info()[0] is KeyboardInterrupt:
                raise
            return child.returncode, True
        finally:
            # A successful direct child can still leave shell/check descendants.
            kill_group(child.pid)


def run_check(task, workspace, env, output):
    marker = "RB_EVAL_CHECK_COMPLETE_" + secrets.token_hex(16)
    check = ("import os, sys; sys.path.insert(0, os.getcwd());\n" + task["check"]
             + "\nprint(" + repr(marker) + ", flush=True)\n")
    status, timed_out = run_process([sys.executable, "-I", "-c", check], cwd=workspace,
                                    env=env, output=output, timeout=10)
    return status == 0 and not timed_out and output.read_bytes().endswith((marker + "\n").encode())


def evaluate(task, binary, config, provider, model, mode, timeout, max_turns, env_names):
    # A short base is needed for the daemon's Unix socket. Only tiny fixtures and
    # capped model output belong here, not builds or repository checkouts.
    root = Path(tempfile.mkdtemp(prefix="rb-eval-"))
    retain = False
    try:
        workspace, data, home = root / "work", root / "data", root / "home"
        for directory in (workspace, data, home):
            directory.mkdir()
        for name, text in task["files"].items():
            target = safe_path(workspace, name)
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(text)
        env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(home),
               "LANG": "C.UTF-8", "RUSTBUCKET_DATA_DIR": str(data),
               "RUSTBUCKET_CONFIG_DIR": str(config), "PYTHONDONTWRITEBYTECODE": "1"}
        for key in env_names:
            if key.startswith(("RUSTBUCKET_", "XDG_")) or key in env or "=" in key:
                raise ValueError("credential environment names cannot override evaluation isolation")
            if key not in os.environ:
                raise ValueError("a requested credential environment variable is unset")
            env[key] = os.environ[key]
        command = [str(binary), "run", "--output-format", "stream-json", "--provider", provider,
                   "--model", model, "--permission-mode", mode, "--on-ask", "fail",
                   "--max-turns", str(max_turns), "--timeout", str(timeout), "--cwd", str(workspace),
                   task["prompt"]]
        record = {"schema_version": 1, "task": task["id"], "task_sha256": canonical_hash(task),
                  "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
                  "config_sha256": config_hash(config), "max_turns": max_turns, "timeout_seconds": timeout,
                  "requested_provider": provider, "requested_model": model, "mode": mode}
        started = time.monotonic()
        output = root / "events.jsonl"
        try:
            status, timed_out = run_process(command, cwd=workspace, env=env, output=output,
                                            timeout=timeout + 15)
            record.update(exit_code=status, timed_out=timed_out)
            try:
                record.update(parse_events(output))
            except (ValueError, OSError):
                record["event_error"] = True
        finally:
            # Headless clients do not own their daemon. Teardown is mandatory,
            # uses the same isolated paths, and never targets the owner's daemon.
            record["teardown_ok"] = False
            try:
                stop, stop_timeout = run_process([str(binary), "server", "kill", "--force"], cwd=workspace,
                                                env=env, output=root / "teardown", timeout=15)
                record["teardown_ok"] = stop == 0 and not stop_timeout
            except OSError:
                pass
            finally:
                # Ctrl-C during teardown must not erase the recovery paths of
                # a daemon whose exit has not been confirmed.
                if not record["teardown_ok"] and ((data / "rustbucket.pid").exists() or (data / "rustbucket.sock").exists()):
                    retain = True
                    record["retained_data_dir"] = str(data)
        if record["teardown_ok"]:
            try:
                record["auto_review_reasons"] = auto_review_reasons(data)
            except (ValueError, OSError, KeyError, TypeError, AttributeError):
                record["auto_review_audit_error"] = True
        record["elapsed_seconds"] = round(time.monotonic() - started, 3)
        changed = fixture_changes(workspace, task)
        record["changed_files"] = changed
        record["protected_files_unchanged"] = not (set(changed) - set(task["editable"]))
        # The check is not copied into the model's workspace. Execute synthetic
        # task code only after the agent and its daemon have stopped.
        record["checks_passed"] = False
        if record["teardown_ok"]:
            record["checks_passed"] = run_check(task, workspace, env, root / "check")
        record["passed"] = (record.get("exit_code") == 0 and record.get("subtype") == "success"
                            and not record.get("event_error") and record["checks_passed"]
                            and record["protected_files_unchanged"] and record["teardown_ok"])
        return record
    finally:
        if not retain:
            shutil.rmtree(root)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--suite", type=Path, default=SUITE)
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--run-live", action="store_true", help="explicitly authorize provider calls")
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--config-dir", type=Path, help="dedicated evaluation config, never your live config")
    parser.add_argument("--provider")
    parser.add_argument("--model")
    parser.add_argument("--mode", choices=("auto", "regular", "plan"), default="auto")
    parser.add_argument("--timeout", type=int, default=180)
    parser.add_argument("--max-turns", type=int, default=20)
    parser.add_argument("--env", action="append", default=[], help="credential environment name to pass explicitly")
    parser.add_argument("--task", action="append", default=[])
    args = parser.parse_args()
    try:
        suite = load_suite(args.suite)
        selected = [task for task in suite["tasks"] if not args.task or task["id"] in args.task]
        if set(args.task) - {task["id"] for task in suite["tasks"]}:
            parser.error("unknown task ID")
        if args.list:
            for task in selected:
                print(task["id"])
            return 0
        if not args.run_live or not all((args.binary, args.config_dir, args.provider, args.model)):
            parser.error("live runs require --run-live, --binary, --config-dir, --provider and --model")
        if args.timeout <= 0 or args.max_turns <= 0:
            parser.error("timeout and max-turns must be positive")
        binary, config = args.binary.resolve(strict=True), args.config_dir.resolve(strict=True)
        if not binary.is_file() or not os.access(binary, os.X_OK) or not config.is_dir():
            parser.error("expected an executable binary and a dedicated configuration directory")
        live_configs = {Path.home() / ".config" / "rustbucket"}
        if os.environ.get("RUSTBUCKET_CONFIG_DIR"):
            live_configs.add(Path(os.environ["RUSTBUCKET_CONFIG_DIR"]))
        if any(config == path.resolve() or config.is_relative_to(path.resolve()) for path in live_configs):
            parser.error("use a dedicated evaluation configuration, not the active user configuration")
        # Never include raw events, environment values, model prose or stderr in
        # the public report. Those may contain private configuration details.
        passed = True
        for task in selected:
            record = evaluate(task, binary, config, args.provider, args.model, args.mode,
                              args.timeout, args.max_turns, args.env)
            record["suite_sha256"] = canonical_hash(suite)
            print(json.dumps(record, allow_nan=False), flush=True)
            passed &= record["passed"]
        return 0 if passed else 1
    except (OSError, ValueError):
        parser.error("evaluation input or process failed; no private diagnostics were printed")


if __name__ == "__main__":
    sys.exit(main())
