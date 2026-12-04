//! A channel's manifest and how it is trusted: an Ed25519 (minisign)
//! signature over its bytes, made by a release key. The compiled-in public
//! keys and the keys `RUSTBUCKET_UPDATE_KEYS` names are trusted, nothing else.
//! An unsigned or badly signed manifest is refused, and an artifact must
//! match the size and sha256 the manifest gives.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// The most bytes a manifest or its signature may have.
const MANIFEST_LIMIT: u64 = 1 << 20;
/// The most bytes an artifact may have, whatever its manifest says.
const ARTIFACT_LIMIT: u64 = 512 << 20;

/// What a channel publishes: the newest build, and the ones still kept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub channel: String,
    /// `CI_PIPELINE_IID`: only increases. Builds compare by it, never by
    /// version.
    pub sequence: u64,
    pub commit: String,
    pub version: String,
    /// The socket protocol of the build.
    pub protocol: u32,
    #[serde(default)]
    pub published_at: String,
    /// Commit subjects since the previous published sequence.
    #[serde(default)]
    pub changes: Vec<String>,
    /// By target triple. Paths are relative to the manifest.
    pub artifacts: BTreeMap<String, Artifact>,
    /// The sequences the channel still keeps, newest first, for `--to`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<Published>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub path: String,
    pub sha256: String,
    pub size: u64,
    /// The sha256 of the `rustbucket` binary inside, which an installed
    /// binary checks itself against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Published {
    pub sequence: u64,
    pub commit: String,
    pub version: String,
}

impl Manifest {
    /// The artifact of `triple`.
    pub fn artifact(&self, triple: &str) -> Result<&Artifact> {
        self.artifacts.get(triple).with_context(|| {
            format!(
                "sequence {} has no build for {triple} (it has {})",
                self.sequence,
                self.artifacts
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
    }
}

/// The public keys an update trusts: those compiled in, then `extra`.
pub fn trusted_keys(extra: &[String]) -> Vec<String> {
    let mut keys = crate::version::public_keys();
    keys.extend(extra.iter().cloned());
    keys
}

/// Check `signature` (a minisign signature file) over `bytes` against each
/// of `keys` (base64 minisign public keys). One must verify.
pub fn verify(bytes: &[u8], signature: &str, keys: &[String]) -> Result<()> {
    ensure!(
        !keys.is_empty(),
        "no trusted update key: this build has none compiled in and RUSTBUCKET_UPDATE_KEYS names none"
    );
    let signature = minisign_verify::Signature::decode(signature)
        .map_err(|error| anyhow::anyhow!("the manifest signature does not parse: {error}"))?;
    let mut last = None;
    for key in keys {
        let key = match minisign_verify::PublicKey::from_base64(key.trim()) {
            Ok(key) => key,
            Err(error) => {
                last = Some(format!("a trusted key does not parse: {error}"));
                continue;
            }
        };
        match key.verify(bytes, &signature, false) {
            Ok(()) => return Ok(()),
            Err(error) => last = Some(error.to_string()),
        }
    }
    bail!(
        "the manifest is not signed by a trusted key ({})",
        last.unwrap_or_default()
    )
}

/// `bytes` as the manifest of `channel`, once `signature` verified them.
pub fn verified(bytes: &[u8], signature: &str, keys: &[String], channel: &str) -> Result<Manifest> {
    verify(bytes, signature, keys)?;
    let manifest: Manifest =
        serde_json::from_slice(bytes).context("the signed manifest does not parse")?;
    ensure!(
        manifest.channel == channel,
        "the manifest is channel {}'s, not {channel}'s",
        manifest.channel
    );
    Ok(manifest)
}

/// Fetches release files over HTTP(S).
pub struct Fetcher {
    client: reqwest::Client,
}

impl Fetcher {
    pub fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(format!("rustbucket/{}", crate::version::BUILD_VERSION))
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(600))
            .build()?;
        Ok(Self { client })
    }

    /// The body at `url`, at most `limit` bytes.
    pub async fn bytes(&self, url: &str, limit: u64) -> Result<Vec<u8>> {
        let mut response = self
            .client
            .get(url)
            .send()
            .await
            .with_context(|| format!("cannot reach {url}"))?;
        let status = response.status();
        ensure!(status.is_success(), "{url} answered {status}");
        if let Some(length) = response.content_length() {
            ensure!(length <= limit, "{url} is {length} bytes, over {limit}");
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            body.extend_from_slice(&chunk);
            ensure!(
                body.len() as u64 <= limit,
                "{url} sent more than {limit} bytes"
            );
        }
        Ok(body)
    }

    /// The verified manifest of the newest build of the channel, or of
    /// `sequence`.
    pub async fn manifest(
        &self,
        resolved: &super::source::Resolved,
        sequence: Option<u64>,
    ) -> Result<Manifest> {
        let dir = sequence.map(|s| format!("{s}/")).unwrap_or_default();
        let url = resolved
            .source
            .url(&resolved.channel, &format!("{dir}manifest.json"))?;
        let bytes = self.bytes(&url, MANIFEST_LIMIT).await?;
        let signature = self.bytes(&format!("{url}.sig"), MANIFEST_LIMIT).await?;
        let signature = String::from_utf8(signature).context("the signature is not text")?;
        let manifest = verified(
            &bytes,
            &signature,
            &trusted_keys(&resolved.extra_keys),
            &resolved.channel,
        )
        .with_context(|| url.clone())?;
        if let Some(sequence) = sequence {
            ensure!(
                manifest.sequence == sequence,
                "{url} describes sequence {}, not {sequence}",
                manifest.sequence
            );
        }
        Ok(manifest)
    }

    /// Download `artifact` of the channel to `to`, checking its size and
    /// sha256.
    pub async fn artifact(
        &self,
        resolved: &super::source::Resolved,
        artifact: &Artifact,
        to: &Path,
    ) -> Result<()> {
        let url = resolved.source.url(&resolved.channel, &artifact.path)?;
        ensure!(
            artifact.size <= ARTIFACT_LIMIT,
            "the artifact is {} bytes, over {ARTIFACT_LIMIT}",
            artifact.size
        );
        let bytes = self.bytes(&url, artifact.size).await?;
        check(&bytes, artifact).with_context(|| url.clone())?;
        super::install::write_private(to, &bytes)
    }
}

/// Whether `bytes` are the artifact: its size and its sha256.
pub fn check(bytes: &[u8], artifact: &Artifact) -> Result<()> {
    use sha2::{Digest, Sha256};
    ensure!(
        bytes.len() as u64 == artifact.size,
        "the download is {} bytes, the manifest says {}",
        bytes.len(),
        artifact.size
    );
    let sha256 = format!("{:x}", Sha256::digest(bytes));
    ensure!(
        sha256 == artifact.sha256,
        "the download's sha256 is {sha256}, the manifest says {}",
        artifact.sha256
    );
    Ok(())
}

#[cfg(test)]
pub(crate) mod testdata {
    use std::path::PathBuf;

    /// The signed release directory `scripts/update-fixtures.py` wrote.
    pub fn root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/update/testdata")
    }

    /// The key that signed it, as a trusted key.
    pub fn key() -> String {
        let text = std::fs::read_to_string(root().join("key.pub")).unwrap();
        text.lines().nth(1).unwrap().trim().to_string()
    }

    pub fn manifest() -> Vec<u8> {
        std::fs::read(root().join("main/manifest.json")).unwrap()
    }

    pub fn signature() -> String {
        std::fs::read_to_string(root().join("main/manifest.json.sig")).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manifest_signed_by_a_trusted_key_verifies() {
        let manifest = verified(
            &testdata::manifest(),
            &testdata::signature(),
            &[testdata::key()],
            "main",
        )
        .unwrap();
        assert_eq!(manifest.sequence, 2);
        assert_eq!(manifest.version, "0.1.0-main.2+abcdef12");
        assert!(manifest.artifact("x86_64-unknown-linux-gnu").is_ok());
        assert!(manifest.artifact("riscv64gc-unknown-linux-gnu").is_err());
    }

    #[test]
    fn a_changed_byte_an_untrusted_key_or_no_signature_is_refused() {
        let mut changed = testdata::manifest();
        let at = changed.iter().position(|b| *b == b'2').unwrap();
        changed[at] = b'3';
        assert!(verify(&changed, &testdata::signature(), &[testdata::key()]).is_err());
        // Another key: the test key with one character changed.
        let mut other = testdata::key();
        other.replace_range(20..21, if &other[20..21] == "A" { "B" } else { "A" });
        assert!(verify(&testdata::manifest(), &testdata::signature(), &[other]).is_err());
        assert!(verify(&testdata::manifest(), "", &[testdata::key()]).is_err());
        let none = verify(&testdata::manifest(), &testdata::signature(), &[]).unwrap_err();
        assert!(none.to_string().contains("no trusted update key"), "{none}");
        // One trusted key of several is enough.
        let keys = ["RWQnotakey".to_string(), testdata::key()];
        assert!(verify(&testdata::manifest(), &testdata::signature(), &keys).is_ok());
    }

    #[test]
    fn a_manifest_of_another_channel_is_refused() {
        let error = verified(
            &testdata::manifest(),
            &testdata::signature(),
            &[testdata::key()],
            "beta",
        )
        .unwrap_err();
        assert!(error.to_string().contains("channel main's"), "{error}");
    }

    #[test]
    fn an_artifact_must_match_its_size_and_sha256() {
        let manifest: Manifest = serde_json::from_slice(&testdata::manifest()).unwrap();
        let artifact = manifest.artifact("x86_64-unknown-linux-gnu").unwrap();
        let bytes = std::fs::read(testdata::root().join("main").join(&artifact.path)).unwrap();
        check(&bytes, artifact).unwrap();
        let mut changed = bytes.clone();
        changed[10] ^= 1;
        assert!(check(&changed, artifact).is_err());
        assert!(check(&bytes[1..], artifact).is_err());
    }
}
