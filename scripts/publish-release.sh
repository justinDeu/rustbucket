#!/usr/bin/env bash
# Publish the release build of a main pipeline to the GitLab generic package
# registry, as a release directory `rustbucket update` reads:
#
#   <channel>/manifest.json(.sig)            package version <channel>
#   <channel>/install.sh
#   <channel>/<sequence>/manifest.json(.sig) package version <channel>-<sequence>
#   <channel>/<sequence>/rustbucket-<triple>.tar.zst
#
# The manifest is signed with minisign. The secret key comes from the CI
# variable RUSTBUCKET_SIGNING_KEY: a File variable's path, or the key file's
# contents. The job fails here when it is missing.
#
# Nothing is uploaded until the signed manifest verifies twice: with minisign
# against the public keys the build compiled in (`update-key.pub`), and with
# the release binary itself, which trusts only those keys. A secret key that
# matches none of them fails the job.
#
# Needs: the release binary at target/release/rustbucket (RUSTBUCKET_BINARY),
# curl, jq, minisign, zstd, git with the history since the last published
# sequence.
set -euo pipefail

channel="${RUSTBUCKET_CHANNEL:-main}"
keep="${RUSTBUCKET_KEEP_SEQUENCES:-10}"
max_changes=50
binary="${RUSTBUCKET_BINARY:-target/release/rustbucket}"

die() {
    echo "publish-release: $*" >&2
    exit 1
}

[ -n "${RUSTBUCKET_SIGNING_KEY:-}" ] || die "the CI variable RUSTBUCKET_SIGNING_KEY is not set: \
create it (File, protected, scoped to the release environment) with the minisign secret key. \
Nothing was published."
[ -x "$binary" ] || die "$binary is missing: the build-release job hands it over as an artifact"
for tool in curl jq minisign zstd git; do
    command -v "$tool" >/dev/null 2>&1 || die "$tool is needed"
done

# The public keys the release binary trusts: what build.rs compiled in, from
# the same environment and checkout. With none, no installed build could
# verify an update: publish nothing.
key_file=crates/rustbucket/update-key.pub
public_keys=""
if [ -n "${RUSTBUCKET_UPDATE_PUBKEY:-}" ]; then
    public_keys="$(printf '%s\n' "$RUSTBUCKET_UPDATE_PUBKEY" | tr ',' ' ')"
elif [ -f "$key_file" ]; then
    public_keys="$(grep -v -e '^[[:space:]]*#' -e '^[[:space:]]*untrusted comment:' "$key_file" || true)"
fi
public_keys="$(printf '%s\n' "$public_keys" | tr -s '[:space:]' ' ' | sed 's/^ //; s/ $//')"
[ -n "$public_keys" ] || die "no public key is compiled in: commit the minisign public key as \
$key_file. Nothing was published."

: "${CI_PIPELINE_IID:?not in a GitLab pipeline}"
: "${CI_API_V4_URL:?not in a GitLab pipeline}"
: "${CI_PROJECT_ID:?not in a GitLab pipeline}"
: "${CI_JOB_TOKEN:?not in a GitLab pipeline}"
sequence="$CI_PIPELINE_IID"
commit="$(git rev-parse --short=8 HEAD)"
triple="$(rustc -vV | sed -n 's/^host: //p')"
version="$("$binary" --version | awk '{print $2}')"
protocol="$(sed -n 's/^pub const PROTOCOL_VERSION: u32 = \([0-9]*\);/\1/p' crates/rb-ipc/src/lib.rs)"
[ -n "$protocol" ] || die "cannot read PROTOCOL_VERSION"
case "$version" in
    *"-$channel.$sequence+"*) ;;
    *) die "the binary says it is $version, not a $channel build of sequence $sequence" ;;
esac

registry="$CI_API_V4_URL/projects/$CI_PROJECT_ID/packages/generic/rustbucket"
auth=(--header "JOB-TOKEN: $CI_JOB_TOKEN")

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

key="$work/signing.key"
if [ -f "$RUSTBUCKET_SIGNING_KEY" ]; then
    cp "$RUSTBUCKET_SIGNING_KEY" "$key"
else
    printf '%s\n' "$RUSTBUCKET_SIGNING_KEY" > "$key"
fi
chmod 600 "$key"

# The previous manifest: the commit the changes start after, and the
# sequences still kept.
previous="$work/previous.json"
if curl -fsS "${auth[@]}" "$registry/$channel/manifest.json" -o "$previous" 2>/dev/null; then
    since="$(jq -r '.commit // empty' "$previous")"
    published="$(jq -r '.sequence // 0' "$previous")"
    # An older pipeline that finishes last must not move the channel back.
    if [ "$published" -ge "$sequence" ]; then
        echo "publish-release: the $channel channel is at sequence $published already; $sequence is not published"
        exit 0
    fi
else
    echo '{}' > "$previous"
    since=""
fi
changes="$work/changes.txt"
if [ -n "$since" ] && git cat-file -e "$since^{commit}" 2>/dev/null; then
    git log --format=%s "$since..HEAD" | head -n "$max_changes" > "$changes"
else
    git log -1 --format=%s > "$changes"
fi

# The artifact.
dist="$work/$sequence"
mkdir -p "$dist"
archive="rustbucket-$triple.tar.zst"
tar -C "$(dirname "$binary")" -cf - rustbucket | zstd -q -19 -T0 > "$dist/$archive"
sha256="$(sha256sum "$dist/$archive" | cut -d' ' -f1)"
size="$(stat -c %s "$dist/$archive")"
binary_sha256="$(sha256sum "$binary" | cut -d' ' -f1)"

# The manifest, keys sorted, two-space indent: install.sh reads it with awk.
jq -n --sort-keys --indent 2 \
    --arg channel "$channel" \
    --argjson sequence "$sequence" \
    --arg commit "$commit" \
    --arg version "$version" \
    --argjson protocol "$protocol" \
    --arg published_at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
    --rawfile changes "$changes" \
    --arg triple "$triple" \
    --arg path "$sequence/$archive" \
    --arg sha256 "$sha256" \
    --argjson size "$size" \
    --arg binary_sha256 "$binary_sha256" \
    --argjson keep "$keep" \
    --slurpfile previous "$previous" \
    '{
        channel: $channel,
        sequence: $sequence,
        commit: $commit,
        version: $version,
        protocol: $protocol,
        published_at: $published_at,
        changes: ($changes | split("\n") | map(select(length > 0))),
        artifacts: { ($triple): { path: $path, sha256: $sha256, size: $size, binary_sha256: $binary_sha256 } },
        history: ([{ sequence: $sequence, commit: $commit, version: $version }]
            + (($previous[0].history // []) | map(select(.sequence != $sequence))))[:$keep]
    }' > "$work/manifest.json"
minisign -S -s "$key" -m "$work/manifest.json" -x "$work/manifest.json.sig" \
    -t "channel=$channel sequence=$sequence version=$version" </dev/null

# Verify before anything leaves this job. First minisign, against the
# committed public keys: the signing key must be the secret half of one.
signed_by=""
for public_key in $public_keys; do
    if minisign -Vq -P "$public_key" -m "$work/manifest.json" -x "$work/manifest.json.sig" 2>/dev/null; then
        signed_by="$public_key"
        break
    fi
done
[ -n "$signed_by" ] || die "the manifest's signature does not verify with $key_file: \
RUSTBUCKET_SIGNING_KEY is not the secret key of a committed public key. Nothing was published."
# Then the binary that ships, with its own release check and no key but the
# compiled-in ones, in an empty data dir: what an installed build will do.
verify_home="$work/verify"
mkdir -p "$verify_home/data" "$verify_home/config" "$verify_home/cache"
if ! checked="$(env -u RUSTBUCKET_UPDATE_KEYS -u RUSTBUCKET_TOOL_DAEMON \
    RUSTBUCKET_DATA_DIR="$verify_home/data" RUSTBUCKET_CONFIG_DIR="$verify_home/config" \
    RUSTBUCKET_CACHE_DIR="$verify_home/cache" \
    "$binary" update --verify-release "$work/manifest.json" --channel "$channel")"; then
    die "the release binary does not verify its own signed manifest. Nothing was published."
fi
[ "$checked" = "$sha256" ] || die "the release binary reads artifact sha256 $checked from the \
manifest, not $sha256. Nothing was published."
cp "$work/manifest.json" "$work/manifest.json.sig" "$dist/"

# The installer, with this source baked in.
source_default="gitlab:${CI_SERVER_HOST}/${CI_PROJECT_PATH}"
sed -e "s|@RUSTBUCKET_SOURCE@|$source_default|" -e "s|@RUSTBUCKET_CHANNEL@|$channel|" \
    -e "s|@RUSTBUCKET_PUBKEYS@|$public_keys|" \
    scripts/install.sh > "$work/install.sh"

upload() {
    curl -fsS "${auth[@]}" --upload-file "$1" "$registry/$2/$(basename "$1")" >/dev/null \
        || die "cannot upload $(basename "$1") to $2"
}

# The sequence first, then the channel's pointer to it.
for file in "$dist/$archive" "$dist/manifest.json" "$dist/manifest.json.sig"; do
    upload "$file" "$channel-$sequence"
done
for file in "$work/manifest.json" "$work/manifest.json.sig" "$work/install.sh"; do
    upload "$file" "$channel"
done
echo "published $version ($triple) on $channel"

# Prune: the sequences the manifest no longer lists, and the channel
# package's older copies of its files. A token without delete rights only
# warns: the release itself is out.
packages="$work/packages.json"
if curl -fsS "${auth[@]}" "$CI_API_V4_URL/projects/$CI_PROJECT_ID/packages?package_name=rustbucket&per_page=100" -o "$packages"; then
    jq -r --arg prefix "$channel-" --slurpfile manifest "$work/manifest.json" '
        ($manifest[0].history | map("\(.sequence)")) as $kept
        | .[]
        | select(.version | startswith($prefix))
        | select((.version | ltrimstr($prefix)) as $s | ($kept | index($s)) | not)
        | .id' "$packages" | while read -r id; do
        curl -fsS "${auth[@]}" -X DELETE "$CI_API_V4_URL/projects/$CI_PROJECT_ID/packages/$id" >/dev/null \
            || echo "publish-release: could not delete package $id (no delete rights?)" >&2
    done
    channel_id="$(jq -r --arg v "$channel" '.[] | select(.version == $v) | .id' "$packages" | head -n1)"
    if [ -n "$channel_id" ]; then
        files="$work/files.json"
        if curl -fsS "${auth[@]}" "$CI_API_V4_URL/projects/$CI_PROJECT_ID/packages/$channel_id/package_files?per_page=100" -o "$files"; then
            jq -r 'group_by(.file_name)[] | sort_by(.created_at) | .[:-1][] | .id' "$files" | while read -r file_id; do
                curl -fsS "${auth[@]}" -X DELETE \
                    "$CI_API_V4_URL/projects/$CI_PROJECT_ID/packages/$channel_id/package_files/$file_id" >/dev/null \
                    || echo "publish-release: could not delete an old channel file (no delete rights?)" >&2
            done
        fi
    fi
else
    echo "publish-release: cannot list packages; nothing pruned" >&2
fi
