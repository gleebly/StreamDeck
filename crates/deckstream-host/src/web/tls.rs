//! The browser server's certificate: made once, self-signed, kept next to the pairing key. Browsers warn about it
//! once; installing `web-cert.pem` as trusted on the device removes the warning for good.

use anyhow::{Context, Result};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

pub fn acceptor(dir: &Path) -> Result<tokio_rustls::TlsAcceptor> {
    let cert_path = dir.join("web-cert.pem");
    let key_path = dir.join("web-key.pem");
    if !cert_path.exists() || !key_path.exists() {
        create(dir, &cert_path, &key_path)?;
    }
    let certs = CertificateDer::pem_file_iter(&cert_path)
        .with_context(|| format!("reading {cert_path:?}"))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("reading {cert_path:?}"))?;
    let key = PrivateKeyDer::from_pem_file(&key_path).with_context(|| format!("reading {key_path:?}"))?;
    // ring rather than aws-lc, which needs cmake to build. ring lacks only the post-quantum key exchange, which is
    // why rustls marks it deprecated; a stream on the local network does not need that.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("the browser server's certificate does not fit its key")?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

fn create(dir: &Path, cert_path: &Path, key_path: &Path) -> Result<()> {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .ok()
        .filter(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    let mut names = vec!["localhost".to_string()];
    if let Some(host) = host {
        names.push(format!("{host}.local"));
        names.push(host);
    }
    let mut params = rcgen::CertificateParams::new(names)?;
    params.distinguished_name.push(rcgen::DnType::CommonName, "DeckStream host");
    let year = 1970
        + (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) / 31_556_952)
            as i32;
    params.not_before = rcgen::date_time_ymd(year - 1, 1, 1);
    params.not_after = rcgen::date_time_ymd(year + 20, 1, 1);
    let key = rcgen::KeyPair::generate()?;
    let cert = params.self_signed(&key)?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {dir:?}"))?;
    write_private(key_path, key.serialize_pem().as_bytes())?;
    std::fs::write(cert_path, cert.pem()).with_context(|| format!("writing {cert_path:?}"))?;
    log::info!("Made a certificate for the browser server: {cert_path:?}");
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(path).and_then(|mut f| f.write_all(bytes)).with_context(|| format!("writing {path:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_and_reloads_its_certificate() {
        let dir = std::env::temp_dir().join(format!("ds-web-tls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        acceptor(&dir).unwrap();
        let first = std::fs::read(dir.join("web-cert.pem")).unwrap();
        acceptor(&dir).unwrap();
        assert_eq!(std::fs::read(dir.join("web-cert.pem")).unwrap(), first, "kept, not remade");
        let mode =
            std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(dir.join("web-key.pem")).unwrap().permissions());
        assert_eq!(mode & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }
}
