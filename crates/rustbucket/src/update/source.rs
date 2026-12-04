//! Where updates come from. The client knows a release directory and
//! nothing of the forge that serves it:
//!
//! ```text
//! <base>/<channel>/manifest.json
//! <base>/<channel>/manifest.json.sig
//! <base>/<channel>/install.sh
//! <base>/<channel>/<sequence>/manifest.json(.sig)
//! <base>/<channel>/<sequence>/rustbucket-<triple>.tar.zst
//! ```
//!
//! A source names the directory in one of three forms. An adapter only maps
//! a path under it to a URL:
//!
//! - `https://...`: the base URL of a static directory.
//! - `github:<host>/<owner>/<repo>`: release assets. The channel's files are
//!   the assets of the release tagged `<channel>`, a sequence's those of
//!   `<channel>-<sequence>`.
//! - `gitlab:<host>/<project>`: the generic package registry, package
//!   `rustbucket`, with the same versions as the GitHub tags.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// A release directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// A static directory: `<base>/<path>`.
    Http(String),
    Github {
        host: String,
        owner: String,
        repo: String,
    },
    Gitlab {
        host: String,
        project: String,
    },
}

impl Source {
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        if let Some(rest) = text.strip_prefix("github:") {
            let parts: Vec<&str> = rest.trim_matches('/').split('/').collect();
            ensure!(
                parts.len() == 3 && parts.iter().all(|part| !part.is_empty()),
                "a GitHub source is github:<host>/<owner>/<repo>, not {text:?}"
            );
            return Ok(Self::Github {
                host: parts[0].into(),
                owner: parts[1].into(),
                repo: parts[2].into(),
            });
        }
        if let Some(rest) = text.strip_prefix("gitlab:") {
            let rest = rest.trim_matches('/');
            let (host, project) = rest
                .split_once('/')
                .filter(|(host, project)| !host.is_empty() && !project.is_empty())
                .with_context(|| {
                    format!("a GitLab source is gitlab:<host>/<project>, not {text:?}")
                })?;
            return Ok(Self::Gitlab {
                host: host.into(),
                project: project.into(),
            });
        }
        if text.starts_with("https://") || text.starts_with("http://") {
            let url = url::Url::parse(text).with_context(|| format!("not a URL: {text}"))?;
            ensure!(url.host().is_some(), "a source URL names a host: {text}");
            return Ok(Self::Http(text.trim_end_matches('/').to_string()));
        }
        bail!(
            "an update source is https://..., github:<host>/<owner>/<repo> or gitlab:<host>/<project>, not {text:?}"
        )
    }

    /// The URL of `path` under `<channel>/`: `manifest.json`,
    /// `1412/rustbucket-<triple>.tar.zst`.
    pub fn url(&self, channel: &str, path: &str) -> Result<String> {
        ensure!(valid_name(channel), "not a channel name: {channel:?}");
        let parts: Vec<&str> = path.split('/').collect();
        let file_ok = |part: &str| {
            valid_name(part)
                || (part.len() <= 128
                    && part != "."
                    && part != ".."
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
                    && !part.is_empty())
        };
        let sequence_ok = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        ensure!(
            match parts.as_slice() {
                [file] => file_ok(file),
                [sequence, file] => sequence_ok(sequence) && file_ok(file),
                _ => false,
            },
            "not a release path: {path:?}"
        );
        let (version, file) = match parts.as_slice() {
            [file] => (channel.to_string(), *file),
            [sequence, file] => (format!("{channel}-{sequence}"), *file),
            _ => unreachable!("checked above"),
        };
        Ok(match self {
            Self::Http(base) => format!("{base}/{channel}/{path}"),
            Self::Github { host, owner, repo } => {
                format!("https://{host}/{owner}/{repo}/releases/download/{version}/{file}")
            }
            Self::Gitlab { host, project } => format!(
                "https://{host}/api/v4/projects/{}/packages/generic/rustbucket/{version}/{file}",
                url::form_urlencoded::byte_serialize(project.as_bytes()).collect::<String>()
            ),
        })
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(base) => f.write_str(base),
            Self::Github { host, owner, repo } => write!(f, "github:{host}/{owner}/{repo}"),
            Self::Gitlab { host, project } => write!(f, "gitlab:{host}/{project}"),
        }
    }
}

/// A channel name or a path part: letters, digits, `-`, `_`, `.`, never
/// `..` or a separator.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// Where a resolved source came from, for the messages that name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Flag,
    Environment,
    Record,
    Build,
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Flag => "the command line",
            Self::Environment => "RUSTBUCKET_UPDATE_SOURCE",
            Self::Record => "the installer record",
            Self::Build => "this build",
        })
    }
}

pub use rb_daemon::control::InstallerRecord as Record;

/// The source, channel and extra trusted keys an update uses.
#[derive(Clone, Debug)]
pub struct Resolved {
    pub source: Source,
    pub channel: String,
    pub origin: Origin,
    /// Keys `RUSTBUCKET_UPDATE_KEYS` adds to the compiled-in ones.
    pub extra_keys: Vec<String>,
}

/// What the resolution reads, so a test gives its own.
#[derive(Clone, Debug, Default)]
pub struct Inputs {
    pub flag_source: Option<String>,
    pub flag_channel: Option<String>,
    pub env_source: Option<String>,
    pub env_channel: Option<String>,
    pub env_keys: Option<String>,
    pub record: Option<Record>,
    pub build_url: String,
    pub build_channel: String,
}

impl Inputs {
    /// This process's environment, the installer record in `data` and this
    /// build's defaults.
    pub fn of_process(
        data: &Path,
        flag_source: Option<String>,
        flag_channel: Option<String>,
    ) -> Result<Self> {
        let env = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        Ok(Self {
            flag_source,
            flag_channel,
            env_source: env("RUSTBUCKET_UPDATE_SOURCE"),
            env_channel: env("RUSTBUCKET_UPDATE_CHANNEL"),
            env_keys: env("RUSTBUCKET_UPDATE_KEYS"),
            record: Record::read(data)?,
            build_url: crate::version::UPDATE_URL.to_string(),
            build_channel: crate::version::CHANNEL.to_string(),
        })
    }

    /// The first of: the command line, the environment, the installer
    /// record, this build. The channel follows the same order and defaults
    /// to `main` for a source this build does not carry.
    pub fn resolve(&self) -> Result<Resolved> {
        let record = self.record.as_ref();
        let (text, origin) = if let Some(source) = &self.flag_source {
            (source.clone(), Origin::Flag)
        } else if let Some(source) = &self.env_source {
            (source.clone(), Origin::Environment)
        } else if let Some(record) = record {
            (record.source.clone(), Origin::Record)
        } else if !self.build_url.is_empty() {
            (self.build_url.clone(), Origin::Build)
        } else {
            bail!(
                "no update source: this build was not published with one. Set \
                 RUSTBUCKET_UPDATE_SOURCE, or install with the install.sh of a release"
            );
        };
        let channel = self
            .flag_channel
            .clone()
            .or_else(|| self.env_channel.clone())
            .or_else(|| record.map(|record| record.channel.clone()))
            .unwrap_or_else(|| {
                if self.build_channel.is_empty() || self.build_channel == "dev" {
                    "main".into()
                } else {
                    self.build_channel.clone()
                }
            });
        ensure!(valid_name(&channel), "not a channel name: {channel:?}");
        Ok(Resolved {
            source: Source::parse(&text)
                .with_context(|| format!("the update source from {origin}"))?,
            channel,
            origin,
            extra_keys: self
                .env_keys
                .as_deref()
                .map(super::keys::split)
                .unwrap_or_default(),
        })
    }
}

/// The keys `RUSTBUCKET_UPDATE_KEYS` adds to the compiled-in ones.
pub fn extra_keys_of_process() -> Vec<String> {
    std::env::var("RUSTBUCKET_UPDATE_KEYS")
        .map(|keys| super::keys::split(&keys))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_form_maps_the_layout_onto_its_forge() {
        let http = Source::parse("https://example.org/rustbucket/").unwrap();
        assert_eq!(
            http.url("main", "manifest.json").unwrap(),
            "https://example.org/rustbucket/main/manifest.json"
        );
        assert_eq!(
            http.url("main", "1412/rustbucket-x86_64-unknown-linux-gnu.tar.zst")
                .unwrap(),
            "https://example.org/rustbucket/main/1412/rustbucket-x86_64-unknown-linux-gnu.tar.zst"
        );
        let github = Source::parse("github:git.corp.example/tools/rustbucket").unwrap();
        assert_eq!(
            github.url("main", "manifest.json.sig").unwrap(),
            "https://git.corp.example/tools/rustbucket/releases/download/main/manifest.json.sig"
        );
        assert_eq!(
            github
                .url("main", "1412/rustbucket-aarch64-unknown-linux-gnu.tar.zst")
                .unwrap(),
            "https://git.corp.example/tools/rustbucket/releases/download/main-1412/rustbucket-aarch64-unknown-linux-gnu.tar.zst"
        );
        let gitlab = Source::parse("gitlab:gitlab.example.dev/clankeros/rustbucket").unwrap();
        assert_eq!(
            gitlab.url("main", "install.sh").unwrap(),
            "https://gitlab.example.dev/api/v4/projects/clankeros%2Frustbucket/packages/generic/rustbucket/main/install.sh"
        );
        assert_eq!(
            gitlab.to_string(),
            "gitlab:gitlab.example.dev/clankeros/rustbucket"
        );
    }

    #[test]
    fn a_path_cannot_leave_the_release_directory() {
        let http = Source::parse("https://example.org").unwrap();
        for bad in ["../x", "1/../../x", "/etc/passwd", "a/b/c", "", "1412/"] {
            assert!(http.url("main", bad).is_err(), "{bad}");
        }
        assert!(http.url("../main", "manifest.json").is_err());
        for bad in ["ftp://x", "github:a/b", "gitlab:host", "nothing"] {
            assert!(Source::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_command_line_then_the_environment_then_the_record_then_the_build() {
        let mut inputs = Inputs {
            build_url: "gitlab:build.example/p/r".into(),
            build_channel: "main".into(),
            ..Inputs::default()
        };
        let resolved = inputs.resolve().unwrap();
        assert_eq!(resolved.origin, Origin::Build);
        assert_eq!(resolved.channel, "main");
        inputs.record = Some(Record {
            source: "https://record.example".into(),
            channel: "beta".into(),
            install: None,
        });
        let resolved = inputs.resolve().unwrap();
        assert_eq!(resolved.origin, Origin::Record);
        assert_eq!(resolved.channel, "beta");
        inputs.env_source = Some("github:env.example/o/r".into());
        inputs.env_keys = Some("RWQkey1, RWQkey2".into());
        let resolved = inputs.resolve().unwrap();
        assert_eq!(resolved.origin, Origin::Environment);
        assert_eq!(resolved.extra_keys, ["RWQkey1", "RWQkey2"]);
        // The channel has its own order: the record's beats the build's.
        assert_eq!(resolved.channel, "beta");
        inputs.flag_source = Some("https://flag.example".into());
        inputs.flag_channel = Some("main".into());
        let resolved = inputs.resolve().unwrap();
        assert_eq!(resolved.origin, Origin::Flag);
        assert_eq!(resolved.channel, "main");
    }

    #[test]
    fn a_local_build_without_a_source_says_how_to_get_one() {
        let inputs = Inputs {
            build_channel: "dev".into(),
            ..Inputs::default()
        };
        let error = inputs.resolve().unwrap_err().to_string();
        assert!(error.contains("RUSTBUCKET_UPDATE_SOURCE"), "{error}");
    }
}
