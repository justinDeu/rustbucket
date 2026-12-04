#!/bin/sh
# Install rustbucket from its release channel:
#
#   curl -fsSL <base>/<channel>/install.sh | sh
#
# It downloads the build for this machine, checks its sha256 against the
# channel's manifest, installs it to ${RUSTBUCKET_INSTALL_DIR:-~/.local/bin}
# with `rbk` beside it, and has the installed binary verify the manifest's
# signature with the key compiled into it and record where updates come
# from. Running it again updates. `rustbucket update` does the same later.
#
# The signature is checked before anything is installed when `minisign` is
# installed (with the keys below), or, on a re-run, by the rustbucket already
# there. A first install with neither trusts the download over HTTPS: trust
# on first use, after which the binary checks every update.
#
# RUSTBUCKET_SOURCE   the release directory: https://..., github:<host>/<owner>/<repo>
#                     or gitlab:<host>/<project>
# RUSTBUCKET_CHANNEL  the channel (main)
# RUSTBUCKET_INSTALL_DIR  where the binary goes
# RUSTBUCKET_ALLOW_OLDER=1  install a release older than the one installed,
#                     or one that failed to start a daemon here
#
# Everything runs from `main` at the end: a download cut short defines a
# function that never runs, or fails to parse, and installs nothing.
set -eu

# The publisher fills these in.
DEFAULT_SOURCE="@RUSTBUCKET_SOURCE@"
DEFAULT_CHANNEL="@RUSTBUCKET_CHANNEL@"
# The release keys, space separated: any one of them may sign.
PUBLIC_KEYS="@RUSTBUCKET_PUBKEYS@"

fail() {
    echo "rustbucket install: $*" >&2
    exit 1
}

# Where a file of the channel is: `manifest.json`, or `<sequence>/<file>`.
url() {
    path=$1
    case "$path" in
        */*) version="$channel-${path%%/*}"; file=${path#*/} ;;
        *) version=$channel; file=$path ;;
    esac
    case "$source" in
        github:*)
            rest=${source#github:}
            echo "https://$rest/releases/download/$version/$file"
            ;;
        gitlab:*)
            rest=${source#gitlab:}
            host=${rest%%/*}
            project=$(printf '%s' "${rest#*/}" | sed 's|/|%2F|g')
            echo "https://$host/api/v4/projects/$project/packages/generic/rustbucket/$version/$file"
            ;;
        *)
            echo "${source%/}/$channel/$path"
            ;;
    esac
}

fetch() {
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL "$1" -o "$2" || fail "cannot download $1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q "$1" -O "$2" || fail "cannot download $1"
    else
        fail "curl or wget is needed"
    fi
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d' ' -f1
    else
        fail "sha256sum or shasum is needed"
    fi
}

# A field of this machine's artifact in the manifest (written by jq, one key
# per line).
field() {
    awk -v triple="\"$triple\": {" -v key="\"$1\":" '
        index($0, triple) { inside = 1; next }
        inside && /}/ { exit }
        inside && index($0, key) {
            line = $0
            sub(/^[^:]*: */, "", line)
            gsub(/[",]/, "", line)
            print line
            exit
        }
    ' "$work/manifest.json"
}

main() {
    source="${RUSTBUCKET_SOURCE:-$DEFAULT_SOURCE}"
    channel="${RUSTBUCKET_CHANNEL:-$DEFAULT_CHANNEL}"
    dir="${RUSTBUCKET_INSTALL_DIR:-$HOME/.local/bin}"
    older=
    [ "${RUSTBUCKET_ALLOW_OLDER:-}" = 1 ] && older=--allow-older
    # The source, checked here: `url` runs in a subshell, where a failure
    # would not stop the script.
    case "$source" in
        @*) fail "no release source: set RUSTBUCKET_SOURCE" ;;
        github:*/*|gitlab:*/*|https://*) ;;
        http://*)
            # Plain HTTP is for the test suite's local server only.
            [ "${RUSTBUCKET_INSTALL_ALLOW_HTTP:-}" = 1 ] \
                || fail "refusing a plain http:// source: use https://"
            ;;
        *) fail "not a release source: $source" ;;
    esac
    case "$channel" in
        @*|'') channel=main ;;
    esac

    # 1. This machine, as a target triple.
    os=$(uname -s)
    arch=$(uname -m)
    case "$os" in
        Linux) ;;
        *) fail "rustbucket runs on Linux; this is $os" ;;
    esac
    case "$arch" in
        x86_64|amd64) triple=x86_64-unknown-linux-gnu ;;
        aarch64|arm64) triple=aarch64-unknown-linux-gnu ;;
        *) fail "no rustbucket build for $arch on Linux" ;;
    esac
    command -v zstd >/dev/null 2>&1 \
        || fail "zstd is needed to unpack the release (apt install zstd, dnf install zstd, pacman -S zstd)"

    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT INT TERM

    # 2. The manifest and its signature.
    fetch "$(url manifest.json)" "$work/manifest.json"
    fetch "$(url manifest.json.sig)" "$work/manifest.json.sig"
    expected=$(field sha256)
    path=$(field path)
    [ -n "$path" ] && [ -n "$expected" ] || fail "the $channel channel has no build for $triple"
    verified=
    case "$PUBLIC_KEYS" in
        @*|'') ;;
        *)
            if command -v minisign >/dev/null 2>&1; then
                for key in $PUBLIC_KEYS; do
                    if minisign -Vq -P "$key" -m "$work/manifest.json" -x "$work/manifest.json.sig" \
                        2>/dev/null; then
                        verified=1
                        break
                    fi
                done
                [ -n "$verified" ] || fail "the manifest is not signed by a release key"
            fi
            ;;
    esac
    # A re-run: the rustbucket already installed checks the release with
    # the key it trusts, before anything replaces it.
    if [ -x "$dir/rustbucket" ]; then
        # shellcheck disable=SC2086
        if checked=$("$dir/rustbucket" update --verify-release "$work/manifest.json" \
            --channel "$channel" $older 2>"$work/verify.err"); then
            [ "$checked" = "$expected" ] \
                || fail "the installed rustbucket reads another artifact sha256 from the manifest"
            verified=1
        elif grep -q "unexpected argument" "$work/verify.err"; then
            : # a build from before this check
        else
            cat "$work/verify.err" >&2
            fail "the installed rustbucket does not trust this release; nothing was changed"
        fi
    fi
    [ -n "$verified" ] || echo "rustbucket install: first install without minisign: trusting the download over HTTPS"

    # 3. The artifact for this machine and its sha256.
    fetch "$(url "$path")" "$work/rustbucket.tar.zst"
    actual=$(sha256 "$work/rustbucket.tar.zst")
    [ "$actual" = "$expected" ] || fail "the download's sha256 is $actual, the manifest says $expected"
    zstd -dc "$work/rustbucket.tar.zst" | tar -x -C "$work" rustbucket || fail "cannot unpack the release"

    # 4. A temp file beside the binary, then a rename: a running rustbucket
    # is never written over.
    mkdir -p "$dir" || fail "cannot create $dir"
    tmp="$dir/.rustbucket.install.$$"
    old="$dir/.rustbucket.old.$$"
    cp "$work/rustbucket" "$tmp" \
        || fail "cannot write $dir: set RUSTBUCKET_INSTALL_DIR to a directory you own"
    chmod 755 "$tmp"
    had_old=
    if [ -f "$dir/rustbucket" ]; then
        ln -f "$dir/rustbucket" "$old" 2>/dev/null || cp -p "$dir/rustbucket" "$old"
        had_old=1
    fi
    mv -f "$tmp" "$dir/rustbucket"

    # 5. The new binary checks the signed manifest and itself, records the
    # source and moves a running daemon onto itself. On a failure the
    # binary that was there goes back.
    # shellcheck disable=SC2086
    if ! "$dir/rustbucket" update --adopt --source "$source" --channel "$channel" $older; then
        if [ -n "$had_old" ]; then
            mv -f "$old" "$dir/rustbucket"
        else
            rm -f "$dir/rustbucket"
        fi
        fail "the release did not verify; $dir is as it was"
    fi
    rm -f "$old"
    ln -sfn rustbucket "$dir/rbk"

    # 6. A hint when the directory is not on PATH.
    case ":$PATH:" in
        *":$dir:"*) ;;
        *) echo "add $dir to your PATH to run rustbucket and rbk" ;;
    esac
}

main "$@"
