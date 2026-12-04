//! What this build is: the identity the daemon handshake compares, and
//! where its updates come from. `build.rs` sets every value.

/// Full build identity. A local build is the crate version plus git describe
/// output, e.g. `0.1.0+4e29f7e` or `0.1.0+4e29f7e-dirty`; a published one
/// names its channel and sequence, e.g. `0.1.0-main.1412+b077d665`. This is
/// the single value the client/daemon version handshake compares:
/// `CARGO_PKG_VERSION` alone stays constant across dev rebuilds and cannot
/// detect a stale daemon.
pub const BUILD_VERSION: &str = env!("RUSTBUCKET_BUILD_VERSION");

/// The channel this build was published on: `dev` for a local build.
pub const CHANNEL: &str = env!("RUSTBUCKET_BUILD_CHANNEL");

/// The update source the build was published with (`RUSTBUCKET_UPDATE_URL`),
/// empty for a local build.
pub const UPDATE_URL: &str = env!("RUSTBUCKET_BUILD_UPDATE_URL");

/// `managed` or `managed:<package manager>` for a build a package manager
/// owns (`RUSTBUCKET_UPDATE`): `rustbucket update` leaves it to that manager.
pub const UPDATE_MODE: &str = env!("RUSTBUCKET_BUILD_UPDATE");

/// The minisign public keys the build trusts, base64, comma separated:
/// every key of `update-key.pub`. Empty when none was compiled in.
const PUBLIC_KEYS: &str = env!("RUSTBUCKET_BUILD_PUBKEYS");

/// The public keys compiled in, all trusted.
pub fn public_keys() -> Vec<String> {
    crate::update::keys::split(PUBLIC_KEYS)
}

/// The target triple the binary was built for: the artifact it updates to.
pub const TARGET: &str = env!("RUSTBUCKET_BUILD_TARGET");

const SEQUENCE_TEXT: &str = env!("RUSTBUCKET_BUILD_SEQUENCE");

/// The sequence this build was published as. `None` for a local build.
pub fn sequence() -> Option<u64> {
    SEQUENCE_TEXT.parse().ok()
}

/// The package manager that owns this build, when one does.
pub fn package_manager() -> Option<&'static str> {
    let mode = UPDATE_MODE.trim();
    if mode == "managed" {
        return Some("your package manager");
    }
    mode.strip_prefix("managed:").map(str::trim)
}
