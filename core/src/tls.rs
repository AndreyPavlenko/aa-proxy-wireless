//! rustls sessions for both proxy sides over in-memory buffers.
// Ported from aa-proxy-rs ssl_rustls.rs (Copyright (C) Mariusz Białończyk and aa-proxy-rs contributors), GPL-2.0-only.

use crate::Result;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::Resumption;
use rustls::crypto::{aws_lc_rs, CryptoProvider};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::NoServerSessionStorage;
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::version::TLS12;
use rustls::{
    ClientConfig, ClientConnection, Connection, DigitallySignedStruct, DistinguishedName, Error,
    ServerConfig, ServerConnection, SignatureScheme,
};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::sync::Arc;

/// Accepts any peer certificate: AA peers use self-signed, often X.509 v1, certificates.
#[derive(Debug)]
struct AnyCert(Arc<CryptoProvider>);

impl AnyCert {
    fn schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

impl ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.schemes()
    }
}

impl ClientCertVerifier for AnyCert {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.schemes()
    }
}

/// Loads `<prefix>_cert.pem`/`<prefix>_key.pem`. A resolver (not `with_single_cert`) skips
/// rustls certificate validation, which rejects v1 certificates.
fn identity(provider: &CryptoProvider, dir: &Path, prefix: &str) -> Result<Arc<SingleCertAndKey>> {
    let cert = dir.join(format!("{prefix}_cert.pem"));
    let key = dir.join(format!("{prefix}_key.pem"));
    let cert =
        CertificateDer::from_pem_file(&cert).map_err(|e| format!("{}: {e}", cert.display()))?;
    let key = PrivateKeyDer::from_pem_file(&key).map_err(|e| format!("{}: {e}", key.display()))?;
    let key = provider.key_provider.load_private_key(key)?;
    Ok(Arc::new(CertifiedKey::new(vec![cert], key).into()))
}

fn unlimited(conn: impl Into<Connection>) -> Connection {
    let mut conn = conn.into();
    // Frames are flushed right after each write; the default 64 KiB cap could truncate a write.
    conn.set_buffer_limit(None);
    conn
}

/// Car-facing session: we are the phone, i.e. the TLS server (md_cert.pem, md_key.pem).
pub fn server(dir: &Path) -> Result<Connection> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let id = identity(&provider, dir, "md")?;
    let mut cfg = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&TLS12])?
        .with_client_cert_verifier(Arc::new(AnyCert(provider)))
        .with_cert_resolver(id);
    // Peers may try to resume sessions rustls cannot honour.
    cfg.session_storage = Arc::new(NoServerSessionStorage {});
    Ok(unlimited(ServerConnection::new(Arc::new(cfg))?))
}

/// Phone-facing session: we are the head unit, i.e. the TLS client (hu_cert.pem, hu_key.pem).
pub fn client(dir: &Path) -> Result<Connection> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let id = identity(&provider, dir, "hu")?;
    let mut cfg = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&TLS12])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCert(provider)))
        .with_client_cert_resolver(id);
    cfg.resumption = Resumption::disabled();
    Ok(unlimited(ClientConnection::new(
        Arc::new(cfg),
        ServerName::try_from("android.auto")?,
    )?))
}

/// Feeds TLS records from `data`; appends any decrypted plaintext to `out`.
pub fn read(conn: &mut Connection, mut data: &[u8], out: &mut Vec<u8>) -> Result<()> {
    while !data.is_empty() {
        conn.read_tls(&mut data)?;
        conn.process_new_packets()?;
        if let Err(e) = conn.reader().read_to_end(out) {
            if e.kind() != ErrorKind::WouldBlock {
                return Err(e.into());
            }
        }
    }
    Ok(())
}

/// Encrypts `data`, appending the records to `out`.
pub fn encrypt(conn: &mut Connection, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
    conn.writer().write_all(data)?;
    flush(conn, out)
}

/// Appends all pending TLS records to `out`.
pub fn flush(conn: &mut Connection, out: &mut Vec<u8>) -> Result<()> {
    while conn.wants_write() {
        conn.write_tls(out)?;
    }
    Ok(())
}
