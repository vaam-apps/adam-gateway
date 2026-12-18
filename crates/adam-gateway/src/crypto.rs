//! The process-wide rustls crypto provider.
//!
//! Two providers are linked into the binary: `ring` (this workspace asks rustls for it) and `aws-lc-rs` (reqwest's default TLS
//! brings it). With both, rustls cannot pick one by itself, and the first TLS client config built without an explicit provider
//! panics. The Redis client (`rediss://`) builds its config that way. [`install_default_provider`] names `ring`, once, before
//! anything opens a connection.

/// Makes `ring` the process default. Safe to call twice; a provider installed earlier stays.
pub fn install_default_provider() {
    // `Err` means a default is already installed: either this function ran, or the host did it. Both are fine.
    // rustls deprecates the ring provider (no post-quantum groups); moving to aws-lc-rs is a separate decision.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
}
