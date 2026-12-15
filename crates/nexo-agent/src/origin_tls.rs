//! 回源 TLS 配置按服务独立生效，不影响 Agent 与 Server 的身份认证。

use anyhow::{Context, Result};
use nexo_protocol::TunnelDesiredState;
use nexo_tunnel::identity;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// 按完整服务快照隔离 TLS 会话票据。地址、SNI、CA、验证模式或修订变化时不得复用。
/// 小容量短期缓存避免每次视频拖动都从磁盘重读根证书；失败配置不缓存。
struct CachedOrigin {
    tunnel: TunnelDesiredState,
    created: Instant,
    config: Arc<rustls::ClientConfig>,
}

pub fn shared_config(tunnel: &TunnelDesiredState) -> Result<Arc<rustls::ClientConfig>> {
    static CACHE: Mutex<VecDeque<CachedOrigin>> = Mutex::new(VecDeque::new());
    let cached = || CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = cached()
        .iter()
        .find(|e| e.tunnel == *tunnel && e.created.elapsed() < Duration::from_secs(60))
    {
        return Ok(entry.config.clone());
    }
    let config = Arc::new(client_config(tunnel)?);
    let mut entries = cached();
    entries.retain(|entry| {
        entry.tunnel.tunnel_id != tunnel.tunnel_id
            && entry.created.elapsed() < Duration::from_secs(60)
    });
    entries.truncate(31);
    entries.push_front(CachedOrigin {
        tunnel: tunnel.clone(),
        created: Instant::now(),
        config: config.clone(),
    });
    Ok(config)
}

pub fn client_config(tunnel: &TunnelDesiredState) -> Result<rustls::ClientConfig> {
    let builder = rustls::ClientConfig::builder();
    match tunnel
        .origin_tls_verification
        .as_deref()
        .unwrap_or("system")
    {
        "insecure_skip_verify" => Ok(builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(SkipOriginVerification(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))))
            .with_no_client_auth()),
        mode => {
            let roots = match mode {
                "custom_ca" => identity::roots(
                    tunnel
                        .origin_ca_pem
                        .as_deref()
                        .context("本地 HTTPS 缺少自定义 CA")?,
                )?,
                "system" => {
                    let mut roots = rustls::RootCertStore::empty();
                    let native = rustls_native_certs::load_native_certs();
                    for cert in native.certs {
                        roots.add(cert)?;
                    }
                    anyhow::ensure!(
                        !roots.is_empty(),
                        "无法加载系统 CA，不能验证本地 HTTPS 证书"
                    );
                    roots
                }
                _ => anyhow::bail!("本地 HTTPS 证书校验方式不受支持"),
            };
            Ok(builder.with_root_certificates(roots).with_no_client_auth())
        }
    }
}

/// 仅用于用户明确选择跳过验证的 HTTPS 回源；不验证来源和名称，但仍验证 TLS 握手签名。
#[derive(Debug)]
struct SkipOriginVerification(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for SkipOriginVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
