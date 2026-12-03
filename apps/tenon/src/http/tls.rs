use std::{fs::File, io::Read, sync::Arc};
use tenon_runtime::config::Server;
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        crypto::ring,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
};

pub(super) struct Tls {
    pub origin: String,
    pub authority: String,
    pub acceptor: TlsAcceptor,
}
pub(super) fn load(server: Option<&Server>) -> Result<Option<Tls>, (u8, String)> {
    let Some(server) = server else {
        return Ok(None);
    };
    if server.mode.as_deref() != Some("self_hosted") {
        if server.tls_cert.is_some() || server.tls_key_ref.is_some() {
            return Err((2, "select self_hosted mode for TLS".into()));
        }
        return Ok(None);
    }
    let origin = server
        .public_origin
        .as_deref()
        .ok_or((2, "set public_origin to the public HTTPS origin".into()))?;
    let authority = super::super::auth::https_authority(origin).ok_or((
        2,
        "public_origin must be an exact HTTPS origin without a path".into(),
    ))?;
    let cert = server
        .tls_cert
        .as_ref()
        .ok_or((2, "configure tls_cert for self_hosted mode".into()))?;
    let key_ref = server
        .tls_key_ref
        .as_ref()
        .ok_or((2, "configure tls_key_ref for self_hosted mode".into()))?;
    let invalid = || (2, "invalid TLS certificate chain or private key".into());
    let mut pem = Vec::new();
    File::open(cert)
        .and_then(|f| f.take(1024 * 1024 + 1).read_to_end(&mut pem))
        .map_err(|_| invalid())?;
    if pem.len() > 1024 * 1024 {
        return Err(invalid());
    }
    let chain = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid())?;
    let key = std::env::var(format!("TENON_SECRET_{}", key_ref.to_ascii_uppercase()))
        .map_err(|_| (3, "missing configured TLS key secret".to_owned()))?;
    let key = PrivateKeyDer::from_pem_slice(key.as_bytes()).map_err(|_| invalid())?;
    let mut config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|_| invalid())?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|_| invalid())?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Some(Tls {
        origin: origin.into(),
        authority,
        acceptor: TlsAcceptor::from(Arc::new(config)),
    }))
}
