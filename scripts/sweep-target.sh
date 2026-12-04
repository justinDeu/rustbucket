#!/usr/bin/env bash
# Sweep stale build output out of a cargo target directory.
#
# Cargo never collects target/. Every toolchain bump, profile change, feature
# change and dependency update leaves the previous generation of artifacts
# behind, and rustc keeps one incremental cache per crate and build
# configuration forever. This removes what has not been used for DAYS days:
#
#   1. Incremental caches whose directory rustc has not written for DAYS
#      days. cargo-sweep never touches these.
#   2. Units (their fingerprint, deps/ files and build/ directory) that no
#      cargo invocation has read for DAYS days. Uses `cargo sweep --time`
#      when cargo-sweep is installed, and applies the same rule here when it
#      is not. Cargo reads the fingerprint of every unit in the build graph
#      on every invocation, so the fingerprint's access time is the unit's
#      last use.
#   3. Binaries and rlibs left at the top of a profile directory after the
#      unit they were hard-linked from is gone.
#
# Everything removed is a cache, and whole units go at once, so cargo
# rebuilds whatever it still needs. Run it from the repository root.
#
# Usage: sweep-target.sh [--days N] [--dry-run] [--target-dir DIR]

set -euo pipefail

days=14
dry_run=0
target_dir=""

usage() {
    sed -n '2,/^$/{s/^# \{0,1\}//;p}' "$0"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --days)
            days="${2:-}"
            shift 2
            ;;
        --dry-run)
            dry_run=1
            shift
            ;;
        --target-dir)
            target_dir="${2:-}"
            shift 2
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            echo "sweep-target: unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

case "$days" in
    '' | *[!0-9]*)
        echo "sweep-target: --days takes a whole number" >&2
        exit 2
        ;;
esac
mins=$((days * 1440))

if [ -z "$target_dir" ]; then
    # Ask cargo, so CARGO_TARGET_DIR and build.target-dir are honored.
    target_dir="$(cargo metadata --format-version 1 --no-deps |
        grep -o '"target_directory":"[^"]*"' | cut -d'"' -f4)"
fi
if [ ! -d "$target_dir" ]; then
    echo "no target directory at ${target_dir:-<unknown>}"
    exit 0
fi
target_dir="$(cd "$target_dir" && pwd -P)"
# Cargo writes both files at the top of every target directory it uses.
# Refuse anything else, so a wrong path is never swept.
if [ ! -f "$target_dir/CACHEDIR.TAG" ] && [ ! -f "$target_dir/.rustc_info.json" ]; then
    echo "sweep-target: $target_dir is not a cargo target directory" >&2
    exit 1
fi

size_kb() {
    du -sk "$1" 2>/dev/null | cut -f1
}

human() {
    awk -v kb="$1" 'BEGIN {
        if (kb >= 1048576) printf "%.1fG", kb / 1048576
        else if (kb >= 1024) printf "%.0fM", kb / 1024
        else printf "%dK", kb
    }'
}

# Removes the NUL-separated paths on stdin and prints "<count> <kb>".
remove_listed() {
    local count=0 kb=0 path size
    while IFS= read -r -d '' path; do
        size="$(size_kb "$path")"
        kb=$((kb + ${size:-0}))
        count=$((count + 1))
        if [ "$dry_run" -eq 0 ]; then
            rm -rf -- "$path"
        fi
    done
    echo "$count $kb"
}

report() {
    local what="$1" count="$2" kb="$3" verb="removed"
    if [ "$dry_run" -eq 1 ]; then
        verb="would remove"
    fi
    if [ "$count" -gt 0 ]; then
        echo "  $verb $count $what ($(human "$kb"))"
    fi
}

# Access times are the last-use signal for step 2. A noatime mount never
# updates them, so every unit older than DAYS days would look unused.
atime_tracked() {
    local opts
    opts="$(findmnt -no OPTIONS -T "$target_dir" 2>/dev/null || true)"
    case ",$opts," in
        *,noatime,*) return 1 ;;
    esac
    return 0
}

# Prints, NUL-separated, the units of one profile directory whose
# fingerprint cargo has neither read nor written within the window: the
# fingerprint directory, the deps/ files and the build/ directory.
stale_unit_paths() {
    local profile_dir="$1" scratch sub name
    scratch="$(mktemp -d)"
    find "$profile_dir/.fingerprint" -mindepth 2 -maxdepth 2 \
        \( -amin "-$mins" -o -mmin "-$mins" \) -printf '%h\n' | sort -u >"$scratch/live"
    find "$profile_dir/.fingerprint" -mindepth 1 -maxdepth 1 -type d | sort |
        comm -23 - "$scratch/live" |
        sed -n 's/.*-\([0-9a-f]\{16\}\)$/\1/p' >"$scratch/hashes"
    # Entries are named <name>-<hash>[.<ext>...], the layout cargo-sweep
    # relies on as well.
    for sub in .fingerprint deps build; do
        if [ ! -d "$profile_dir/$sub" ]; then
            continue
        fi
        find "$profile_dir/$sub" -mindepth 1 -maxdepth 1 -printf '%f\n' |
            awk -v hashes="$scratch/hashes" '
                BEGIN { while ((getline h < hashes) > 0) stale[h] = 1 }
                {
                    name = $0
                    sub(/\..*/, "", name)
                    n = split(name, parts, "-")
                    if (n > 1 && (parts[n] in stale)) print $0
                }' |
            while IFS= read -r name; do
                printf '%s\0' "$profile_dir/$sub/$name"
            done
    done
    rm -rf "$scratch"
}

# Cargo hard-links final artifacts out of deps/. One link left means the
# unit behind the file is gone. Prints them, NUL-separated, with their
# dep-info files.
orphaned_artifacts() {
    local path
    find "$1" -maxdepth 1 -type f -links 1 -mmin "+$mins" \
        \( -perm -u+x -o -name '*.rlib' \) -print0 |
        while IFS= read -r -d '' path; do
            printf '%s\0' "$path"
            if [ -f "${path%.rlib}.d" ]; then
                printf '%s\0' "${path%.rlib}.d"
            fi
        done
}

before="$(size_kb "$target_dir")"
echo "sweeping $target_dir (unused for $days days)"

use_cargo_sweep=0
sweep_units=1
if ! atime_tracked; then
    sweep_units=0
    echo "  note: mounted noatime, so last use is not recorded. Skipping the unit sweep."
elif cargo sweep --version >/dev/null 2>&1; then
    use_cargo_sweep=1
fi

profile_dirs=()
while IFS= read -r -d '' dir; do
    profile_dirs+=("$dir")
done < <(find "$target_dir" -maxdepth 3 -type d -name .fingerprint -printf '%h\0' | sort -z)

for profile_dir in "${profile_dirs[@]}"; do
    echo "${profile_dir#"$target_dir"/}:"

    if [ -d "$profile_dir/incremental" ]; then
        read -r count kb < <(find "$profile_dir/incremental" -mindepth 1 -maxdepth 1 \
            -type d -mmin "+$mins" -print0 | remove_listed)
        report "incremental caches" "$count" "$kb"
    fi

    if [ "$sweep_units" -eq 1 ] && [ "$use_cargo_sweep" -eq 0 ]; then
        read -r count kb < <(stale_unit_paths "$profile_dir" | remove_listed)
        report "files of unused units" "$count" "$kb"
    fi
done

if [ "$use_cargo_sweep" -eq 1 ]; then
    sweep_args=(--time "$days")
    if [ "$dry_run" -eq 1 ]; then
        sweep_args+=(--dry-run)
    fi
    CARGO_TARGET_DIR="$target_dir" cargo sweep "${sweep_args[@]}"
fi

for profile_dir in "${profile_dirs[@]}"; do
    read -r count kb < <(orphaned_artifacts "$profile_dir" | remove_listed)
    if [ "$count" -gt 0 ]; then
        echo "${profile_dir#"$target_dir"/}:"
        report "orphaned artifacts" "$count" "$kb"
    fi
done

after="$(size_kb "$target_dir")"
if [ "$dry_run" -eq 1 ]; then
    echo "dry run: $(human "$before") now, nothing removed"
else
    echo "$(human "$before") -> $(human "$after")"
fi
