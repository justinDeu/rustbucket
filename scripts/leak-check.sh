#!/usr/bin/env bash
# leak-check: run the whole test suite and fail if it leaves a file, a
# directory or a process behind.
#
# Usage: scripts/leak-check.sh [cargo test args...]
#
# The suite runs against a private test base, a fresh directory under the
# outer one (RB_TEST_TMPDIR, else TMPDIR, else /tmp). Tests make every
# directory under RB_TEST_TMPDIR (and TMPDIR, for what asks `std::env::temp_dir`
# or `tempfile` directly), so a clean run leaves the private base empty and no
# process that was started inside it. The script fails on:
#
#   - any entry left in the private base,
#   - any new entry in the outer base, or in /tmp, whose name starts with a
#     prefix this repository's tests use (a test that hardcodes a path and
#     ignores both variables). Other names are listed as a warning, because
#     another program on the machine may add them,
#   - any process whose command line, environment or working directory names
#     the private base (a daemon that outlived its test, a stray job),
#   - a probe test that finds `std::env::temp_dir()` is not the private base,
#   - a failing test run.
#
# The test run gets TMPDIR through cargo's `[env]` table with `force = true`.
# A cargo wrapper such as bbcargo exports its own TMPDIR, and the plain
# variable would never reach the test processes. The probe test
# (`leak_check_probe_sees_the_private_base` in rb-testing) runs on its own
# first and fails the check when the base did not arrive or the test did not
# run.
#
# RB_CARGO replaces `cargo`, for a wrapper that queues builds. RB_KEEP_TEST_DIRS=1
# keeps the private base for debugging. RB_LEAK_CHECK_OUTER=warn turns new
# entries in the outer base into a warning, for a machine where another run
# that predates this check is leaking into the same base.
set -uo pipefail

read -r -a cargo <<<"${RB_CARGO:-cargo}"

outer="${RB_TEST_TMPDIR:-${TMPDIR:-/tmp}}"
mkdir -p "$outer"
outer="$(cd "$outer" && pwd -P)"

count_entries() { find "$1" -mindepth 1 -maxdepth 1 | wc -l; }
list_entries() { find "$1" -mindepth 1 -maxdepth 1 -printf '%f\n' | sort; }

# Bases the outer check watches: the outer base, and /tmp where a test that
# hardcodes it would write.
watched=("$outer")
if [ "$outer" != "/tmp" ] && [ -d /tmp ]; then
    watched+=(/tmp)
fi
# Names this repository's tests make: TestDir (rb-), the scratch roots
# (rbe2e-, rbt-), the old unit test names (rustbucket-, rb_), tempfile (.tmp).
owned_prefix='^(rb[-_]|rbe2e-|rbt-|rustbucket-|\.tmp)'

# Build first with the caller's environment, so the compiler's own temp files
# do not count and a build failure is not read as a leak.
if ! "${cargo[@]}" test --locked --no-run "$@"; then
    echo "leak-check: the build failed" >&2
    exit 1
fi

# Short on purpose: the end-to-end tests bind Unix sockets under it, and a
# socket path holds at most 107 bytes.
private="$(mktemp -d "$outer/lc.XXXXXX")"
# The script's own files live here, made before the snapshot of the outer base.
before_dir="$(mktemp -d)"
trap 'rm -rf "$before_dir"' EXIT
for base in "${watched[@]}"; do
    list_entries "$base" >"$before_dir/${base//\//_}"
done
outer_before="$(count_entries "$outer")"
private_before="$(count_entries "$private")"
echo "leak-check: test base $private (outer base $outer: $outer_before entries)"

# Cargo's [env] with force overrides a TMPDIR the wrapper exported.
force_tmpdir=(--config "env.TMPDIR.value='$private'" --config "env.TMPDIR.force=true")
test_env=(RB_TEST_TMPDIR="$private" RB_LEAK_CHECK_BASE="$private" TMPDIR="$private")

probe_out="$before_dir/probe.out"
env "${test_env[@]}" "${cargo[@]}" test --locked "${force_tmpdir[@]}" -p rb-testing \
    leak_check_probe_sees_the_private_base >"$probe_out" 2>&1
probe_rc=$?
if [ "$probe_rc" -ne 0 ] || ! grep -q 'test result: ok\. 1 passed' "$probe_out"; then
    cat "$probe_out" >&2
    echo "leak-check: FAIL: the probe test did not pass, so the tests may not see the private base $private" >&2
    [ "${RB_KEEP_TEST_DIRS:-}" = "1" ] || rm -rf -- "$private"
    exit 1
fi

env "${test_env[@]}" "${cargo[@]}" test --locked "${force_tmpdir[@]}" "$@"
test_rc=$?

# Processes that name the private base in their command line, environment or
# working directory. The pattern goes in through a file, so the scan's own
# command line does not name it. Only the test run's environment carries the
# private base, so this script does not match.
pattern="$before_dir/pattern"
printf '%s\n' "$private" >"$pattern"
leaked_processes() {
    {
        grep -alF -f "$pattern" /proc/[0-9]*/cmdline /proc/[0-9]*/environ 2>/dev/null
        find /proc -maxdepth 2 -name cwd -lname "$private*" 2>/dev/null
    } | sed -n 's|^/proc/\([0-9]*\)/.*|\1|p' | sort -un | while read -r pid; do
        # A zombie awaits its parent and is not running.
        state="$(awk -F') ' '{print substr($NF, 1, 1)}' "/proc/$pid/stat" 2>/dev/null)"
        if [ -n "$state" ] && [ "$state" != "Z" ]; then
            echo "$pid"
        fi
    done
}

# Give a daemon that is on its way out a moment to finish.
leaked_pids=""
for _ in 1 2 3 4 5 6 7 8 9 10; do
    leaked_pids="$(leaked_processes)"
    [ -z "$leaked_pids" ] && break
    sleep 0.5
done

private_after="$(count_entries "$private")"
outer_after="$(count_entries "$outer")"
# The private base itself is one of the outer base's entries.
outer_after_net=$((outer_after - 1))
failed=0

echo "leak-check: private base entries: before $private_before, after $private_after"
echo "leak-check: outer base entries: before $outer_before, after $outer_after_net (not counting the private base)"

if [ "$private_after" -ne 0 ]; then
    echo "leak-check: FAIL: the tests left $private_after entries in the test base:" >&2
    list_entries "$private" | head -50 >&2
    # The names alone do not say which test left them. A per-process parent
    # carries an owner marker (pid and start time), and its contents name
    # the scratch roots and files the test made: print both.
    for entry in $(list_entries "$private" | head -10); do
        echo "leak-check: contents of $entry:" >&2
        if [ -f "$private/$entry/.rb-owner" ]; then
            echo "  owner marker: $(cat "$private/$entry/.rb-owner")" >&2
        fi
        find "$private/$entry" -mindepth 1 -maxdepth 4 -printf '  %P (%y)\n' 2>/dev/null | head -40 >&2
    done
    failed=1
fi

if [ -n "$leaked_pids" ]; then
    echo "leak-check: FAIL: processes of the test run are still alive:" >&2
    for pid in $leaked_pids; do
        printf '  %s  %s\n' "$pid" "$(tr '\0' ' ' </proc/"$pid"/cmdline 2>/dev/null | cut -c1-160)" >&2
        kill -KILL "$pid" 2>/dev/null || true
    done
    failed=1
fi

for base in "${watched[@]}"; do
    new_entries="$(list_entries "$base" | grep -vxF -- "${private##*/}" | comm -13 "$before_dir/${base//\//_}" - || true)"
    [ -z "$new_entries" ] && continue
    owned="$(printf '%s\n' "$new_entries" | grep -E "$owned_prefix" || true)"
    others="$(printf '%s\n' "$new_entries" | grep -vE "$owned_prefix" || true)"
    if [ -n "$owned" ]; then
        if [ "${RB_LEAK_CHECK_OUTER:-}" = "warn" ]; then
            echo "leak-check: warning: new entries in $base with this repository's prefixes:" >&2
        else
            echo "leak-check: FAIL: new entries in $base with this repository's prefixes (a test ignores RB_TEST_TMPDIR and TMPDIR, or another run on this machine leaks; RB_LEAK_CHECK_OUTER=warn downgrades this):" >&2
            failed=1
        fi
        printf '%s\n' "$owned" | head -20 >&2
    fi
    if [ -n "$others" ]; then
        echo "leak-check: warning: other new entries in $base (another program may have made them):" >&2
        printf '%s\n' "$others" | head -10 >&2
    fi
done
rm -rf "$before_dir"

if [ "${RB_KEEP_TEST_DIRS:-}" = "1" ]; then
    echo "leak-check: RB_KEEP_TEST_DIRS=1, kept $private"
else
    case "$private" in
        "$outer"/lc.??????) rm -rf -- "$private" ;;
    esac
fi

if [ "$test_rc" -ne 0 ]; then
    echo "leak-check: FAIL: the tests failed (exit $test_rc)" >&2
    exit "$test_rc"
fi
if [ "$failed" -ne 0 ]; then
    exit 1
fi
echo "leak-check: ok, nothing left behind"
