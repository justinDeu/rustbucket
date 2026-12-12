#!/usr/bin/env bash
# test-lint: grep-based checks for test smells that clippy cannot express.
#
#   test-lint.sh            check every rule against scripts/test-lint.baseline
#   test-lint.sh --list     print every hit, `rule file:line: text`, exit 0
#   test-lint.sh --update   rewrite the baseline from the current counts, and
#                           refuse when a rule's total across all files rose
#                           (a missing baseline is created without that check)
#
# It is a ratchet, kept per file and per rule. The baseline holds one line
# `path rule count` for every file that has hits. A count above its baseline
# fails the check and lists that file's hits. A count below it prints a notice
# and still passes, so a concurrent MR that fixes a site cannot break main.
# Run `scripts/test-lint.sh --update` to lower the baseline and commit it.
#
# A file that moves or splits shows up as a new path with hits. `--update`
# accepts a per-file rise when that rule's total over all files does not rise
# against the tree at the merge base with origin/main (TEST_LINT_BASE names
# another commit). So a move or a split needs only `--update`, and only a fall
# made on this branch can fund a rise. The baseline is not the reference: it
# can carry headroom from an MR that fixed sites without `--update`. A net
# rise is refused. A per-file rise needs an exact updated baseline across
# that rule, with no net rise against the merge base. With no merge
# base (no origin/main ref, a shallow clone) the baseline is the reference and
# that headroom is open. CI fetches full history for this reason. (The check
# cannot tell a move from "fixed one site here, added one there" in a
# different file. Review the baseline diff.)
#
# A site that is right for good carries a marker on its line or on the
# comment line above it:
#
#     // test-lint: allow(<rule>): <reason>
#
# The scan skips that hit and the baseline does not count it. It plays the
# part of clippy's permanent #[expect(.., reason = "..")]. The reason is
# required. A marker with no reason, an unknown rule, or no hit left to skip
# is an error that --update does not accept.
#
# Rules:
#
#   pgrep          a test shells out to pgrep. Ask the supervisor for the pid
#                  or wait on the process handle.
#   mode-0o0-0o4   a test fakes a fault with from_mode(0o0..) or
#                  from_mode(0o4..). Root reads past those modes. Inject the
#                  failure instead.
#   elapsed-lt     an `elapsed() <` check in a test. A wall-clock budget flakes
#                  on a busy machine. Wait on a signal. A comparison with
#                  HANG_LIMIT on the same line is not counted: that is a
#                  backstop that turns a hang into a failure, not a budget.
#                  (A line break between `elapsed() <` and HANG_LIMIT hides it
#                  from the exclusion. Put it on one line or use a marker.)
#   probe-return   a test probes the environment or a host tool, then returns
#                  early, so it passes without running. A missing tool fails
#                  the test loudly. Flagged: a bare `return;` that (a) is the
#                  first statement of an `if` or `let .. else` block whose
#                  condition reads `env::var`/`env::var_os`, calls `which(`, or
#                  calls a fn whose name has `supported`, `available` or
#                  `installed`; or (b) follows within 4 lines a skip notice
#                  (`skipped:`, `skipping:`, `eprintln!(..skip..)`) or a call
#                  of `git_available(`, `which(` or `*_available()`.
#                  Limit: grep sees names, not meaning. A probe behind a
#                  helper with another name, a skip by `match`/`?`/`return
#                  Ok(())`, a probe plus other statements before the `return;`
#                  (an `if BLESS { write; return; }` is not a skip) and a
#                  `return;` more than one block away from the probe are not
#                  flagged. Review a test that probes the host by eye.
#   instant-now    std::time::Instant::now in a test. Take the time as a
#                  parameter, or use tokio::time::Instant under start_paused.
#   systemtime-now std::time::SystemTime::now in a test. Take the time as a
#                  parameter.
#   thread-sleep   std::thread::sleep in a test. Wait on a signal. (Clippy also
#                  bans it everywhere, with `ratchet:` allows. This counts the
#                  test sites per file.)
#   tokio-sleep    tokio::time::sleep in a test. Wait on a signal, or advance a
#                  paused clock.
#   ignore         #[ignore] in a crate's src/ or tests/. An ignored test is a
#                  dead test. A profiling harness that must stay is recorded in
#                  the baseline and runs only on request.
#
# Test code is a file under a tests/ directory, a tests.rs, *_tests.rs or
# *_proptests.rs file, a file of the two testing crates, and everything after
# a `#[cfg(test)]`-style attribute that opens an inline `mod x {`, up to the
# line that closes it at the mod line's indent (rustfmt layout). Code after the
# mod is production code again. A `tokio::time::sleep` inside a fn that carries
# `#[tokio::test(start_paused = true)]` is not counted: the clock is paused
# there. `#[cfg(test)] mod x;` (out of line)
# does not make its parent a test file. `cfg(all(test, ..))` and `cfg(any(.., test, ..))` count,
# `cfg(not(test))` does not. Untracked files are checked too, so a new file is
# covered before it is staged.
set -euo pipefail

root=$(git rev-parse --show-toplevel)
cd "$root"
baseline="$root/scripts/test-lint.baseline"

mode=check
case "${1:-}" in
  "") ;;
  --list) mode=list ;;
  --update) mode=update ;;
  -h | --help)
    sed -n '2,/^set -/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
    exit 0
    ;;
  *)
    echo "usage: $0 [--list|--update]" >&2
    exit 2
    ;;
esac

# Prints `rule<TAB>file<TAB>line<TAB>text` for every hit in every Rust file.
# With a directory argument, scans the Rust files under it (an extracted tree)
# instead of the working tree.
scan() {
  local dir=${1:-.}
  {
    if [ "$dir" = . ]; then
      git ls-files -z --cached --others --exclude-standard -- 'crates/*.rs' |
        while IFS= read -r -d '' f; do
          [ -f "$f" ] && printf '%s\0' "$f"
        done
    else
      (cd "$dir" && find crates -name '*.rs' -type f -print0 2>/dev/null)
    fi
  } | (cd "$dir" && xargs -0 awk '
    function emit(rule, i) {
      if (rule !~ /^!/ && is_allowed(rule, i)) return
      print rule "\t" file "\t" i "\t" text[i]
    }

    # A marker covers a hit on its own line, or on the line below a comment line.
    # A probe-return hit is also covered by a marker at the `if` or `let` that
    # opens its block.
    function is_allowed(rule, i) {
      if (rule == "probe-return" && pb_start && pb_start != i && is_allowed1(rule, pb_start)) return 1
      return is_allowed1(rule, i)
    }
    function is_allowed1(rule, i) {
      if (allow[i] == rule) { used[i] = 1; return 1 }
      if (i > 1 && allow[i - 1] == rule && allowline[i - 1]) { used[i - 1] = 1; return 1 }
      return 0
    }

    # True when line i, a bare `return;`, is the first statement of an `if` or
    # `let .. else` block whose condition probes the host.
    function probe_block(i,   j, k, cond) {
      j = i - 1
      while (j >= 1 && (text[j] ~ /^[ \t]*$/ || text[j] ~ /^[ \t]*\/\// || text[j] ~ /^[ \t]*e?print(ln)?!\(.*\);[ \t]*$/)) j--
      if (j < 1 || text[j] !~ /\{[ \t]*$/) return 0
      if (text[j] ~ /^[ \t]*\}/ && text[j] !~ /^[ \t]*\}[ \t]*else[ \t]+if[ \t]/) return 0
      cond = text[j]
      k = j
      while (cond !~ /(^|[^[:alnum:]_])if[ \t]/ && cond !~ /let[ \t].*[ \t]else[ \t]*\{/ && k > 1 && j - k < 4) {
        k--
        if (text[k] !~ /^[ \t]*\/\//) cond = text[k] " " cond
      }
      if (cond !~ /(^|[^[:alnum:]_])if[ \t]/ && cond !~ /let[ \t].*[ \t]else[ \t]*\{/) return 0
      pb_start = k
      return cond ~ /env::var(_os)?\(|(^|[^[:alnum:]_])which\(|[A-Za-z0-9_]*(supported|available|installed)[A-Za-z0-9_]*\(/
    }

    function flush(   i, t, j, hit, std_instant_only) {
      if (file == "") return
      std_instant_only = !(has_tokio_instant && !has_std_instant)
      for (i = 1; i <= n; i++) {
        t = text[i]
        if (bad[i] != "") emit(bad[i], i)
        if (file ~ /^crates\/[^\/]+\/(src|tests)\// && t ~ /^[ \t]*#\[ignore/) emit("ignore", i)
        if (!intest[i] || t ~ /^[ \t]*\/\//) continue
        if (t ~ /(^|[^[:alnum:]_])pgrep([^[:alnum:]_]|$)/) emit("pgrep", i)
        if (t ~ /from_mode\(0o(0|4)/) emit("mode-0o0-0o4", i)
        if (t ~ /elapsed\(\)[ \t]*</ && t !~ /elapsed\(\)[ \t]*<[ \t]*(rb_testing::)?HANG_LIMIT([^[:alnum:]_]|$)/) emit("elapsed-lt", i)
        if (t ~ /(^|[^[:alnum:]_:])Instant::now\(/ && std_instant_only) emit("instant-now", i)
        else if (t ~ /std::time::Instant::now\(/) emit("instant-now", i)
        if (t ~ /SystemTime::now\(/) emit("systemtime-now", i)
        if (t ~ /thread::sleep\(/ || (std_sleep_import && t ~ /(^|[^[:alnum:]_:.])sleep\(/)) emit("thread-sleep", i)
        if (!ispaused[i] && (t ~ /tokio::time::sleep\(/ || t ~ /[^[:alnum:]_]time::sleep\(/ || (tokio_sleep_import && t ~ /(^|[^[:alnum:]_:.])sleep\(/))) emit("tokio-sleep", i)
        if (t ~ /^[ \t]*return;[ \t]*$/) {
          hit = 0
          for (j = i - 1; j >= 1 && j >= i - 4; j--)
            if (text[j] ~ /skipped:|skipping:|eprintln!\(.*skip|git_available\(|which\(|_available\(\)|var_os\(.*\)\.is_none\(\)|env::var\(.*\)\.is_err\(\)/) hit = 1
          pb_start = 0
          if (probe_block(i)) hit = 1
          else pb_start = 0
          if (hit) emit("probe-return", i)
        }
      }
      for (i = 1; i <= n; i++)
        if (allow[i] != "" && !used[i]) emit("!marker-unused", i)
    }

    BEGIN {
      rules = " pgrep mode-0o0-0o4 elapsed-lt probe-return instant-now systemtime-now thread-sleep tokio-sleep ignore "
    }

    FNR == 1 {
      flush()
      file = FILENAME
      n = 0
      in_test = (file ~ /(^|\/)tests\// || file ~ /(^|\/)tests\.rs$/ ||
                 file ~ /_tests\.rs$/ || file ~ /_proptests\.rs$/ ||
                 file ~ /^crates\/rb-testing\// || file ~ /^crates\/rb-engine-testing\//)
      pending = 0; inline = 0; paused = 0; pend_paused = 0
      has_tokio_instant = 0; has_std_instant = 0
      std_sleep_import = 0; tokio_sleep_import = 0
    }
    {
      n++
      text[n] = $0
      allow[n] = ""; allowline[n] = 0; used[n] = 0; bad[n] = ""
      if (match($0, /\/\/[ \t]*test-lint:[ \t]*allow\(/)) {
        rest = substr($0, RSTART + RLENGTH)
        mrule = rest
        sub(/\).*/, "", mrule)
        after = rest
        if (!sub(/^[^)]*\)/, "", after)) after = ""
        if (index(rules, " " mrule " ") == 0) bad[n] = "!marker-rule"
        else if (after !~ /^[ \t]*:[ \t]*[^ \t]/) bad[n] = "!marker-reason"
        else { allow[n] = mrule; allowline[n] = ($0 ~ /^[ \t]*\/\//) }
      }
      if (!in_test) {
        if (pending) {
          if ($0 ~ /^[ \t]*(pub(\([^)]*\))?[ \t]+)?mod[ \t]+[A-Za-z0-9_]+[ \t]*\{/) { in_test = 1; inline = 1; pending = 0; mod_line = n; match($0, /^[ \t]*/); mod_indent = RLENGTH; mod_pad = substr($0, 1, mod_indent) }
          else if ($0 ~ /^[ \t]*#\[/ || $0 ~ /^[ \t]*$/ || $0 ~ /^[ \t]*\/\//) { }
          else pending = 0
        } else if ($0 ~ /^[ \t]*#\[cfg\(/ && $0 ~ /[(, ]test[,)]/ && $0 !~ /not\(/) {
          pending = 1
        }
      }
      intest[n] = in_test
      if (inline) {
        # rustfmt puts the closing brace of the mod at the indent of the mod line.
        if (n == mod_line) { if ($0 ~ /\}[ \t]*$/) { in_test = 0; inline = 0 } }
        else if (substr($0, 1, mod_indent) == mod_pad && substr($0, mod_indent + 1) ~ /^\}[ \t]*$/) { in_test = 0; inline = 0 }
      }
      if ($0 ~ /^[ \t]*#\[tokio::test\(.*start_paused[ \t]*=[ \t]*true/) pend_paused = 1
      else if ($0 ~ /^[ \t]*#\[(tokio::)?test/) pend_paused = 0
      if ($0 ~ /(^|[ \t])fn[ \t]+[A-Za-z_]/) { paused = pend_paused; pend_paused = 0 }
      ispaused[n] = paused
      if ($0 ~ /tokio::time::Instant/ || ($0 ~ /use tokio::time::/ && $0 ~ /Instant/)) has_tokio_instant = 1
      if ($0 ~ /std::time::(Instant|\{[^}]*Instant)/) has_std_instant = 1
      if ($0 ~ /^[ \t]*use .*std::thread/ && $0 ~ /[^[:alnum:]_]sleep/) std_sleep_import = 1
      if ($0 ~ /^[ \t]*use .*tokio::time/ && $0 ~ /[^[:alnum:]_]sleep/) tokio_sleep_import = 1
    }
    END { flush() }')
}

all=$(scan)
# Rules that start with `!` are marker errors, never counted or baselined.
errors=$(printf '%s\n' "$all" | awk -F'\t' 'NF >= 3 && $1 ~ /^!/')
hits=$(printf '%s\n' "$all" | awk -F'\t' 'NF >= 3 && $1 !~ /^!/')

# Counts per `file<TAB>rule`, sorted, from a hit list on stdin.
counts() {
  awk -F'\t' 'NF >= 3 { c[$2 "\t" $1]++ } END { for (k in c) print k "\t" c[k] }' | LC_ALL=C sort
}
current=$(printf '%s\n' "$hits" | counts)

report_errors() {
  printf '%s\n' "$errors" | awk -F'\t' '
    $1 == "!marker-reason" { m = "allow marker has no reason. Write // test-lint: allow(<rule>): <reason>" }
    $1 == "!marker-rule"   { m = "allow marker names an unknown rule" }
    $1 == "!marker-unused" { m = "allow marker covers no hit. Delete it" }
    { print "test-lint: " $2 ":" $3 ": " m ": " $4 }' >&2
}

if [ "$mode" = list ]; then
  printf '%s\n' "$hits" | awk -F'\t' 'NF >= 3 { print $1 " " $2 ":" $3 ": " $4 }' | LC_ALL=C sort
  [ -z "$errors" ] || report_errors
  exit 0
fi

# A bad marker fails every mode. --update does not accept it either.
if [ -n "$errors" ]; then
  report_errors
  exit 1
fi

# The baseline as `file<TAB>rule<TAB>count`.
base=""
if [ -f "$baseline" ]; then
  base=$(awk '!/^(#|<<<<<<<|=======|>>>>>>>|\|\|\|\|\|\|\|)/ && NF == 3 { print $1 "\t" $2 "\t" $3 }' "$baseline" | LC_ALL=C sort)
fi

# The reference a rise is measured against. A baseline can carry headroom: an
# MR that fixed a site without running --update leaves a count above what the
# tree has. If that headroom could fund a rise, a new smell would pass as a
# move. So the counts of the tree at the merge base with origin/main (override
# with TEST_LINT_BASE) bound every file, and only a fall made on this branch
# can fund a move. Without a merge base (no origin/main ref, a shallow clone)
# the baseline is the reference.
ref=""
ref_from=baseline
merge_base=$(git merge-base HEAD "${TEST_LINT_BASE:-origin/main}" 2>/dev/null || true)
if [ -n "$merge_base" ]; then
  tree=$(mktemp -d "${TMPDIR:-/tmp}/test-lint-base.XXXXXX")
  trap 'rm -rf "$tree"' EXIT
  if git archive "$merge_base" -- crates 2>/dev/null | tar -x -C "$tree" 2>/dev/null; then
    ref=$(scan "$tree" | awk -F'\t' 'NF >= 3 && $1 !~ /^!/' | counts)
    ref_from="merge base ${merge_base:0:8}"
  fi
fi
if [ "$ref_from" = baseline ] && [ -n "${CI:-}" ]; then
  echo "test-lint: no merge base with ${TEST_LINT_BASE:-origin/main} in CI, so headroom in the baseline could hide a new hit. Fetch the target branch first." >&2
  exit 1
fi
[ "$ref_from" != baseline ] || ref=$base

# Each row holds file, rule, baseline, reference, current and whether
# the entire rule matches a funded move. Checking both ends prevents
# stale baseline headroom from paying for an additional hit.
joined=$(
  {
    printf '%s\n' "$base" | awk -F'\t' 'NF == 3 { print "B\t" $0 }'
    printf '%s\n' "$ref" | awk -F'\t' 'NF == 3 { print "R\t" $0 }'
    printf '%s\n' "$current" | awk -F'\t' 'NF == 3 { print "C\t" $0 }'
  } | awk -F'\t' '
    { k = $2 "\t" $3; rule[k] = $3 }
    $1 == "B" { b[k] = $4 }
    $1 == "R" { r[k] = $4; before[$3] += $4 }
    $1 == "C" { c[k] = $4; after[$3] += $4 }
    END {
      for (k in rule) if (b[k]+0 != c[k]+0) stale[rule[k]] = 1
      for (k in rule) {
        name = rule[k]
        funded = !stale[name] && after[name]+0 <= before[name]+0
        print k "\t" b[k]+0 "\t" r[k]+0 "\t" c[k]+0 "\t" funded
      }
    }' | LC_ALL=C sort
)

rose=0
fell=0
while IFS=$'\t' read -r file rule b r c funded; do
  [ -n "$file" ] || continue
  limit=$b
  if [ "$funded" != 1 ] && [ "$r" -lt "$limit" ]; then limit=$r; fi
  if [ "$c" -gt "$limit" ]; then
    rose=1
    if [ "$limit" -lt "$b" ]; then
      printf 'test-lint: %s in %s rose from %s to %s (the baseline allows %s, %s has %s):\n' "$rule" "$file" "$limit" "$c" "$b" "$ref_from" "$r" >&2
    else
      printf 'test-lint: %s in %s rose from %s to %s:\n' "$rule" "$file" "$limit" "$c" >&2
    fi
    printf '%s\n' "$hits" | awk -F'\t' -v f="$file" -v r="$rule" '$1 == r && $2 == f { print "  " $2 ":" $3 ": " $4 }' >&2
  fi
  if [ "$c" -lt "$b" ]; then
    fell=1
    printf 'test-lint: %s in %s fell from %s to %s\n' "$rule" "$file" "$b" "$c" >&2
  fi
done <<<"$joined"

# Rules whose total over all files rose against the reference. A per-file rise
# with no net rise is a move or a split.
net_rose=$(
  printf '%s\n' "$joined" | awk -F'\t' '
    NF == 6 { b[$2] += $4; c[$2] += $5 }
    END { for (r in c) if (c[r] > b[r]) print r " (" b[r] " -> " c[r] ")" }' | LC_ALL=C sort
)

if [ "$mode" = update ]; then
  if [ -n "$net_rose" ] && [ -f "$baseline" ]; then
    printf 'test-lint: refusing to raise the baseline. Total rose against the %s for:\n' "$ref_from" >&2
    printf '%s\n' "$net_rose" | sed 's/^/  /' >&2
    echo "test-lint: fix the site, or mark one that is right for good: // test-lint: allow(<rule>): <reason>" >&2
    exit 1
  fi
  if [ "$rose" = 1 ]; then
    echo "test-lint: per-file rises accepted: no rule's total rose against the $ref_from, so these are moves or splits" >&2
  fi
  {
    echo "# path rule count. test-lint.sh tolerates these hits and counts only go down."
    echo "# Regenerate with: scripts/test-lint.sh --update"
    printf '%s\n' "$current" | awk -F'\t' 'NF == 3 { print $1 " " $2 " " $3 }'
  } >"$baseline"
  echo "test-lint: baseline written"
  exit 0
fi

if [ "$rose" = 1 ]; then
  if [ -z "$net_rose" ]; then
    echo "test-lint: no rule's total rose against the $ref_from, so this is a move or a split. Run scripts/test-lint.sh --update" >&2
  else
    echo "test-lint: fix the site, or mark one that is right for good: // test-lint: allow(<rule>): <reason>" >&2
  fi
  exit 1
fi
if [ "$fell" = 1 ]; then
  echo "test-lint: some counts fell. Lower the baseline: scripts/test-lint.sh --update" >&2
fi
echo "test-lint: ok"
