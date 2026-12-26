//! Nexo 的共享领域类型。

use std::{
    sync::{Arc, LazyLock},
    time::{SystemTime, UNIX_EPOCH},
};

pub mod config;
pub mod enrollment;
pub mod telemetry;

pub use enrollment::{EnrollmentError, EnrollmentStatus, EnrollmentToken, PendingEnrollment};

/// 各进程显式选择同一套算法，避免依赖特性或初始化顺序改变 TLS 配置。
pub fn tls_provider() -> Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: LazyLock<Arc<rustls::crypto::CryptoProvider>> =
        LazyLock::new(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
    Arc::clone(&PROVIDER)
}

pub fn tls_client_builder() -> rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier> {
    rustls::ClientConfig::builder_with_provider(tls_provider())
        .with_safe_default_protocol_versions()
        .expect("AWS-LC 应支持默认 TLS 协议版本")
}

pub fn tls_server_builder() -> rustls::ConfigBuilder<rustls::ServerConfig, rustls::WantsVerifier> {
    rustls::ServerConfig::builder_with_provider(tls_provider())
        .with_safe_default_protocol_versions()
        .expect("AWS-LC 应支持默认 TLS 协议版本")
}

/// 使用内置公共 CA，避免各平台的本机证书改变信任范围。
pub fn http_client_builder() -> reqwest::ClientBuilder {
    static PUBLIC_TLS: LazyLock<rustls::ClientConfig> = LazyLock::new(|| {
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let mut tls = tls_client_builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        // reqwest 接收预配 TLS 时由调用方提供 ALPN，保留 HTTP/1.1 Upgrade 行为。
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        tls
    });
    reqwest::Client::builder().tls_backend_preconfigured(PUBLIC_TLS.clone())
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}
