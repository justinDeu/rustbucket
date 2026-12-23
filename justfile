# rustbucket dev workflow
#
# Defaults to a per-worktree directory under /tmp so parallel worktrees
# do not share a daemon. Set RUSTBUCKET_DATA_DIR to override it.
#
# Build recipes run cargo through scripts/cargo, which queues for one of a
# few machine-wide build slots and puts the run's temp files under a
# per-run directory (see AGENTS.md, Test Temp Directories). RB_CARGO
# replaces it (RB_CARGO=cargo skips the queue and the per-run temp
# directory). Recipes that run rustbucket use plain cargo, so a running TUI or
# daemon never holds a slot. RUSTBUCKET_INSTALL_DIR replaces
# ~/.local/bin as the install destination.

set positional-arguments

cargo := env("RB_CARGO", justfile_directory() + "/scripts/cargo")
dev_data_key := shell('printf "%s" "$1" | sha256sum | cut -c1-16', justfile_directory())
dev_data_dir_default := "/tmp/rustbucket-dev/" + dev_data_key
dev_data_dir := env("RUSTBUCKET_DATA_DIR", dev_data_dir_default)
dev_bin_dir := env("RUSTBUCKET_INSTALL_DIR", env("HOME") + "/.local/bin")

# Prints the target directory cargo uses here. Asking cargo honors
# CARGO_TARGET_DIR and build.target-dir, which a hard-coded target/ does not.
target_dir_cmd := '''cargo metadata --format-version 1 --no-deps | grep -o '"target_directory":"[^"]*"' | cut -d'"' -f4'''

# ── build ──────────────────────────────────────────────────────

# build debug (default)
build *args="":
    {{cargo}} build {{args}}

# build release
build-release *args="":
    {{cargo}} build --release {{args}}

# clippy on every target, warnings denied. Cargo args go in ARGS; extra lint
# flags (e.g. -A clippy::foo) go in RB_CLIPPY_LINTS.
clippy *args="":
    {{cargo}} clippy --all-targets {{args}} -- -D warnings ${RB_CLIPPY_LINTS:-}

# write the LuaCATS stubs for rb.* to target/lua-types, for lua-language-server (see .luarc.json)
types *args="":
    mkdir -p target/lua-types
    cargo run --bin rustbucket {{args}} -- types --out target/lua-types

# ── run ────────────────────────────────────────────────────────

# start the daemon (debug)
daemon *args="":
    RUSTBUCKET_DATA_DIR="{{dev_data_dir}}" cargo run --bin rustbucket {{args}} -- server

# launch the TUI, debug profile (starts daemon if needed)
run *args="":
    RUSTBUCKET_DATA_DIR="{{dev_data_dir}}" cargo run --bin rustbucket {{args}}

# launch the TUI, release profile
run-release *args="":
    RUSTBUCKET_DATA_DIR="{{dev_data_dir}}" cargo run --bin rustbucket --release {{args}}

# time a release TUI start, cold and then warm: first frame and first typed key
startup-probe runs="5": build-release
    #!/usr/bin/env bash
    set -euo pipefail
    target_dir="$({{target_dir_cmd}})"
    scripts/startup-probe.sh "$target_dir/release/rustbucket" {{runs}}

# ── daemon lifecycle ───────────────────────────────────────────

# show dev daemon status
status:
    RUSTBUCKET_DATA_DIR="{{dev_data_dir}}" cargo run --bin rustbucket -- server list

# kill the dev daemon
kill:
    RUSTBUCKET_DATA_DIR="{{dev_data_dir}}" cargo run --bin rustbucket -- server kill

# ── test / lint ────────────────────────────────────────────────

# run tests
test *args="":
    {{cargo}} test {{args}}

# check only (no build output)
check *args="":
    {{cargo}} check {{args}}

# run every test in a private temp base, fail if the run leaves a temp entry or a process behind
leak-check *args="":
    RB_CARGO="{{cargo}}" scripts/leak-check.sh {{args}}

# record a scripted UI session under Xvfb (ghostty, kitty, or both)
record-tui *args:
    {{cargo}} build -p rb-harness
    python3 scripts/tui-record.py "$@"

# deterministic script tests; no provider credentials or live daemon
script-tests:
    python3 scripts/test-tui-bench-compare.py
    python3 scripts/test-tui-terminal-bench.py
    python3 scripts/test-tui-record.py
    python3 scripts/test-coding-eval.py
    scripts/test-test-lint.sh

# the test-smell ratchet alone: grep rules clippy cannot express, against scripts/test-lint.baseline
test-lint *args="":
    scripts/test-lint.sh {{args}}

# fmt needs no build slot, so it never goes through RB_CARGO.
# the full gate: test-smell ratchet, script tests, formatting, clippy, every Rust test under the leak check
gate:
    scripts/test-lint.sh
    just script-tests
    cargo fmt --all -- --check
    {{cargo}} clippy --all-targets --locked -- -D warnings
    RB_CARGO="{{cargo}}" scripts/leak-check.sh

# use the repo's git hooks (.githooks): fmt on commit, fmt and clippy on push
hooks:
    git config core.hooksPath .githooks

# ── install ────────────────────────────────────────────────────

# install release build to ~/.local/bin (overwrites existing)
install: (build-release "-p rustbucket") (_install-bins "release")

# install debug build to ~/.local/bin (overwrites existing)
install-debug: (build "-p rustbucket") (_install-bins "debug")

# copy the binary via temp file + rename so a running daemon (ETXTBSY)
# can't fail the install, point the rbk link at it, then offer to
# restart the live daemon
[private]
_install-bins profile:
    #!/usr/bin/env bash
    set -euo pipefail
    target_dir="$({{target_dir_cmd}})"
    src="$target_dir/{{profile}}/rustbucket"
    if [ ! -f "$src" ]; then
        echo "error: $src not found — run 'just build{{ if profile == "release" { "-release" } else { "" } }}' first" >&2
        exit 1
    fi
    mkdir -p "{{dev_bin_dir}}"
    cp "$src" "{{dev_bin_dir}}/rustbucket.tmp.$$"
    mv -f "{{dev_bin_dir}}/rustbucket.tmp.$$" "{{dev_bin_dir}}/rustbucket"
    echo "installed {{dev_bin_dir}}/rustbucket"
    # rbk is the same program under a short name, not a second binary. A
    # relative symlink cannot go stale.
    ln -sfn rustbucket "{{dev_bin_dir}}/rbk"
    echo "installed {{dev_bin_dir}}/rbk -> rustbucket"
    # A daemon started through the rbk symlink has comm "rbk", so both
    # names are matched.
    if pgrep -x 'rustbucket|rbk' >/dev/null; then
        if [ -t 0 ]; then
            read -r -p "a rustbucket daemon is still running the old binary — restart it now? [y/N] " ans
            if [ "${ans:-}" = "y" ] || [ "${ans:-}" = "Y" ]; then
                # server kill refuses (nonzero) when clients are attached or a
                # turn is in flight — don't let that abort the recipe; the
                # install itself already succeeded.
                if "{{dev_bin_dir}}/rustbucket" server kill; then
                    echo "daemon stopped — it restarts on the next rustbucket launch"
                fi
            fi
        else
            echo "note: a rustbucket daemon is still running the old binary — run 'rustbucket server kill' to restart it"
        fi
    fi

# ── build output ───────────────────────────────────────────────

# size report for the target directory, by profile and kind of output
target-size:
    #!/usr/bin/env bash
    set -euo pipefail
    target_dir="$({{target_dir_cmd}})"
    if [ ! -d "$target_dir" ]; then
        echo "no target directory at $target_dir"
        exit 0
    fi
    size() { du -sh "$1" | cut -f1; }
    printf '%6s  %s\n' "$(size "$target_dir")" "$target_dir"
    find "$target_dir" -maxdepth 3 -type d -name .fingerprint -printf '%h\n' | sort |
        while IFS= read -r profile_dir; do
            printf '\n%6s  %s\n' "$(size "$profile_dir")" "${profile_dir#"$target_dir"/}"
            for sub in deps incremental build; do
                if [ -d "$profile_dir/$sub" ]; then
                    printf '  %6s  %s (%d entries)\n' "$(size "$profile_dir/$sub")" "$sub" \
                        "$(find "$profile_dir/$sub" -mindepth 1 -maxdepth 1 | wc -l)"
                fi
            done
            find "$profile_dir" -maxdepth 1 -type f \( -perm -u+x -o -name '*.rlib' \) | sort |
                while IFS= read -r artifact; do
                    printf '  %6s  %s\n' "$(size "$artifact")" "${artifact##*/}"
                done
        done
    printf '\nstale output: just sweep-dry\n'

# remove build output unused for DAYS days: incremental caches, stale units
sweep days="14":
    scripts/sweep-target.sh --days {{days}}

# show what `just sweep` would remove
sweep-dry days="14":
    scripts/sweep-target.sh --days {{days}} --dry-run

# ── clean ──────────────────────────────────────────────────────

# kill dev daemon and remove its data dir
nuke: kill
    rm -rf "{{dev_data_dir}}"

# clean build artifacts
clean:
    {{cargo}} clean
