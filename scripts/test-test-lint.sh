#!/usr/bin/env bash
# Tests for scripts/test-lint.sh: the allow marker, --update on a move, the
# net-rise refusal and the probe-return shapes. Each case builds a throwaway
# git repo with fixture Rust files and runs a copy of the script in it.
# Needs git, bash and gawk, like the script.
set -uo pipefail

src=$(cd "$(dirname "$0")" && pwd)/test-lint.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null

fails=0
cases=0
repo=""

# A fresh repo with the script and an empty baseline.
new_repo() {
  repo=$(mktemp -d "$work/repo.XXXXXX")
  git -C "$repo" init -q
  mkdir -p "$repo/scripts" "$repo/crates/a/src"
  cp "$src" "$repo/scripts/test-lint.sh"
  : >"$repo/scripts/test-lint.baseline"
}

# main_commit: commit the tree and point origin/main at it, as a merged MR.
# branch_off: start the MR branch from there.
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
main_commit() {
  git -C "$repo" add -A
  git -C "$repo" commit -q --allow-empty -m "$1"
  git -C "$repo" update-ref refs/remotes/origin/main HEAD
}
branch_off() { git -C "$repo" checkout -q -b feature; }

# fixture <name> <body>: crates/a/src/<name>.rs with the body inside a test mod.
fixture() {
  mkdir -p "$repo/crates/a/src"
  {
    printf '#[cfg(test)]\nmod tests {\n'
    printf '%s\n' "$2"
    printf '}\n'
  } >"$repo/crates/a/src/$1.rs"
  git -C "$repo" add -A
}

lint() {
  # A fixture repo is not CI: without its own origin/main it measures
  # against the baseline, which CI itself refuses to do.
  (cd "$repo" && env -u CI bash scripts/test-lint.sh "$@") >"$work/out" 2>&1
  rc=$?
}

# expect <name> <want-rc> [grep pattern in output]
expect() {
  cases=$((cases + 1))
  if [ "$rc" != "$2" ]; then
    echo "FAIL $1: exit $rc, want $2"
    sed 's/^/    /' "$work/out"
    fails=$((fails + 1))
  elif [ -n "${3:-}" ] && ! grep -q -- "$3" "$work/out"; then
    echo "FAIL $1: output lacks '$3'"
    sed 's/^/    /' "$work/out"
    fails=$((fails + 1))
  else
    echo "ok   $1"
  fi
}

sleep_fn='    #[test]
    fn t() {
        std::thread::sleep(d);
    }'

# --- ratchet basics
new_repo
fixture clean '    #[test]
    fn t() {}'
lint
expect "clean tree passes" 0 "test-lint: ok"

new_repo
fixture a "$sleep_fn"
lint
expect "a new hit fails" 1 "thread-sleep in crates/a/src/a.rs rose from 0 to 1"
lint --update
expect "--update refuses to add a hit to an existing baseline" 1 "refusing to raise"

# --- allow marker
new_repo
fixture a '    #[test]
    fn t() {
        std::thread::sleep(d); // test-lint: allow(thread-sleep): a real delay under test
    }'
lint
expect "marker on the same line skips the hit" 0 "test-lint: ok"

new_repo
fixture a '    #[test]
    fn t() {
        // test-lint: allow(thread-sleep): a real delay under test
        std::thread::sleep(d);
    }'
lint
expect "marker on the line above skips the hit" 0 "test-lint: ok"

new_repo
fixture a '    #[test]
    fn t() {
        // test-lint: allow(thread-sleep)
        std::thread::sleep(d);
    }'
lint
expect "marker without a reason is an error" 1 "has no reason"
lint --update
expect "--update does not accept a marker without a reason" 1 "has no reason"

new_repo
fixture a '    #[test]
    fn t() {
        // test-lint: allow(thread-sleep):
        std::thread::sleep(d);
    }'
lint
expect "marker with an empty reason is an error" 1 "has no reason"

new_repo
fixture a '    #[test]
    fn t() {
        // test-lint: allow(no-such-rule): because
        std::thread::sleep(d);
    }'
lint
expect "marker with an unknown rule is an error" 1 "unknown rule"

new_repo
fixture a '    #[test]
    fn t() {
        // test-lint: allow(thread-sleep): because
        let x = 1;
    }'
lint
expect "marker with no hit left is an error" 1 "covers no hit"

new_repo
fixture a '    #[test]
    fn t() {
        // test-lint: allow(pgrep): because
        std::thread::sleep(d);
    }'
lint
expect "marker for another rule does not skip the hit" 1 "covers no hit"

# --- moves, net rises and falls
new_repo
fixture a "$sleep_fn"
rm "$repo/scripts/test-lint.baseline"
lint --update
expect "--update creates a missing baseline" 0 "baseline written"
grep -q 'crates/a/src/a.rs thread-sleep 1' "$repo/scripts/test-lint.baseline" ||
  { echo "FAIL baseline lacks a.rs"; fails=$((fails + 1)); }
git -C "$repo" mv crates/a/src/a.rs crates/a/src/b.rs
lint
expect "a moved file fails the check" 1 "this is a move or a split"
lint --update
expect "--update accepts a move" 0 "moves or splits"
grep -q 'crates/a/src/b.rs thread-sleep 1' "$repo/scripts/test-lint.baseline" &&
  ! grep -q 'a.rs' "$repo/scripts/test-lint.baseline" ||
  { echo "FAIL baseline did not follow the move"; fails=$((fails + 1)); }
lint
expect "check passes after the move" 0 "test-lint: ok"

fixture c "$sleep_fn"
lint --update
expect "--update refuses a net rise" 1 "refusing to raise"
grep -q 'thread-sleep (1 -> 2)' "$work/out" ||
  { echo "FAIL refusal does not name the rule totals"; cat "$work/out"; fails=$((fails + 1)); }

# a split: one file with two hits becomes two files with one each
new_repo
fixture a '    #[test]
    fn t() {
        std::thread::sleep(d);
        std::thread::sleep(d);
    }'
rm "$repo/scripts/test-lint.baseline"
lint --update
git -C "$repo" rm -q -f crates/a/src/a.rs
fixture b "$sleep_fn"
fixture c "$sleep_fn"
lint --update
expect "--update accepts a split" 0 "moves or splits"

# a fall
new_repo
fixture a '    #[test]
    fn t() {
        std::thread::sleep(d);
        std::thread::sleep(d);
    }'
rm "$repo/scripts/test-lint.baseline"
lint --update
fixture a "$sleep_fn"
lint
expect "a fall passes with a notice" 0 "fell from 2 to 1"
lint --update
expect "--update lowers the baseline" 0
grep -q 'thread-sleep 1$' "$repo/scripts/test-lint.baseline" ||
  { echo "FAIL baseline not lowered"; fails=$((fails + 1)); }

# --- rises are measured against the merge base, not the baseline
tok_fn='    #[tokio::test]
    async fn t() {
        tokio::time::sleep(d).await;
    }'
clean_fn='    #[test]
    fn t() {}'

# MR1 fixed old.rs without --update. MR2 adds a sleep in new.rs. The headroom
# in the baseline must not pass it as a move.
new_repo
fixture old "$tok_fn"
rm "$repo/scripts/test-lint.baseline"
lint --update
main_commit "baseline with old.rs"
fixture old "$clean_fn"
main_commit "MR1 fixes old.rs and leaves the baseline"
branch_off
fixture new "$tok_fn"
lint
expect "headroom from another MR does not pass a new hit as a move" 1 "rose from 0 to 1"
! grep -q 'move or a split' "$work/out" ||
  { echo "FAIL the check calls a real rise a move"; cat "$work/out"; fails=$((fails + 1)); }
lint --update
expect "--update refuses a hit that headroom would cover" 1 "refusing to raise"

# Same file: the baseline says 3, the merge base has 1, the branch adds 2.
new_repo
fixture a "$tok_fn"
printf 'crates/a/src/a.rs tokio-sleep 3\n' >"$repo/scripts/test-lint.baseline"
main_commit "baseline with headroom"
branch_off
fixture a '    #[tokio::test]
    async fn t() {
        tokio::time::sleep(d).await;
        tokio::time::sleep(d).await;
        tokio::time::sleep(d).await;
    }'
lint
expect "a file cannot refill headroom up to its old baseline count" 1 "rose from 1 to 3"
lint --update
expect "--update refuses to refill headroom" 1 "refusing to raise"

# A real move on a branch with a merge base.
new_repo
fixture a "$tok_fn"
rm "$repo/scripts/test-lint.baseline"
lint --update
main_commit "main"
branch_off
git -C "$repo" mv crates/a/src/a.rs crates/a/src/b.rs
lint
expect "a move against the merge base is called a move" 1 "this is a move or a split"
lint --update
expect "--update accepts a move against the merge base" 0 "baseline written"
lint
expect "the updated move also passes the normal CI check" 0 "test-lint: ok"
fixture c "$tok_fn"
lint
expect "a second destination cannot reuse the same fall" 1 "rose from 0 to 1"

# Rewriting only the destination or leaving old allowances must fail.
new_repo
fixture a '    #[test]
    fn t() {
        std::thread::sleep(d);
        std::thread::sleep(d);
    }'
rm "$repo/scripts/test-lint.baseline"
lint --update
main_commit "two calls"
branch_off
fixture a "$sleep_fn"
fixture b "$sleep_fn"
printf 'crates/a/src/b.rs thread-sleep 1\n' >>"$repo/scripts/test-lint.baseline"
lint
expect "a split needs an exact baseline for the moved rule" 1 "rose from 0 to 1"
lint --update
expect "update records the split" 0 "baseline written"
lint
expect "the updated split passes CI" 0 "test-lint: ok"
fixture a "$clean_fn"
fixture b "$tok_fn"
lint
expect "a fall in another rule cannot fund a new hit" 1 "tokio-sleep"

# A fall made on the branch funds a rise elsewhere.
new_repo
fixture x "$tok_fn"
fixture y "$clean_fn"
rm "$repo/scripts/test-lint.baseline"
lint --update
main_commit "main"
branch_off
fixture x "$clean_fn"
fixture y "$tok_fn"
lint --update
expect "a fall on the branch funds a rise elsewhere" 0 "baseline written"
lint
expect "the updated funded move passes CI" 0 "test-lint: ok"

# --- elapsed-lt: a HANG_LIMIT backstop is not a budget
new_repo
fixture a '    #[test]
    fn t() {
        while started.elapsed() < rb_testing::HANG_LIMIT {}
        assert!(began.elapsed() < rb_testing::HANG_LIMIT, "never stopped");
    }'
lint
expect "an elapsed() < HANG_LIMIT backstop is not counted" 0 "test-lint: ok"
new_repo
fixture a '    #[test]
    fn t() {
        assert!(began.elapsed() < Duration::from_millis(50));
    }'
lint
expect "an elapsed() < budget is counted" 1 "elapsed-lt in crates/a/src/a.rs rose from 0 to 1"
new_repo
fixture a '    #[test]
    fn t() {
        assert!(began.elapsed() < Duration::from_millis(50)); // not a HANG_LIMIT
    }'
lint
expect "HANG_LIMIT elsewhere on the line does not hide a budget" 1 "elapsed-lt in crates/a/src/a.rs rose from 0 to 1"

# --- probe-return
probe() { # probe <name> <want-hit 0|1> <body>
  new_repo
  fixture p "$3"
  lint --list
  cases=$((cases + 1))
  if [ "$2" = 1 ] && ! grep -q '^probe-return ' "$work/out"; then
    echo "FAIL probe-return $1: not flagged"
    sed 's/^/    /' "$work/out"
    fails=$((fails + 1))
  elif [ "$2" = 0 ] && grep -q '^probe-return ' "$work/out"; then
    echo "FAIL probe-return $1: flagged"
    sed 's/^/    /' "$work/out"
    fails=$((fails + 1))
  else
    echo "ok   probe-return $1"
  fi
}

probe "supported() probe" 1 '    #[tokio::test]
    async fn t() {
        if !snapshots.worktrees_supported().await {
            return;
        }
    }'
probe "env var_os is_some" 1 '    #[test]
    fn t() {
        if std::env::var_os("X").is_some() {
            return;
        }
    }'
probe "multi-line env condition" 1 '    #[test]
    fn t() {
        if std::env::var_os("X").is_some()
            || std::env::var_os("Y").is_some()
        {
            return;
        }
    }'
probe "let-else on an env read" 1 '    #[test]
    fn t() {
        let Some(base) = std::env::var_os("X") else {
            return;
        };
    }'
probe "which() probe after a skip notice" 1 '    #[test]
    fn t() {
        if which("git").is_none() {
            eprintln!("no git");
            return;
        }
    }'
probe "git_available helper" 1 '    #[test]
    fn t() {
        if !git_available() {
            return;
        }
    }'
probe "skip notice" 1 '    #[test]
    fn t() {
        eprintln!("skipped: no tool");
        return;
    }'
probe "bless block writes first" 0 '    #[test]
    fn t() {
        if std::env::var_os("BLESS").is_some() {
            write(path);
            return;
        }
    }'
probe "plain early return" 0 '    #[test]
    fn t() {
        if items.is_empty() {
            return;
        }
    }'
probe "return after a path.exists check" 0 '    #[test]
    fn t() {
        if path.exists() {
            return;
        }
    }'
probe "marker above the if skips" 0 '    #[test]
    fn t() {
        // test-lint: allow(probe-return): only meaningful under the harness
        if std::env::var_os("X").is_none() {
            return;
        }
    }'

echo "$((cases - fails)) of $cases cases passed"
[ "$fails" = 0 ]
