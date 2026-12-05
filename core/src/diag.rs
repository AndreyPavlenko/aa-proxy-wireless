//! Diagnostics: X.509 summaries and channel-0 control-message decode.
//! Metadata only (no payloads, no keys); verbose output is gated behind the diag flag.

use crate::protos::AuthResponse;
use crate::protos::ControlMessageType::MESSAGE_AUTH_COMPLETE;
use log::info;
use protobuf::Message;
use rustls::Connection;
use std::path::Path;

const AUTH_COMPLETE: u16 = MESSAGE_AUTH_COMPLETE as u16;

/// Reads a big-endian u16 at `i`, if present.
pub fn be16(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]))
}

// --- X.509 (DER) summary -------------------------------------------------------------------------

/// One DER TLV: returns (tag, content, rest). Supports short and long definite lengths.
fn tlv(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *b.first()?;
    let l0 = *b.get(1)? as usize;
    let (len, hdr) = if l0 < 0x80 {
        (l0, 2)
    } else {
        let n = l0 & 0x7f;
        if n == 0 || n > 4 {
            return None;
        }
        let mut len = 0usize;
        for i in 0..n {
            len = (len << 8) | *b.get(2 + i)? as usize;
        }
        (len, 2 + n)
    };
    let end = hdr.checked_add(len)?;
    Some((tag, b.get(hdr..end)?, &b[end..]))
}

/// Collects the textual atoms (PrintableString/UTF8String/IA5String) of a Name, in order.
/// `depth` bounds the recursion on peer-supplied DER.
fn names(b: &[u8], depth: u8, out: &mut Vec<String>) {
    let mut p = b;
    while let Some((tag, content, rest)) = tlv(p) {
        match tag {
            0x0c | 0x13 | 0x16 => {
                if let Ok(s) = std::str::from_utf8(content) {
                    out.push(s.to_string());
                }
            }
            0x30 | 0x31 | 0xa0 if depth > 0 => names(content, depth - 1, out),
            _ => {}
        }
        p = rest;
    }
}

fn name_str(b: &[u8]) -> String {
    let mut v = Vec::new();
    names(b, 8, &mut v);
    v.join(",")
}

pub fn hex(b: &[u8]) -> String {
    use std::fmt::Write;
    b.iter()
        .fold(String::with_capacity(2 * b.len()), |mut s, x| {
            let _ = write!(s, "{x:02x}");
            s
        })
}

/// Human-readable summary of a certificate: version, serial, issuer/subject names, validity.
/// The validity strings are printed raw so a non-RFC5280 form (e.g. a `-0700` offset) is visible.
pub fn cert_summary(der: &[u8]) -> String {
    (|| {
        let (_, cert, _) = tlv(der)?;
        let (_, tbs, _) = tlv(cert)?;
        let (tag, head, after_head) = tlv(tbs)?;
        let (version, mut p) = if tag == 0xa0 {
            let (_, vint, _) = tlv(head)?;
            (u32::from(*vint.last().unwrap_or(&0)) + 1, after_head)
        } else {
            (1u32, tbs)
        };
        let (_, serial, rest) = tlv(p)?;
        p = rest;
        let (_, _algo, rest) = tlv(p)?;
        p = rest;
        let (_, issuer, rest) = tlv(p)?;
        p = rest;
        let (_, validity, rest) = tlv(p)?;
        p = rest;
        let (_, subject, _) = tlv(p)?;
        let (_, not_before, after_nb) = tlv(validity)?;
        let (_, not_after, _) = tlv(after_nb)?;
        Some(format!(
            "v{version} serial={} issuer=[{}] subject=[{}] notBefore={} notAfter={}",
            hex(serial),
            name_str(issuer),
            name_str(subject),
            String::from_utf8_lossy(not_before),
            String::from_utf8_lossy(not_after),
        ))
    })()
    .unwrap_or_else(|| format!("unparseable cert ({} bytes)", der.len()))
}

/// Logs the summary of the car-facing certificate we present, read from the same
/// `md_cert.pem` that `tls::server` loads.
pub fn log_own_cert(dir: &Path) {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::CertificateDer;
    match CertificateDer::from_pem_file(dir.join("md_cert.pem")) {
        Ok(der) => info!("own[md]: {}", cert_summary(&der)),
        Err(e) => info!("own[md]: load failed: {e}"),
    }
}

/// Logs the negotiated TLS parameters and every peer certificate of `tls`, labelled by `side`.
pub fn log_tls(side: &str, tls: &Connection) {
    let version = tls.protocol_version();
    let suite = tls.negotiated_cipher_suite().map(|s| s.suite());
    info!("{side}: TLS {version:?} {suite:?}");
    match tls.peer_certificates() {
        Some(certs) if !certs.is_empty() => {
            for (i, c) in certs.iter().enumerate() {
                info!("{side}: peer cert[{i}] {}", cert_summary(c));
            }
        }
        _ => info!("{side}: no peer certificate"),
    }
}

// --- TCP state -----------------------------------------------------------------------------------

/// Kernel TCP state of `sock`, if available; rto and rtt in us, last_* in ms.
#[cfg(any(target_os = "android", target_os = "linux"))]
pub fn tcp_info(sock: &impl std::os::fd::AsRawFd) -> Option<String> {
    // libc has no tcp_info for Android; the offsets below are stable kernel ABI.
    let mut buf = [0u32; 64];
    let mut len = size_of_val(&buf) as libc::socklen_t;
    // SAFETY: `sock` keeps the fd open; `buf` is writable for `len` bytes, the kernel writes at most that many.
    let rc = unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if rc != 0 || len < 72 {
        return None;
    }
    let u8_at = |i: usize| buf[i / 4].to_ne_bytes()[i % 4];
    let u32_at = |i: usize| buf[i / 4];
    Some(format!(
        "retransmits={} backoff={} rto={} unacked={} lost={} retrans={} last_data_sent={} last_data_recv={} last_ack_recv={} rtt={}",
        u8_at(2),
        u8_at(4),
        u32_at(8),
        u32_at(24),
        u32_at(32),
        u32_at(36),
        u32_at(44),
        u32_at(52),
        u32_at(56),
        u32_at(68),
    ))
}

#[cfg(not(any(target_os = "android", target_os = "linux")))]
pub fn tcp_info<T>(_: &T) -> Option<String> {
    None
}

// --- channel-0 control-message decode ------------------------------------------------------------

/// Returns the `AuthResponse.status` iff `plain` is a decodable channel-0 AUTH_COMPLETE message.
pub fn auth_status(plain: &[u8]) -> Option<i32> {
    if be16(plain, 0)? != AUTH_COMPLETE {
        return None;
    }
    AuthResponse::parse_from_bytes(plain.get(2..)?)
        .ok()
        .map(|a| a.status())
}

/// Logs the type of a channel-0 control message that [auth_status] did not decode.
pub fn log_control(side: &str, plain: &[u8]) {
    match be16(plain, 0) {
        Some(id) => info!("{side}: channel 0 control message type {id}"),
        None => info!(
            "{side}: channel 0 message too short ({} bytes)",
            plain.len()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::CertificateDer;

    #[test]
    fn summarizes_x509() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/md_cert.pem");
        let der = CertificateDer::from_pem_file(path).unwrap();
        let s = cert_summary(&der);
        assert!(
            s.starts_with("v3 serial=09a22165f4b0fb43cce95c533952026a0878a651"),
            "{s}"
        );
        assert!(
            s.contains("issuer=[md-test]") && s.contains("subject=[md-test]"),
            "{s}"
        );
        assert!(s.contains("notBefore=261119225048Z"), "{s}");
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    #[test]
    fn reads_tcp_info() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let _s = l.accept().unwrap();
        let info = tcp_info(&c).unwrap();
        assert!(info.contains("rto="), "{info}");
    }

    #[test]
    fn unparseable_cert_is_reported() {
        assert_eq!(cert_summary(&[1, 2, 3]), "unparseable cert (3 bytes)");
    }
}
