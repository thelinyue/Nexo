//! Agent 持久化设备身份，通过 mTLS 接收完整服务配置，并以 Yamux 承载真实双向流量。
//! 公网 HTTPS 在 Caddy 终止；本地 HTTPS 默认验证身份，仅在服务明确配置时跳过验证。
use anyhow::{Context, Result};
use clap::Parser;
use futures_util::StreamExt;
use nexo_protocol::{
    AgentControlMessage, AgentEnrollmentPollRequest, AgentEnrollmentRequest,
    AgentEnrollmentResponse, ServerControlMessage, TunnelApplyResult, TunnelDataEndpoint,
    TunnelDesiredState,
};
use nexo_tunnel::control_diagnostics::ControlDiagnostics;
use nexo_tunnel::identity::{self, MAX_CONTROL_FRAME, SERVER_NAME};
use rcgen::{CertificateParams, KeyPair};
use serde::{Deserialize, Serialize};
use std::{env, fs, path::PathBuf, sync::Arc, time::Duration};
use tokio::{net::TcpStream, sync::watch, task::JoinSet};
use tokio_rustls::TlsConnector;
use tokio_util::codec::{FramedRead, LinesCodec};
mod certificate;
mod direct;
mod network;
mod node_budget;
mod nodes;
#[cfg(test)]
mod origin_tests;
mod origin_tls;
mod reliable;
mod udp;

#[derive(Parser)]
#[command(
    name = "nexo-agent",
    about = "Nexo 内网穿透客户端",
    disable_help_flag = true,
    override_usage = "nexo-agent [选项]",
    help_template = "{about}\n\n用法：{usage}\n\n选项：\n{options}"
)]
struct Cli {
    #[arg(short = 'h', long = "help", action = clap::ArgAction::Help, help = "显示帮助信息")]
    _help: Option<bool>,
    /// 数据目录；默认 ./data/nexo-agent，保存设备身份及连接配置。
    #[arg(long, default_value = "./data/nexo-agent", hide_default_value = true)]
    data_dir: PathBuf,
    /// 配置文件路径，默认读取数据目录中的 agent.toml。
    #[arg(long)]
    config: Option<PathBuf>,
    /// 使用一次性恢复凭证，成功保存身份后退出。
    #[arg(long)]
    recover_identity: bool,
    /// 仅供显式恢复身份操作，不覆盖普通启动配置。
    #[arg(long, requires = "recover_identity")]
    enrollment_token: Option<String>,
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn localized_help_and_existing_recovery_arguments_parse_without_panicking() {
        let help = Cli::try_parse_from(["nexo-agent", "--help"]).err().unwrap();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        let text = help.to_string();
        assert!(text.contains("用法：nexo-agent [选项]"));
        assert!(text.contains("显示帮助信息"));
        assert!(text.contains("保存设备身份及连接配置"));
        let cli = Cli::try_parse_from([
            "nexo-agent",
            "--data-dir",
            "./existing",
            "--config",
            "./existing/agent.toml",
            "--recover-identity",
            "--enrollment-token",
            "recovery-test",
        ])
        .unwrap();
        assert!(cli.recover_identity);
        assert_eq!(cli.data_dir, PathBuf::from("./existing"));
        assert_eq!(cli.enrollment_token.as_deref(), Some("recovery-test"));
    }
}

/// TOML 保存连接参数，容器部署可用三个非空环境变量逐项覆盖；操作标志和版本来自本次运行。
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    server_url: String,
    enrollment_token: String,
    device_name: String,
    control_endpoint: String,
    tunnel_endpoint: String,
    udp_endpoint: String,
    stream_transport: nexo_protocol::transport::Mode,
    caddy_binary: PathBuf,
    #[serde(skip)]
    recover_identity: bool,
    #[serde(skip)]
    agent_version: String,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            server_url: String::new(),
            enrollment_token: String::new(),
            device_name: "Nexo 设备".into(),
            control_endpoint: String::new(),
            tunnel_endpoint: String::new(),
            udp_endpoint: String::new(),
            stream_transport: Default::default(),
            caddy_binary: PathBuf::from("caddy"),
            recover_identity: false,
            agent_version: env!("CARGO_PKG_VERSION").into(),
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct DeviceIdentity {
    server_url: String,
    device_id: String,
    certificate_pem: String,
    ca_pem: String,
    key_pem: String,
    #[serde(default)]
    pending_key: Option<EnrollmentKey>,
    #[serde(default)]
    renewal_retry: identity::RenewalRetry,
}
#[derive(Clone, Serialize, Deserialize)]
struct EnrollmentKey {
    key_pem: String,
    csr_pem: String,
}
#[derive(Clone, PartialEq, Eq)]
struct Desired {
    nodes: Vec<nexo_protocol::nodes::AgentNode>,
    udp_endpoint: Option<TunnelDataEndpoint>,
    endpoint: TunnelDataEndpoint,
    tunnels: Vec<TunnelDesiredState>,
}

#[tokio::main]
async fn main() -> Result<()> {
    // 与 Server 使用相同的本地时间和 UTC 偏移格式，遵循容器 TZ 或宿主机时区。
    tracing_subscriber::fmt()
        .with_timer(tracing_subscriber::fmt::time::ChronoLocal::new(
            "%Y-%m-%d %H:%M:%S%.3f %:z".into(),
        ))
        .with_target(false)
        .compact()
        .init();
    let cli = Cli::parse();
    let directory = nexo_core::config::absolute(&cli.data_dir)?;
    let path =
        nexo_core::config::absolute(&cli.config.unwrap_or_else(|| directory.join("agent.toml")))?;
    let mut config: Config =
        nexo_core::config::load(&path, include_str!("../../../config/agent.toml"))?;
    if config.caddy_binary.components().count() > 1 && config.caddy_binary.is_relative() {
        config.caddy_binary = path
            .parent()
            .context("配置目录无效")?
            .join(&config.caddy_binary);
    }
    // Compose 和 docker run 直接传入连接参数，无需 Shell 预先写文件。
    // 空值沿用 TOML，非空值仅作用于本次启动，不覆盖配置文件或已有设备身份。
    for (name, target) in [
        ("NEXO_SERVER_URL", &mut config.server_url),
        ("NEXO_ENROLLMENT_TOKEN", &mut config.enrollment_token),
        ("NEXO_DEVICE_NAME", &mut config.device_name),
    ] {
        if let Ok(value) = env::var(name) {
            if !value.is_empty() {
                *target = value;
            }
        }
    }
    anyhow::ensure!(
        !config.server_url.trim().is_empty(),
        "请设置 NEXO_SERVER_URL 和首次接入凭证 NEXO_ENROLLMENT_TOKEN，或填写 {} 中的 server_url / enrollment_token 后重启",
        path.display()
    );
    anyhow::ensure!(
        !config
            .server_url
            .chars()
            .any(|c| c.is_control() || c == '\\'),
        "server_url 不允许控制字符或反斜杠"
    );
    let url = reqwest::Url::parse(&config.server_url).context("server_url 不是有效地址")?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "server_url 必须是 HTTP/HTTPS 地址，不含账号或参数"
    );
    config.server_url = url.as_str().trim_end_matches('/').into();
    for (name, address) in [
        ("control_endpoint", &config.control_endpoint),
        ("tunnel_endpoint", &config.tunnel_endpoint),
        ("udp_endpoint", &config.udp_endpoint),
    ] {
        if !address.is_empty() {
            let parsed = reqwest::Url::parse(&format!("tcp://{address}"));
            anyhow::ensure!(
                parsed.is_ok_and(|u| u.host_str().is_some()
                    && u.port().is_some_and(|p| p > 0)
                    && u.username().is_empty()
                    && u.password().is_none()
                    && u.path().is_empty()
                    && u.query().is_none()
                    && u.fragment().is_none()),
                "{name} 必须是主机:端口"
            );
        }
    }
    config.recover_identity = cli.recover_identity;
    if let Some(token) = cli.enrollment_token {
        config.enrollment_token = token;
    }
    let mut identity = load_identity(&config, &directory)
        .await
        .with_context(|| format!("客户端初始化失败，请检查 {}", path.display()))?;
    if !config.enrollment_token.is_empty() {
        tracing::info!("身份已保存，请清除 agent.toml 或 NEXO_ENROLLMENT_TOKEN 中的接入凭证；保留服务端地址和数据目录，重启复用已有身份");
    }
    if config.recover_identity {
        tracing::info!(device_id = %identity.device_id, "设备身份已恢复，原设备 ID 和服务绑定保留；请正常启动客户端");
        return Ok(());
    }
    let address = if config.control_endpoint.is_empty() {
        endpoint_address(&config.server_url, 9890)?
    } else {
        config.control_endpoint.clone()
    };
    loop {
        let result = run_control(
            &config,
            &mut identity,
            &directory.join("identity.json"),
            &address,
        )
        .await;
        if let Err(error) = result {
            tracing::warn!("客户端控制连接结束，3 秒后重连：{error:#}");
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

/// 身份落盘后使用设备证书，共享密钥重置不影响已接入设备；响应丢失时复用原 CSR，避免生成第二个设备。
async fn load_identity(config: &Config, directory: &std::path::Path) -> Result<DeviceIdentity> {
    let path = directory.join("identity.json");
    let previous = fs::read(&path);
    let expected_device = if config.recover_identity {
        // 允许恢复损坏/丢失的文件；仍可读取时，防止把另一台设备的恢复凭证用到此目录。
        previous
            .as_ref()
            .ok()
            .and_then(|bytes| serde_json::from_slice::<DeviceIdentity>(bytes).ok())
            .map(|identity| (identity.server_url, identity.device_id))
    } else {
        None
    };
    if !config.recover_identity {
        match previous {
            Ok(bytes) => {
                let identity: DeviceIdentity =
                    serde_json::from_slice(&bytes).context("客户端身份文件损坏，请恢复备份")?;
                anyhow::ensure!(
                    identity.server_url == config.server_url,
                    "持久身份属于其他服务端，请为新服务端使用独立的客户端数据目录"
                );
                return Ok(identity);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("无法读取客户端身份"),
        }
    }
    anyhow::ensure!(
        !config.enrollment_token.trim().is_empty(),
        "请设置 NEXO_ENROLLMENT_TOKEN 或 agent.toml 中的 enrollment_token，恢复身份时需提供专用凭证"
    );
    let request_path = directory.join(if config.recover_identity {
        "recovery-key.json"
    } else {
        "enrollment-key.json"
    });
    let material: EnrollmentKey = match fs::read(&request_path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("待入网的设备私钥损坏")?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let key = KeyPair::generate()?;
            let csr = CertificateParams::new(vec!["agent.nexo".into()])?
                .serialize_request(&key)?
                .pem()?;
            let material = EnrollmentKey {
                key_pem: key.serialize_pem(),
                csr_pem: csr,
            };
            identity::write_private_file(&request_path, &serde_json::to_vec(&material)?)?;
            material
        }
        Err(error) => return Err(error).context("无法读取待入网设备私钥"),
    };
    let client = nexo_core::http_client_builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()?;
    // 新设备使用共享密钥注册；恢复操作始终使用专用凭证。
    if !config.recover_identity {
        anyhow::ensure!(
            config.enrollment_token.starts_with("nexo_join_"),
            "新设备请使用空间共享接入密钥"
        );
        let response = client
            .post(format!("{}/api/v1/agent/register", config.server_url))
            .json(&AgentEnrollmentRequest {
                token: config.enrollment_token.clone(),
                device_name: config.device_name.clone(),
                os: Some(env::consts::OS.into()),
                architecture: Some(env::consts::ARCH.into()),
                agent_version: config.agent_version.clone(),
                csr_pem: material.csr_pem.clone(),
            })
            .send()
            .await
            .context("无法连接服务端注册接口，请检查 server_url 和网络")?;
        let result: nexo_protocol::AgentRegistrationResponse =
            decode_response(response, &config.enrollment_token).await?;
        identity::client_config(
            &result.ca_certificate_pem,
            &result.certificate_pem,
            &material.key_pem,
        )?;
        anyhow::ensure!(
            identity::certificate_info(&result.certificate_pem)?.0 == result.device_id,
            "设备证书与识别码不一致"
        );
        let identity = DeviceIdentity {
            server_url: config.server_url.clone(),
            device_id: result.device_id,
            certificate_pem: result.certificate_pem,
            ca_pem: result.ca_certificate_pem,
            key_pem: material.key_pem,
            pending_key: None,
            renewal_retry: Default::default(),
        };
        identity::write_private_file(&path, &serde_json::to_vec(&identity)?)?;
        fs::remove_file(&request_path)?;
        tracing::info!(device_id = %identity.device_id, "客户端已接入，设备身份已保存");
        return Ok(identity);
    }
    let response = client
        .post(format!("{}/api/v1/agent/enroll", config.server_url))
        .json(&AgentEnrollmentRequest {
            token: config.enrollment_token.clone(),
            device_name: config.device_name.clone(),
            os: Some(env::consts::OS.into()),
            architecture: Some(env::consts::ARCH.into()),
            agent_version: config.agent_version.clone(),
            csr_pem: material.csr_pem,
        })
        .send()
        .await
        .context("无法连接服务端入网接口")?;
    let first: AgentEnrollmentResponse =
        decode_response(response, &config.enrollment_token).await?;
    if config.recover_identity {
        let target = first
            .device_id
            .as_ref()
            .context("这不是设备恢复凭证，请从原设备的详情页生成恢复凭证")?;
        if let Some((server, device)) = expected_device {
            anyhow::ensure!(
                server == config.server_url && &device == target,
                "恢复凭证与此目录保存的原设备不一致，请核对服务端和客户端"
            );
        }
    } else {
        anyhow::ensure!(
            first.device_id.is_none(),
            "这是设备恢复凭证，请使用 --recover-identity 完成恢复"
        );
    }
    tracing::info!("已提交入网申请，等待管理员批准");
    loop {
        let response = client
            .post(format!(
                "{}/api/v1/agent/enroll/{}/poll",
                config.server_url, first.enrollment_id
            ))
            .json(&AgentEnrollmentPollRequest {
                token: config.enrollment_token.clone(),
            })
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!("无法查询审批结果：{error}");
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
        };
        let result: nexo_protocol::AgentEnrollmentPollResponse =
            decode_response(response, &config.enrollment_token).await?;
        match result.status {
            nexo_core::EnrollmentStatus::Approved => {
                if config.recover_identity {
                    anyhow::ensure!(
                        result.device_id == first.device_id,
                        "恢复结果的设备 ID 与申请不一致"
                    );
                }
                let identity = DeviceIdentity {
                    server_url: config.server_url.clone(),
                    device_id: result.device_id.context("批准响应缺少设备 ID")?,
                    certificate_pem: result.certificate_pem.context("批准响应缺少设备证书")?,
                    ca_pem: result.ca_certificate_pem.context("批准响应缺少 CA")?,
                    key_pem: material.key_pem,
                    pending_key: None,
                    renewal_retry: Default::default(),
                };
                // 写入前检查证书与本机私钥匹配，不能把另一台 Agent 的身份当成成功。
                identity::client_config(
                    &identity.ca_pem,
                    &identity.certificate_pem,
                    &identity.key_pem,
                )?;
                anyhow::ensure!(
                    identity::certificate_info(&identity.certificate_pem)?.0 == identity.device_id,
                    "批准证书与设备 ID 不一致，未替换本机身份"
                );
                identity::write_private_file(&path, &serde_json::to_vec(&identity)?)?;
                fs::remove_file(&request_path)?;
                return Ok(identity);
            }
            nexo_core::EnrollmentStatus::Pending
            | nexo_core::EnrollmentStatus::AwaitingApproval => {}
            _ => anyhow::bail!("入网无法继续：{}", result.message),
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}
async fn decode_response<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
    token: &str,
) -> Result<T> {
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        let safe = body.replace(token, "[凭据已隐藏]");
        anyhow::bail!(
            "服务端拒绝入网请求（HTTP {status}）：{}",
            safe.chars().take(512).collect::<String>()
        );
    }
    serde_json::from_str(&body).context("服务端入网响应格式无效")
}
fn endpoint_address(url: &str, port: u16) -> Result<String> {
    let url = reqwest::Url::parse(url).context("服务端 URL 无效")?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https"),
        "服务端 URL 必须使用 HTTP 或 HTTPS"
    );
    let host = url
        .host_str()
        .context("服务端 URL 缺少主机名")?
        .trim_matches(['[', ']']);
    Ok(if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    })
}
async fn connect_tls(
    connector: &TlsConnector,
    endpoint: &TunnelDataEndpoint,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let stream = tokio::time::timeout(
        Duration::from_secs(10),
        TcpStream::connect(&endpoint.address),
    )
    .await
    .context("连接服务端超时")??;
    nexo_tunnel::configure_tunnel_tcp_keepalive(&stream)?;
    let name = rustls::pki_types::ServerName::try_from(endpoint.server_name.clone())
        .context("服务端 TLS 名称无效")?;
    Ok(
        tokio::time::timeout(Duration::from_secs(10), connector.connect(name, stream))
            .await
            .context("服务端 mTLS 握手超时")??,
    )
}

async fn run_control(
    config: &Config,
    identity: &mut DeviceIdentity,
    identity_path: &std::path::Path,
    address: &str,
) -> Result<()> {
    let device = identity.device_id.clone();
    let connector = TlsConnector::from(identity::client_config(
        &identity.ca_pem,
        &identity.certificate_pem,
        &identity.key_pem,
    )?);
    let stream = connect_tls(
        &connector,
        &TunnelDataEndpoint {
            address: address.into(),
            server_name: SERVER_NAME.into(),
        },
    )
    .await?;
    let peer = stream.get_ref().0.peer_addr()?;
    let local = stream.get_ref().0.local_addr()?;
    let mut diagnostics = ControlDiagnostics::default();
    let result: Result<()> = async {
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = FramedRead::new(read, LinesCodec::new_with_max_length(MAX_CONTROL_FRAME));
    diagnostics.send(
        &mut write,
        &AgentControlMessage::Hello {
            capabilities: vec![nexo_protocol::direct::CAPABILITY.into(),nexo_protocol::nodes::CAPABILITY.into(),nexo_protocol::transport::CAPABILITY.into()],
            device_id: device.clone(),
            agent_version: config.agent_version.clone(),
        },
    )
    .await?;
    let fallback = TunnelDataEndpoint {
        address: if config.tunnel_endpoint.is_empty() {
            endpoint_address(&config.server_url, 9891)?
        } else {
            config.tunnel_endpoint.clone()
        },
        server_name: SERVER_NAME.into(),
    };
    let (desired, receiver) = watch::channel(Desired {
        nodes: Vec::new(),
        udp_endpoint: None,
        endpoint: fallback.clone(),
        tunnels: Vec::new(),
    });
    let mut data_tasks = JoinSet::new();
    let (mode,mode_rx)=watch::channel(config.stream_transport);
    let network=network::Network::new(mode_rx);
    let mut report_enabled=false;
    let mut report_tick=tokio::time::interval(Duration::from_secs(5));
    report_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let (budget_requests,mut budget_queue)=tokio::sync::mpsc::channel::<node_budget::Request>(64);
    let (budget_reports,mut usage_queue)=tokio::sync::mpsc::unbounded_channel();
    let budgets=node_budget::Client{requests:budget_requests,reports:budget_reports};
    let mut budget_pending=std::collections::HashMap::new(); let mut budget_sequence=0u64;
    let (connectors, connector_updates) = watch::channel(connector);
    let mut probes = JoinSet::new();
    let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
    let mut target_checks = tokio::time::interval(Duration::from_secs(10));
    let deadline = tokio::time::sleep(Duration::from_secs(45));
    tokio::pin!(deadline);
    let mut accepted = false;
    let mut last_heartbeat:Option<tokio::time::Instant>=None;
    let mut renewal_deadline: Option<i64> = None;
    loop {
        tokio::select! {
            Some(report)=usage_queue.recv()=>{tokio::time::timeout_at(deadline.deadline(), diagnostics.send(&mut write,&report)).await.context("管理控制通道发送超时，停止转发")??;},
            Some(request)=budget_queue.recv()=>{
                for _ in 0..64 { let Ok(report)=usage_queue.try_recv() else {break;}; tokio::time::timeout_at(deadline.deadline(), diagnostics.send(&mut write,&report)).await.context("管理控制通道发送超时，停止转发")??; }
                budget_pending.retain(|_,reply:&mut node_budget::Reply|!reply.is_closed());
                if request.reply.is_closed()||budget_pending.len()>=256{continue;}
                budget_sequence=budget_sequence.wrapping_add(1);
                tokio::time::timeout_at(deadline.deadline(), diagnostics.send(&mut write,&AgentControlMessage::NodeBudget{request_id:budget_sequence,node_id:request.node,service_id:request.service,revision:request.revision,bytes:request.bytes})).await.context("管理控制通道发送超时，停止转发")??;
                budget_pending.insert(budget_sequence,request.reply);
            },
            _ = &mut deadline => anyhow::bail!("服务端控制响应超时（45 秒）"),
            _ = target_checks.tick(), if accepted && !desired.borrow().nodes.is_empty() && probes.is_empty() => {
                probes.spawn(probe_origin_snapshot(desired.borrow().tunnels.clone()));
            },
            _=report_tick.tick(),if report_enabled=>{
                let report=network.report(config.stream_transport);
                tokio::time::timeout_at(deadline.deadline(),diagnostics.send(&mut write,&AgentControlMessage::TransportReport{report})).await??;
            },
            _ = heartbeat.tick(), if accepted => {
                last_heartbeat=Some(tokio::time::Instant::now());
                tokio::time::timeout_at(deadline.deadline(), diagnostics.send(&mut write,&AgentControlMessage::Heartbeat { device_id: device.clone(),agent_version:config.agent_version.clone() })).await.context("管理控制通道发送超时，停止转发")??;
                let now = certificate::now();
                if renewal_deadline.is_some_and(|deadline| deadline <= now) {
                    renewal_deadline = None;
                    let report = certificate::failed(identity,identity_path,"等待续签响应超时",None);
                    tokio::time::timeout_at(deadline.deadline(), diagnostics.send(&mut write,&report)).await.context("管理控制通道发送超时，停止转发")??;
                }
                if renewal_deadline.is_none() {
                    match certificate::request(identity,identity_path,now) {
                        Ok(Some(message)) => { renewal_deadline = Some(now + 30); tokio::time::timeout_at(deadline.deadline(), diagnostics.send(&mut write,&message)).await.context("管理控制通道发送超时，停止转发")??; }
                        Ok(None) => {},
                        Err(error) => {
                            let report = certificate::failed(identity,identity_path,&format!("准备设备续签失败：{error:#}"),None);
                            tokio::time::timeout_at(deadline.deadline(), diagnostics.send(&mut write,&report)).await.context("管理控制通道发送超时，停止转发")??;
                        }
                    }
                }
            },
            Some(result) = probes.join_next(), if !probes.is_empty() => {
                if let Ok((checked, results)) = result {
                    let results = current_origin_reports(&checked, results, &desired.borrow().tunnels);
                    tokio::time::timeout_at(deadline.deadline(), diagnostics.send(&mut write,&AgentControlMessage::TunnelApplyReport { results })).await.context("管理控制通道发送超时，停止转发")??;
                }
            },
            Some(result) = data_tasks.join_next(), if !data_tasks.is_empty() => { result?; anyhow::bail!("数据连接任务意外停止"); },
            incoming = lines.next() => {
                let line = incoming.context("服务端控制通道已关闭")??;
                diagnostics.received();
                deadline.as_mut().reset(tokio::time::Instant::now()+Duration::from_secs(45));
                let message=serde_json::from_str::<ServerControlMessage>(&line)?;
                if let ServerControlMessage::HelloAccepted{capabilities,stream_transport,..}=&message {
                    report_enabled=capabilities.iter().any(|v|v==nexo_protocol::transport::CAPABILITY);
                    if report_enabled {mode.send_replace(stream_transport.unwrap_or(config.stream_transport));}
                }
                match message {
                    ServerControlMessage::TransportSettings{mode:requested}=>{
                        anyhow::ensure!(report_enabled,"传输策略未协商");
                        mode.send_if_modified(|old|{let next=requested.unwrap_or(config.stream_transport);let changed=*old!=next;*old=next;changed});
                        report_tick.reset_after(Duration::from_millis(300));
                    },
                    ServerControlMessage::HelloAccepted { nodes,tunnels,tunnel_endpoint,udp_endpoint,capabilities,.. } | ServerControlMessage::HeartbeatAck { nodes,tunnels,tunnel_endpoint,udp_endpoint,capabilities,.. } => {
                        let periodic_check = !accepted || last_heartbeat.is_some();
                        if let Some(started)=last_heartbeat.take(){let _=budgets.reports.send(AgentControlMessage::NodeLatency{node_id:"local".into(),rtt_ms:started.elapsed().as_millis().clamp(1,30000) as u32});}
                        let checks = origin_checks(&desired.borrow().tunnels, &tunnels, periodic_check);
                        let next = Desired { nodes,udp_endpoint: udp_endpoint.map(|mut endpoint| { if endpoint.address.is_empty() { endpoint.address = if config.udp_endpoint.is_empty() { fallback.address.clone() } else { config.udp_endpoint.clone() }; } endpoint }), endpoint: tunnel_endpoint.unwrap_or_else(||fallback.clone()),tunnels:tunnels.clone() };
                        if *desired.borrow() != next { desired.send_replace(next); }
                        if !accepted {
                            accepted=true;
                            data_tasks.spawn(run_data(connector_updates.clone(),receiver.clone(),None,network.clone()));
                            data_tasks.spawn(nodes::run(connector_updates.clone(),receiver.clone(),budgets.clone(),network.clone()));
                            data_tasks.spawn(udp::run(connector_updates.clone(),receiver.clone()));
                            if capabilities.iter().any(|c|c==nexo_protocol::direct::CAPABILITY) { data_tasks.spawn(direct::run(config.caddy_binary.clone(),identity_path.parent().context("身份目录无效")?.join("direct"),connector_updates.clone(),receiver.clone())); }
                        }
                        if !checks.is_empty() {
                            if periodic_check { probes.abort_all(); }
                            probes.spawn(probe_origin_snapshot(checks));
                        }
                    },
                    ServerControlMessage::NodeBudget{request_id,grant_id,bytes}=>{
                        budgets.deliver(budget_pending.remove(&request_id),grant_id,bytes);
                    },
                    ServerControlMessage::TunnelApplyAccepted { .. } => {},
                    ServerControlMessage::CertificateRenewed { certificate_pem } => {
                        renewal_deadline = None;
                        match certificate::install(identity,identity_path,&certificate_pem) {
                            Ok(connector) => {
                                connectors.send_replace(connector);
                                tokio::time::timeout_at(deadline.deadline(), diagnostics.send(&mut write,&AgentControlMessage::CertificateInstalled { certificate_pem })).await.context("管理控制通道发送超时，停止转发")??;
                                tracing::info!("设备证书已续签并保存，设备 ID、服务绑定及现有连接保持不变");
                            }
                            Err(error) => {
                                let report = certificate::failed(identity,identity_path,&format!("保存续签证书失败：{error:#}"),None);
                                tokio::time::timeout_at(deadline.deadline(), diagnostics.send(&mut write,&report)).await.context("管理控制通道发送超时，停止转发")??;
                            }
                        }
                    },
                    ServerControlMessage::CertificateRenewalFailed { message,next_retry_at } => {
                        renewal_deadline = None;
                        let _ = certificate::failed(identity,identity_path,&message,Some(next_retry_at));
                    },
                    ServerControlMessage::Error { message } => anyhow::bail!("服务端拒绝请求：{message}"),
                }
            }
        }
    }
    }.await;
    result.with_context(|| {
        format!("客户端控制通道诊断：device_id={device} peer={peer} local={local}；{diagnostics}")
    })
}

async fn connect_data_tls(
    connector: &TlsConnector,
    endpoint: &TunnelDataEndpoint,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let mut config = (**connector.config()).clone();
    config.alpn_protocols = vec![
        nexo_tunnel::reliable::POOL_ALPN.to_vec(),
        nexo_tunnel::lanes::ALPN.to_vec(),
        nexo_tunnel::compression::ALPN.to_vec(),
    ];
    let result = connect_tls(&TlsConnector::from(Arc::new(config)), endpoint).await;
    if let Err(error) = &result {
        // 旧内置节点的数据监听只声明直连 ALPN。仅在协议未协商时重试，仍校验 mTLS。
        let unsupported = error.chain().any(|cause| {
            let tls_error = cause.downcast_ref::<rustls::Error>().or_else(|| {
                cause
                    .downcast_ref::<std::io::Error>()?
                    .get_ref()?
                    .downcast_ref::<rustls::Error>()
            });
            matches!(
                tls_error,
                Some(rustls::Error::AlertReceived(
                    rustls::AlertDescription::NoApplicationProtocol
                ))
            )
        });
        if unsupported {
            return connect_tls(connector, endpoint).await;
        }
    }
    result
}

/// Yamux 重连独立于心跳；每个逻辑流依照当前完整快照核对 ID 和版本，不接受服务端任意目标地址。
async fn run_data(
    connectors: watch::Receiver<TlsConnector>,
    desired: watch::Receiver<Desired>,
    budget: Option<(node_budget::Client, String)>,
    network: network::Network,
) {
    // 其他通道只在主连接明确协商成功后启动。任务由本设备/节点的 JoinSet 持有，
    // 控制会话结束时一起退出；单条数据连接重建不影响其他连接的业务流。
    let mut group = [0; 16];
    if rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut group)
        .is_err()
    {
        tracing::error!("无法生成隧道连接组标识");
        return;
    }
    let (enabled, capability) = watch::channel(false);
    let (quic, ready) = watch::channel(false);
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut workers = JoinSet::new();
    let path = network.register(
        budget
            .as_ref()
            .map_or_else(|| "local".into(), |b| b.1.clone()),
    );
    workers.spawn(reliable::run(
        connectors.clone(),
        desired.clone(),
        budget.clone(),
        group,
        path.clone(),
        ready,
        count.clone(),
    ));
    for id in 0..nexo_tunnel::lanes::MAX {
        let lane = Lane {
            path: path.clone(),
            id,
            group,
            count: count.clone(),
            enabled: enabled.clone(),
            capability: capability.clone(),
            quic: quic.clone(),
        };
        workers.spawn(run_lane(
            connectors.clone(),
            desired.clone(),
            budget.clone(),
            lane,
        ));
    }
    if let Some(Err(error)) = workers.join_next().await {
        tracing::warn!("隧道数据任务异常：{error}");
    }
}

struct Lane {
    path: Arc<network::Path>,
    id: usize,
    group: nexo_tunnel::lanes::Group,
    count: Arc<std::sync::atomic::AtomicUsize>,
    enabled: watch::Sender<bool>,
    capability: watch::Receiver<bool>,
    quic: watch::Sender<bool>,
}

struct ActiveStream(Arc<std::sync::atomic::AtomicUsize>);
impl Drop for ActiveStream {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

async fn run_lane(
    connectors: watch::Receiver<TlsConnector>,
    mut desired: watch::Receiver<Desired>,
    budget: Option<(node_budget::Client, String)>,
    mut lane: Lane,
) {
    use tokio::io::AsyncWriteExt;
    let mut delay = 1;
    loop {
        // 按实际并发扩容；入口掌握所有在排队的业务，只有入口可以主动回收闲置通道。
        if lane.id > 0 {
            while !*lane.capability.borrow_and_update()
                || lane.count.load(std::sync::atomic::Ordering::Relaxed) < [0, 1, 3, 4][lane.id]
            {
                tokio::select! {
                    _=tokio::time::sleep(Duration::from_millis(200))=>{},
                    changed=desired.changed()=>if changed.is_err(){return;},
                    _=lane.capability.changed()=>{},
                }
            }
        }
        let endpoint = desired.borrow_and_update().endpoint.clone();
        let connector = connectors.borrow().clone();
        // 每次数据重连都重新设置；失败进入现有重试流程，不影响控制连接。
        let connected: Result<_> = async {
            let mut stream = if lane.id == 0 {
                connect_data_tls(&connector, &endpoint).await?
            } else {
                // 附加通道禁止降级：旧入口会把普通连接当作替换主会话。
                let mut config = (**connector.config()).clone();
                config.alpn_protocols = vec![nexo_tunnel::lanes::ALPN.to_vec()];
                connect_tls(&TlsConnector::from(Arc::new(config)), &endpoint).await?
            };
            stream
                .get_ref()
                .0
                .set_nodelay(true)
                .context("设置隧道数据连接 TCP_NODELAY 失败")?;
            let pooled = nexo_tunnel::reliable::pooled(stream.get_ref().1.alpn_protocol());
            anyhow::ensure!(pooled || lane.id == 0, "入口不支持并行隧道");
            if pooled {
                let mut hello = [0; 17];
                hello[..16].copy_from_slice(&lane.group);
                hello[16] = lane.id as u8;
                tokio::time::timeout(Duration::from_secs(5), stream.write_all(&hello)).await??;
            }
            if lane.id == 0 {
                lane.enabled.send_replace(pooled);
                lane.quic.send_replace(
                    stream.get_ref().1.alpn_protocol() == Some(nexo_tunnel::reliable::POOL_ALPN),
                );
            }
            Ok((stream, pooled))
        }
        .await;
        match connected {
            Ok((stream, pooled)) => {
                let _lane_guard = lane.path.lane();
                delay = 1;
                let compression_supported = pooled
                    || stream.get_ref().1.alpn_protocol() == Some(nexo_tunnel::compression::ALPN);
                tracing::info!(lane = lane.id, pooled, "隧道数据通道已连接");
                let mut connection = nexo_tunnel::yamux_connection(stream, yamux::Mode::Client);
                let mut tasks = JoinSet::new();
                let mut probe = tokio::time::interval(Duration::from_secs(10));
                loop {
                    tokio::select! {
                        _=probe.tick(),if budget.is_some() && lane.id==0=>{
                            if let Some((client,node))=&budget{
                                if let Ok(Ok(stream))=tokio::time::timeout(Duration::from_secs(3),nexo_tunnel::new_outbound(&mut connection)).await{
                                    let client=client.clone();let node=node.clone();
                                    tasks.spawn(async move{
                                        let started=tokio::time::Instant::now();let mut stream=nexo_tunnel::into_tokio_io(stream);
                                        let result=tokio::time::timeout(Duration::from_secs(3),async{
                                            nexo_tunnel::write_logical_header(&mut stream,&nexo_tunnel::LogicalStreamHeader::new("node-probe","probe",1)?).await?;
                                            let mut response=[0u8;1];tokio::io::AsyncReadExt::read_exact(&mut stream,&mut response).await?;
                                            anyhow::ensure!(response[0]==1,"节点探测响应无效");anyhow::Ok(())
                                        }).await;
                                        if result.is_ok_and(|v|v.is_ok()){let _=client.reports.send(AgentControlMessage::NodeLatency{node_id:node,rtt_ms:started.elapsed().as_millis().clamp(1,30000) as u32});}
                                    });
                                }
                            }
                        },
                        Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
                    change = desired.changed() => { if change.is_err() { return; } else if desired.borrow().endpoint != endpoint { break; } },
                        inbound=nexo_tunnel::next_inbound(&mut connection) => match inbound {
                            Ok(Some(stream)) => {
                                lane.count.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
                                let guard=ActiveStream(lane.count.clone());
                                let snapshot=desired.clone();let budget=budget.clone();
                                let path=lane.path.clone();
                                tasks.spawn(async move {let _guard=guard;if let Err(error)=forward_with_budget(nexo_tunnel::into_tokio_io(stream),snapshot,budget,compression_supported,path,false).await { tracing::debug!("隧道逻辑流结束：{error:#}"); }});
                            },
                            Ok(None) => break,
                            Err(error) => { tracing::warn!("隧道数据通道断开：{error}"); break; }
                        }
                    }
                }
            }
            Err(error) => tracing::warn!("隧道数据连接失败，将自动重试：{error:#}"),
        }
        if lane.id == 0 {
            lane.enabled.send_replace(false);
            lane.quic.send_replace(false);
        }
        tokio::select! { _=tokio::time::sleep(Duration::from_secs(delay))=>{}, result=desired.changed()=>if result.is_err(){return;} }
        delay = (delay * 2).min(30);
    }
}
async fn forward_with_budget(
    mut stream: impl nexo_tunnel::reliable::Io,
    mut desired: watch::Receiver<Desired>,
    budget: Option<(node_budget::Client, String)>,
    compression_supported: bool,
    path: Arc<network::Path>,
    quic: bool,
) -> Result<()> {
    let header = tokio::time::timeout(
        Duration::from_secs(10),
        nexo_tunnel::read_logical_header(&mut stream),
    )
    .await??;
    anyhow::ensure!(
        !header.compressed || compression_supported,
        "隧道压缩尚未协商"
    );
    let tunnel = desired
        .borrow_and_update()
        .tunnels
        .iter()
        .find(|t| t.tunnel_id == header.tunnel_id && t.revision == header.revision && t.enabled)
        .cloned()
        .context("逻辑流不属于当前启用的配置")?;
    let transfer = async {
        let mut stream = nexo_tunnel::compression::wrap(stream, header.compressed);
        let mut local = connect_origin(&tunnel).await?;
        let _flow = path.stream(nexo_protocol::transport::Flow {
            service_id: tunnel.tunnel_id.clone(),
            revision: tunnel.revision,
            compressed: header.compressed,
            quic,
        });
        if let Some((client, node)) = budget {
            node_budget::copy(
                &mut *local,
                &mut stream,
                client,
                &node,
                &tunnel,
                header.compressed,
            )
            .await?;
        } else {
            nexo_tunnel::transfer::copy(
                &mut stream,
                &mut local,
                matches!(tunnel.protocol.as_str(), "http" | "https"),
            )
            .await?;
        }
        anyhow::Ok(())
    };
    tokio::pin!(transfer);
    loop {
        tokio::select! {
            result=&mut transfer=>return result,
            changed=desired.changed()=>{
                changed.context("控制配置已关闭")?;
                if !desired.borrow_and_update().tunnels.iter().any(|current|current==&tunnel && current.enabled) { anyhow::bail!("服务配置已修改或停用"); }
            }
        }
    }
}
trait OriginIo: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> OriginIo for T {}
async fn connect_origin(tunnel: &TunnelDesiredState) -> Result<Box<dyn OriginIo>> {
    anyhow::ensure!(
        matches!(
            tunnel.protocol.as_str(),
            "tcp" | "tcp_udp" | "http" | "https"
        ),
        "服务协议不受支持"
    );
    let address = tunnel.local_address.trim_matches(['[', ']']);
    let stream = tokio::time::timeout(
        Duration::from_secs(5),
        TcpStream::connect((address, tunnel.local_port)),
    )
    .await
    .context("连接本地服务超时")?
    .context("无法连接本地服务")?;
    stream
        .set_nodelay(true)
        .context("设置回源连接 TCP_NODELAY 失败")?;
    // 公网 HTTPS 不等于本地 HTTPS，只有明确的回源配置才建立第二层 TLS。
    if matches!(tunnel.protocol.as_str(), "tcp" | "tcp_udp")
        || tunnel.origin_protocol.as_deref().unwrap_or("http") == "http"
    {
        return Ok(Box::new(stream));
    }
    anyhow::ensure!(
        tunnel.origin_protocol.as_deref() == Some("https"),
        "本地回源协议无效"
    );
    let connector = TlsConnector::from(origin_tls::shared_config(tunnel)?);
    let name = rustls::pki_types::ServerName::try_from(
        tunnel
            .origin_tls_server_name
            .as_deref()
            .unwrap_or(address)
            .to_owned(),
    )
    .context("本地 HTTPS TLS 名称无效")?;
    let handshake_error =
        if tunnel.origin_tls_verification.as_deref() == Some("insecure_skip_verify") {
            "本地 HTTPS 握手失败"
        } else {
            "本地 HTTPS 证书验证失败"
        };
    Ok(Box::new(
        tokio::time::timeout(Duration::from_secs(5), connector.connect(name, stream))
            .await
            .context("本地 HTTPS 握手超时")?
            .context(handshake_error)?,
    ))
}
/// 定期检查仍覆盖全部服务；编辑推送只探测变更的回源，公网协议、域名或版本变化不重查相同目标。
/// 停用也下发结果，但 probe_tunnels 不建立网络连接；TLS 信任配置变化必须重新验证。
fn origin_checks(
    previous: &[TunnelDesiredState],
    next: &[TunnelDesiredState],
    periodic: bool,
) -> Vec<TunnelDesiredState> {
    next.iter()
        .filter(|current| periodic || !previous.iter().any(|old| same_origin(old, current)))
        .cloned()
        .collect()
}

fn same_origin(old: &TunnelDesiredState, current: &TunnelDesiredState) -> bool {
    old.tunnel_id == current.tunnel_id
        && old.enabled == current.enabled
        && (old.protocol == current.protocol
            || matches!(old.protocol.as_str(), "http" | "https")
                && matches!(current.protocol.as_str(), "http" | "https"))
        && old.local_address == current.local_address
        && old.local_port == current.local_port
        && old.origin_protocol.as_deref().unwrap_or("http")
            == current.origin_protocol.as_deref().unwrap_or("http")
        && old.origin_tls_server_name == current.origin_tls_server_name
        && old.origin_tls_verification == current.origin_tls_verification
        && old.origin_ca_pem == current.origin_ca_pem
}

async fn probe_origin_snapshot(
    tunnels: Vec<TunnelDesiredState>,
) -> (Vec<TunnelDesiredState>, Vec<TunnelApplyResult>) {
    let results = probe_tunnels(tunnels.clone()).await;
    (tunnels, results)
}

/// 检查期间可能只改了公网入口；回源完全相同才能归入当前版本，避免再次连接或等待下轮心跳。
/// 若目标、TLS 配置、启停或服务归属已变，丢弃结果，绝不能把旧目标的成功当作新目标就绪。
fn current_origin_reports(
    checked: &[TunnelDesiredState],
    results: Vec<TunnelApplyResult>,
    desired: &[TunnelDesiredState],
) -> Vec<TunnelApplyResult> {
    results
        .into_iter()
        .filter_map(|mut result| {
            let measured = checked.iter().find(|t| t.tunnel_id == result.tunnel_id)?;
            let current = desired.iter().find(|t| same_origin(measured, t))?;
            result.revision = current.revision;
            Some(result)
        })
        .collect()
}

async fn probe_tunnels(tunnels: Vec<TunnelDesiredState>) -> Vec<TunnelApplyResult> {
    let mut tasks = JoinSet::new();
    let permits = Arc::new(tokio::sync::Semaphore::new(16));
    for tunnel in tunnels {
        let permits = permits.clone();
        tasks.spawn(async move {
            let _permit = permits.acquire_owned().await.expect("探测许可未关闭");
            let mut protocol_statuses = std::collections::BTreeMap::new();
            if nexo_tunnel::udp::has_udp(&tunnel.protocol) {
                let result = if tunnel.enabled {
                    nexo_tunnel::udp::origin(&tunnel.local_address, tunnel.local_port)
                        .await
                        .map(|_| ())
                } else {
                    Ok(())
                };
                protocol_statuses.insert(
                    "udp".into(),
                    nexo_protocol::ProtocolStatus {
                        status: if !tunnel.enabled {
                            "disabled"
                        } else if result.is_ok() {
                            "ready"
                        } else {
                            "failed"
                        }
                        .into(),
                        error_message: result.err().map(|e| format!("UDP 内网目标配置失败：{e:#}")),
                    },
                );
            }
            let result = if tunnel.enabled && tunnel.protocol != "udp" {
                connect_origin(&tunnel).await.map(|_| ())
            } else {
                Ok(())
            };
            TunnelApplyResult {
                protocol_statuses,
                tunnel_id: tunnel.tunnel_id,
                revision: tunnel.revision,
                applied: result.is_ok(),
                status: if !tunnel.enabled {
                    "disabled"
                } else if result.is_ok() {
                    "ready"
                } else {
                    "failed"
                }
                .into(),
                error_message: result.err().map(|error| format!("{error:#}")),
            }
        });
    }
    let mut results = Vec::new();
    while let Some(Ok(result)) = tasks.join_next().await {
        results.push(result);
    }
    results
}
