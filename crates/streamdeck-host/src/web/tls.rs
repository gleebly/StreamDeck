//! The browser server's certificate: made once, self-signed, kept next to the pairing key. Browsers warn about it
//! once; installing `web-cert.pem` as trusted on the device removes the warning for good.

use anyhow::{Context, Result};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::Arc;

pub fn acceptor(dir: &Path) -> Result<tokio_rustls::TlsAcceptor> {
    let cert_path = dir.join("web-cert.pem");
    let key_path = dir.join("web-key.pem");
    // Keep concurrent starts in this process from interleaving publication of two pairs.
    static PUBLISH: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = PUBLISH.lock().unwrap_or_else(|e| e.into_inner());
    let certified = match load_pair(&cert_path, &key_path) {
        Ok(certified) => certified,
        Err(_) => {
            create(&cert_path, &key_path, local_addresses())?;
            load_pair(&cert_path, &key_path)?
        }
    };
    // ring rather than aws-lc, which needs cmake to build. ring lacks only the post-quantum key exchange, which is
    // why rustls marks it deprecated; a stream on the local network does not need that.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let resolver = rustls::sign::SingleCertAndKey::from(certified);
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(resolver));
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

fn load_pair(cert_path: &Path, key_path: &Path) -> Result<rustls::sign::CertifiedKey> {
    let certs = CertificateDer::pem_file_iter(cert_path)
        .with_context(|| format!("reading {cert_path:?}"))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("reading {cert_path:?}"))?;
    let key = PrivateKeyDer::from_pem_file(key_path).with_context(|| format!("reading {key_path:?}"))?;
    let signing_key = rustls::crypto::ring::sign::any_supported_type(&key)?;
    let certified = rustls::sign::CertifiedKey::new(certs, signing_key);
    certified
        .keys_match()
        .context("the browser server's certificate does not fit its key")?;
    Ok(certified)
}

fn local_addresses() -> Vec<IpAddr> {
    // The live advertisement also contains UPnP addresses. Read local interfaces
    // directly and reuse discovery's exclusion of outbound-only VPNs.
    let mut head = std::ptr::null_mut();
    // SAFETY: getifaddrs initializes the list on success.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Vec::new();
    }
    let mut addresses = Vec::new();
    let mut cursor = head;
    while !cursor.is_null() {
        // SAFETY: the node, name, and address belong to the list until freeifaddrs.
        let (entry, name) = unsafe { (&*cursor, std::ffi::CStr::from_ptr((*cursor).ifa_name)) };
        cursor = entry.ifa_next;
        if entry.ifa_addr.is_null()
            || entry.ifa_flags & libc::IFF_UP as libc::c_uint == 0
            || crate::network::is_vpn_iface(&name.to_string_lossy())
        {
            continue;
        }
        // SAFETY: the address family identifies the concrete sockaddr type.
        let ip = unsafe {
            match (*entry.ifa_addr).sa_family as libc::c_int {
                libc::AF_INET => {
                    let addr = entry.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned();
                    IpAddr::V4(Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes()))
                }
                libc::AF_INET6 => {
                    let addr = entry.ifa_addr.cast::<libc::sockaddr_in6>().read_unaligned();
                    IpAddr::V6(Ipv6Addr::from(addr.sin6_addr.s6_addr))
                }
                _ => continue,
            }
        };
        if !ip.is_unspecified() && !ip.is_multicast() {
            addresses.push(ip);
        }
    }
    // SAFETY: this is the original list pointer returned by getifaddrs.
    unsafe { libc::freeifaddrs(head) };
    addresses
}

fn create(cert_path: &Path, key_path: &Path, addresses: impl IntoIterator<Item = IpAddr>) -> Result<()> {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().trim_end_matches('.').to_string())
        .ok()
        .filter(|h| {
            h.split('.').all(|label| {
                !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            })
        });
    let mut names = vec!["localhost".to_string()];
    if let Some(host) = host {
        names.push(format!("{host}.local"));
        names.push(host);
    }
    let mut params = rcgen::CertificateParams::new(names)?;
    let ips: BTreeSet<_> = addresses
        .into_iter()
        .chain([IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)])
        .collect();
    params
        .subject_alt_names
        .extend(ips.into_iter().map(rcgen::SanType::IpAddress));
    params.distinguished_name.push(rcgen::DnType::CommonName, "StreamDeck host");
    let year = 1970
        + (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
            / 31_556_952) as i32;
    params.not_before = rcgen::date_time_ymd(year - 1, 1, 1);
    params.not_after = rcgen::date_time_ymd(year + 20, 1, 1);
    let key = rcgen::KeyPair::generate()?;
    let cert = params.self_signed(&key)?;
    // Each rename is atomic. An interruption between them leaves a mismatch that load_pair rejects.
    crate::devices::write_private_atomic(key_path, key.serialize_pem().as_bytes())?;
    crate::devices::write_private_atomic(cert_path, cert.pem().as_bytes())?;
    log::info!("Made a certificate for the browser server: {cert_path:?}");
    Ok(())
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
        assert_eq!(
            std::fs::read(dir.join("web-cert.pem")).unwrap(),
            first,
            "kept, not remade"
        );
        let mode =
            std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(dir.join("web-key.pem")).unwrap().permissions());
        assert_eq!(mode & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn generated_certificate_has_ip_sans() {
        let dir = std::env::temp_dir().join(format!("ds-web-tls-san-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cert = dir.join("web-cert.pem");
        let supplied = ["192.0.2.10", "2001:db8::10"];
        create(&cert, &dir.join("web-key.pem"), supplied.map(|ip| ip.parse().unwrap())).unwrap();
        let der = CertificateDer::from_pem_file(cert).unwrap();
        let parsed = rustls::server::ParsedCertificate::try_from(&der).unwrap();
        for ip in ["127.0.0.1", "::1"].into_iter().chain(supplied) {
            let name = rustls::pki_types::ServerName::IpAddress(ip.parse::<IpAddr>().unwrap().into());
            rustls::client::verify_server_name(&parsed, &name).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn repairs_incomplete_and_mismatched_pairs() {
        let dir = std::env::temp_dir().join(format!("ds-web-tls-repair-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cert = dir.join("web-cert.pem");
        let key = dir.join("web-key.pem");
        acceptor(&dir).unwrap();

        std::fs::write(&cert, b"-----BEGIN CERTIFICATE-----\n").unwrap();
        assert!(load_pair(&cert, &key).is_err());
        acceptor(&dir).unwrap();
        load_pair(&cert, &key).unwrap();

        let old_cert = std::fs::read(&cert).unwrap();
        std::fs::remove_file(&key).unwrap();
        acceptor(&dir).unwrap();
        load_pair(&cert, &key).unwrap();

        std::fs::write(&cert, old_cert).unwrap();
        assert!(load_pair(&cert, &key).is_err());
        acceptor(&dir).unwrap();
        load_pair(&cert, &key).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
