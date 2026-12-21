//! The process's TLS provider: aws-lc-rs, post-quantum hybrid first.
//!
//! Every TLS connection this crate makes (the gateway WebSocket, every HTTPS
//! request, the router's member TLS in [`crate::router`]) runs on rustls
//! with the **aws-lc-rs** crypto provider and its `prefer-post-quantum`
//! defaults, so a TLS 1.3 ClientHello offers the hybrid key exchange
//! `X25519MLKEM768` (X25519 plus ML-KEM-768, FIPS 203) first and keeps
//! X25519, P-256 and P-384 as fallbacks for a peer without ML-KEM. That is
//! the defence against "harvest now, decrypt later": traffic recorded today
//! stays sealed even to someone who later owns a quantum computer, because
//! the session key also depends on ML-KEM. Signatures (certificates, the
//! node's Ed25519 identity) are unchanged: forging one needs the quantum
//! computer at the time of the handshake, not later.
//!
//! The previous provider, `ring`, has no ML-KEM; it is no longer compiled
//! in (`cargo tree -i ring` is empty), and the crate's own clients never ask
//! reqwest for its ring fallback (`rustls-tls-webpki-roots-no-provider`).
//!
//! reqwest without a provider feature takes the process default and
//! **panics** if none is installed, so every client in this crate is built
//! through [`http_client`], which installs it first. An application that
//! embeds the crate (kmplify-desktop) calls [`install_default_provider`]
//! once at startup, before it builds any rustls client of its own.

/// Install aws-lc-rs (post-quantum preferred) as the process-wide rustls
/// provider. Idempotent and cheap after the first call. If an embedder has
/// already installed a provider, that one stays: a process has exactly one
/// default, and replacing it under a running client is not possible.
pub fn install_default_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// The provider this crate installs, for a config built with an explicit
/// provider (the router's member TLS).
pub fn provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// `reqwest::Client::builder()` with the provider installed first. Use this,
/// never `reqwest::Client::builder()` or `reqwest::Client::new()` directly.
pub fn http_client() -> reqwest::ClientBuilder {
    install_default_provider();
    reqwest::Client::builder()
}

/// `reqwest::Client::new()` with the provider installed first.
pub fn new_http_client() -> reqwest::Client {
    http_client()
        .build()
        .expect("the TLS backend initialises (aws-lc-rs provider installed)")
}

/// The name rustls uses for the key exchange group negotiated on a
/// connection, e.g. `"X25519MLKEM768"`; for tests and diagnostics.
pub fn kx_group_name(group: rustls::NamedGroup) -> String {
    format!("{group:?}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::NamedGroup;

    #[test]
    fn the_provider_offers_the_hybrid_group_first() {
        let p = provider();
        let names: Vec<NamedGroup> = p.kx_groups.iter().map(|g| g.name()).collect();
        assert_eq!(
            names.first(),
            Some(&NamedGroup::X25519MLKEM768),
            "{names:?}"
        );
        // The classical fallbacks stay, for peers without ML-KEM.
        assert!(names.contains(&NamedGroup::X25519), "{names:?}");
        assert!(names.contains(&NamedGroup::secp256r1), "{names:?}");
    }

    #[test]
    fn the_installed_default_is_aws_lc_rs_post_quantum() {
        install_default_provider();
        let d = rustls::crypto::CryptoProvider::get_default().expect("installed");
        assert_eq!(d.kx_groups[0].name(), NamedGroup::X25519MLKEM768);
        // reqwest builds on it without its ring fallback.
        new_http_client();
    }

    /// A real handshake against a public host that speaks X25519MLKEM768
    /// (Cloudflare does). Needs the network, so it is ignored by default:
    ///   cargo test --lib tls::tests::negotiates_x25519mlkem768 -- --ignored
    /// Override the host with KMPLIFY_PQ_PROBE_HOST=host:port.
    #[tokio::test]
    #[ignore = "needs network access"]
    async fn negotiates_x25519mlkem768() {
        use std::sync::Arc;
        let target =
            std::env::var("KMPLIFY_PQ_PROBE_HOST").unwrap_or_else(|_| "cloudflare.com:443".into());
        let host = target
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(&target)
            .to_string();
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let tcp = tokio::net::TcpStream::connect(&target).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from(host).unwrap();
        let tls = tokio_rustls::TlsConnector::from(Arc::new(cfg))
            .connect(name, tcp)
            .await
            .unwrap();
        let (_, conn) = tls.get_ref();
        let group = conn.negotiated_key_exchange_group().map(|g| g.name());
        assert_eq!(
            group,
            Some(NamedGroup::X25519MLKEM768),
            "negotiated {group:?}"
        );
    }
}
