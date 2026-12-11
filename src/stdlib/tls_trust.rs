//! Host CA roots shared by TLS inspection, HTTP probes, SMTP and `ntnt db` PostgreSQL.
//!
//! Discovery is local (not an online platform verifier). Cache the result once
//! per process; restart NTNT after changing the OS store or SSL_CERT_* overrides.
use rustls::pki_types::CertificateDer;
use rustls::RootCertStore;
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) struct HostTrust {
    pub(crate) roots: Arc<RootCertStore>,
    pub(crate) certificates: Vec<CertificateDer<'static>>,
}

/// Add hybrid key exchange without replacing ring's classical groups, cipher
/// suites, or verification algorithms. Callers opt in per connector.
pub(crate) fn hybrid_tls_provider() -> Arc<rustls::crypto::CryptoProvider> {
    let mut provider = rustls::crypto::ring::default_provider();
    provider
        .kx_groups
        .insert(0, rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768);
    Arc::new(provider)
}

// Distinguish a default chosen by the host application from the compatibility
// fallback for dependencies. Read and update the flag under the same lock so a
// probe never mistakes an in-progress fallback installation for host policy.
static INSTALLED_RING_FALLBACK: Mutex<bool> = Mutex::new(false);

/// Preserve ring for consumers of Rustls's implicit builder. With the AWS-LC
/// feature also enabled, Rustls no longer infers a default. An embedder's
/// installed provider still wins, including one installed concurrently.
pub(crate) fn ensure_default_rustls_provider() {
    let mut fallback = INSTALLED_RING_FALLBACK.lock().expect("TLS provider lock");
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        *fallback = rustls::crypto::ring::default_provider()
            .install_default()
            .is_ok();
    }
}

pub(crate) fn inspection_tls_provider() -> Arc<rustls::crypto::CryptoProvider> {
    let fallback = INSTALLED_RING_FALLBACK.lock().expect("TLS provider lock");
    if let Some(provider) = rustls::crypto::CryptoProvider::get_default().filter(|_| !*fallback) {
        return provider.clone();
    }
    hybrid_tls_provider()
}

pub(crate) fn host_trust() -> Result<&'static HostTrust, String> {
    static TRUST: OnceLock<Result<HostTrust, String>> = OnceLock::new();
    TRUST
        .get_or_init(|| load_host_trust(rustls_native_certs::load_native_certs))
        .as_ref()
        .map_err(Clone::clone)
}

fn load_host_trust(
    discover: impl FnOnce() -> rustls_native_certs::CertificateResult + std::panic::UnwindSafe,
) -> Result<HostTrust, String> {
    // Some native-store adapters can panic while decoding malformed OS entries.
    // Keep that dependency failure inside the cached Result; never retry it on
    // every TLS call or let a certificate-store problem unwind through the app.
    let native = std::panic::catch_unwind(discover).map_err(|_| {
        "no usable host CA certificates: native certificate discovery failed; repair the host CA store or set SSL_CERT_FILE / SSL_CERT_DIR, then restart NTNT".to_string()
    })?;
    let mut roots = RootCertStore::empty();
    let mut certificates = Vec::new();
    // Native stores can contain individual malformed/unsupported entries. Keep
    // the usable subset, but never replace an empty store with bundled public CAs.
    for certificate in native.certs {
        if roots.add(certificate.clone()).is_ok() {
            certificates.push(certificate);
        }
    }
    if roots.is_empty() {
        return Err("no usable host CA certificates; install or update the OS CA store (ca-certificates in Linux/container images), or set SSL_CERT_FILE / SSL_CERT_DIR; restart NTNT after updating trust".to_string());
    }
    Ok(HostTrust {
        roots: Arc::new(roots),
        certificates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn inspection_honors_embedders_without_inheriting_ntnt_fallback() {
        use rustls::{crypto::CryptoProvider, NamedGroup};
        const CHILD: &str = "NTNT_TEST_INSPECTION_TLS_PROVIDER";
        if let Some(mode) = std::env::var_os(CHILD) {
            let group = || inspection_tls_provider().kx_groups[0].name();
            assert!(CryptoProvider::get_default().is_none());
            assert_eq!(group(), NamedGroup::X25519MLKEM768);
            assert!(CryptoProvider::get_default().is_none());
            if mode == "embedder" {
                let mut provider = rustls::crypto::ring::default_provider();
                provider.kx_groups = vec![rustls::crypto::ring::kx_group::SECP256R1];
                provider.install_default().unwrap();
                ensure_default_rustls_provider();
                assert!(Arc::ptr_eq(
                    &inspection_tls_provider(),
                    CryptoProvider::get_default().unwrap(),
                ));
            } else {
                ensure_default_rustls_provider();
                assert_eq!(group(), NamedGroup::X25519MLKEM768);
                assert_eq!(
                    CryptoProvider::get_default().unwrap().kx_groups[0].name(),
                    NamedGroup::X25519
                );
            }
            println!("PROVIDER_CHECKED {mode:?}");
            return;
        }
        for mode in ["embedder", "fallback"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "stdlib::tls_trust::tests::inspection_honors_embedders_without_inheriting_ntnt_fallback",
                    "--nocapture",
                ])
                .env(CHILD, mode)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("PROVIDER_CHECKED"),
                "{output:?}"
            );
        }
    }

    #[test]
    fn native_discovery_panic_is_a_cached_setup_error() {
        let cache = OnceLock::new();
        let calls = AtomicUsize::new(0);
        for _ in 0..2 {
            let result = cache.get_or_init(|| {
                load_host_trust(|| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    panic!("simulated native-store metadata failure");
                })
            });
            match result {
                Err(error) => assert!(error.contains("native certificate discovery failed")),
                Ok(_) => panic!("failed native discovery must not produce trusted roots"),
            }
        }
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "cache the failure instead of retrying discovery"
        );
    }
}
