//! mTLS 控制连接与 Yamux 数据面。公网端口/本机 Web 入口只打开已分配的服务，
//! 每次开流再次校验设备、租户、配置版本；停用、修改和删除会取消既有连接。
pub mod settings;
pub mod udp;
use crate::{desired_tunnels, unix_now, AppState};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use nexo_protocol::{AgentControlMessage, ServerControlMessage, TunnelApplyResult};
use nexo_tunnel::{identity::MAX_CONTROL_FRAME, LogicalStreamHeader};
use rusqlite::{params, OptionalExtension};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    sync::{mpsc, Mutex},
    task::{JoinHandle, JoinSet},
};
use tokio_rustls::{server::TlsStream, TlsAcceptor};
use tokio_util::{
    codec::{FramedRead, LinesCodec},
    sync::CancellationToken,
    task::TaskTracker,
};

trait TunnelIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> TunnelIo for T {}
type BoxIo = Box<dyn TunnelIo>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Service {
    id: String,
    tenant: String,
    device: String,
    revision: i64,
    protocol: String,
    compression_enabled: bool,
    port: Option<u16>,
}
struct Listener {
    service: Service,
    upstream: Option<String>,
    path: Option<(PathBuf, std::fs::Metadata)>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}
struct OpenStream {
    service: Service,
    socket: BoxIo,
    peer: Option<IpAddr>,
    cancel: CancellationToken,
    permit: nexo_tunnel::lanes::Permit,
}
type DataSession = Arc<nexo_tunnel::lanes::Pool<OpenStream>>;
struct ControlSession {
    transport: Option<settings::Live>,
    sender: mpsc::Sender<ServerControlMessage>,
    cancel: CancellationToken,
    // 仅在 mTLS、设备身份和 Hello 全部通过后记录；连接替换或撤销时随会话清理。
    public_ipv4: Option<Ipv4Addr>,
    direct_capable: bool,
}
#[derive(Default)]
struct Connections {
    udp: HashMap<String, Arc<nexo_tunnel::udp::Peer>>,
    udp_listeners: HashMap<String, Listener>,
    data: HashMap<String, DataSession>,
    control: HashMap<String, ControlSession>,
    listeners: HashMap<String, Listener>,
}

/// 监听器与连接的拥有者：协调串行化，连接任务使用取消令牌，不靠数据库标记假装关闭。
pub struct Runtime {
    // 只缓存已经校验的服务版本。写连接在授权相关行变更时同步清空，
    // 包括事务回滚：回滚后至多多读一次，不会把旧许可带入下一次开流。
    grants: Arc<std::sync::Mutex<HashMap<String, Service>>>,
    pub analytics_reader: Option<PathBuf>,
    pub direct: crate::direct::Runtime,
    udp_budget: nexo_tunnel::udp::Budget,
    pub traffic: crate::traffic::Collector,
    pub analytics: Arc<nexo_core::telemetry::Hub>,
    pub quotas: crate::traffic::quota::Manager,
    transfers: TaskTracker,
    bind: IpAddr,
    connections: Mutex<Connections>,
    reconcile_lock: Mutex<()>,
    pub stop: CancellationToken,
}
impl Runtime {
    pub fn new(bind: IpAddr) -> Self {
        Self {
            grants: Default::default(),
            analytics_reader: None,
            udp_budget: Default::default(),
            direct: Default::default(),
            traffic: crate::traffic::Collector::default(),
            analytics: Default::default(),
            quotas: crate::traffic::quota::Manager::default(),
            transfers: TaskTracker::new(),
            bind,
            connections: Mutex::new(Connections::default()),
            reconcile_lock: Mutex::new(()),
            stop: CancellationToken::new(),
        }
    }

    pub fn watch_grants(&self, db: &mut rusqlite::Connection) -> rusqlite::Result<()> {
        let grants = self.grants.clone();
        db.update_hook(Some(
            move |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
                if matches!(
                    table,
                    "tunnels"
                        | "devices"
                        | "tenants"
                        | "service_nodes"
                        | "relay_node_grants"
                        | "relay_group_grants"
                        | "relay_group_members"
                ) {
                    grants.lock().unwrap_or_else(|e| e.into_inner()).clear();
                }
            },
        ))
    }

    pub async fn run(state: AppState) {
        let _nodes = tokio::spawn(crate::nodes::dns::run(state.clone()));
        let _dns = tokio::spawn(crate::direct::dns::run(state.clone()));
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = state.tunnel_runtime.stop.cancelled() => break,
                _ = interval.tick() => if let Err(error) = state.tunnel_runtime.reconcile(&state).await { tracing::error!("隧道状态协调失败：{error:#}"); }
            }
        }
    }

    pub async fn direct_session(&self, device: &str) -> Option<CancellationToken> {
        self.connections
            .lock()
            .await
            .control
            .get(device)
            .filter(|s| s.direct_capable && !s.cancel.is_cancelled())
            .map(|s| s.cancel.clone())
    }

    /// API 修改后立即重建/关闭入口，再推送完整快照；空快照同样会撤销 Agent 上的旧服务。
    pub async fn changed(&self, state: &AppState) -> Result<()> {
        self.reconcile(state).await?;
        let connections = self.connections.lock().await;
        for (device, session) in &connections.control {
            let message = ServerControlMessage::HeartbeatAck {
                nodes: crate::nodes::services::agent_nodes(state, device)?,
                capabilities: vec![
                    nexo_protocol::direct::CAPABILITY.into(),
                    nexo_protocol::nodes::CAPABILITY.into(),
                ],
                server_time: unix_now(),
                tunnels: desired_tunnels(state, device)?,
                tunnel_endpoint: state.tunnel_endpoint.clone(),
                udp_endpoint: state.udp_endpoint.clone(),
            };
            if session.sender.try_send(message).is_err() {
                session.cancel.cancel();
            }
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.stop.cancel();
        let _guard = self.reconcile_lock.lock().await;
        let mut connections = self.connections.lock().await;
        for (_, listener) in connections.udp_listeners.drain() {
            stop_listener(listener).await;
        }
        for (_, peer) in connections.udp.drain() {
            peer.connection.close(0u32.into(), b"shutdown");
        }
        for (_, listener) in connections.listeners.drain() {
            stop_listener(listener).await;
        }
        for (_, session) in connections.control.drain() {
            session.cancel.cancel();
        }
        for (_, session) in connections.data.drain() {
            session.cancel.cancel();
        }
    }

    /// 数据会话已退出后，等待其被取消的子转发任务真正释放，再保存最后一批流量。
    /// JoinSet 的 Drop 只请求取消，不等待完成，不能直接作为最终计数已经稳定的依据。
    /// 活动业务流数量；不包含控制连接和心跳。
    pub fn connection_count(&self) -> usize {
        self.transfers.len()
    }

    pub async fn finish_transfers(&self) {
        self.transfers.close();
        self.transfers.wait().await;
    }

    /// 身份恢复是显式撤销：与连接注册串行化，提交新身份后取消旧控制和数据通道。
    pub async fn replace_identity<T>(
        &self,
        device: &str,
        change: impl FnOnce() -> Result<T, crate::ApiError>,
    ) -> Result<T, crate::ApiError> {
        let mut connections = self.connections.lock().await;
        let result = change()?;
        udp::disconnect(&mut connections, device);
        if let Some(session) = connections.control.remove(device) {
            session.cancel.cancel();
        }
        if let Some(session) = connections.data.remove(device) {
            session.cancel.cancel();
        }
        Ok(result)
    }

    /// 删除事务与连接注册、监听协调互斥。提交后关闭该空间全部连接，不依赖下一轮心跳或重载。
    pub async fn remove_workspace(
        &self,
        change: impl FnOnce() -> Result<(Vec<String>, Vec<String>), crate::ApiError>,
    ) -> Result<(), crate::ApiError> {
        let _guard = self.reconcile_lock.lock().await;
        let mut connections = self.connections.lock().await;
        let (devices, services) = change()?;
        for device in &devices {
            udp::disconnect(&mut connections, device);
            if let Some(session) = connections.control.remove(device) {
                session.cancel.cancel();
            }
            if let Some(session) = connections.data.remove(device) {
                session.cancel.cancel();
            }
        }
        let udp_ids = connections
            .udp_listeners
            .iter()
            .filter(|(id, l)| services.contains(id) || devices.contains(&l.service.device))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in udp_ids {
            if let Some(l) = connections.udp_listeners.remove(&id) {
                stop_listener(l).await;
            }
        }
        let listeners = connections
            .listeners
            .iter()
            .filter(|(id, listener)| {
                services.contains(id) || devices.contains(&listener.service.device)
            })
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in listeners {
            if let Some(listener) = connections.listeners.remove(&id) {
                stop_listener(listener).await;
            }
        }
        Ok(())
    }

    /// Caddy 只取得本次进程真实建立的入口；没有在线数据会话时生成明确的 503 路由。
    pub async fn web_upstreams(&self) -> HashMap<String, String> {
        let connections = self.connections.lock().await;
        connections
            .listeners
            .iter()
            .filter_map(|(id, listener)| {
                (connections.data.contains_key(&listener.service.device)
                    && connections.control.contains_key(&listener.service.device)
                    && !listener.task.is_finished())
                .then(|| {
                    listener
                        .upstream
                        .as_ref()
                        .map(|upstream| (id.clone(), upstream.clone()))
                })
                .flatten()
            })
            .collect()
    }

    /// 按设备提供当前控制连接的真实公网出口；不使用转发头，也不持久化离线出口。
    pub async fn agent_public_ipv4s(&self) -> HashMap<String, Ipv4Addr> {
        self.connections
            .lock()
            .await
            .control
            .iter()
            .filter(|(_, session)| !session.cancel.is_cancelled() && !session.sender.is_closed())
            .filter_map(|(device, session)| session.public_ipv4.map(|ip| (device.clone(), ip)))
            .collect()
    }

    pub async fn reconcile(&self, state: &AppState) -> Result<()> {
        let _guard = self.reconcile_lock.lock().await;
        let (wanted, devices) = {
            let db = state
                .db
                .lock()
                .map_err(|_| anyhow::anyhow!("数据库锁不可用"))?;
            let mut query = db.prepare("SELECT t.id,t.device_id,t.apply_revision,t.protocol,t.public_port,t.tenant_id,t.compression_enabled FROM tunnels t JOIN devices d ON d.id=t.device_id AND d.tenant_id=t.tenant_id JOIN tenants w ON w.id=t.tenant_id AND w.enabled=1 WHERE t.service_mode='tunnel' AND t.enabled=1 AND t.deleted_at IS NULL AND EXISTS(SELECT 1 FROM authorized_service_nodes sn WHERE sn.service_id=t.id AND sn.node_id='local')")?;
            let services = query
                .query_map([], |r| {
                    Ok(Service {
                        id: r.get(0)?,
                        tenant: r.get(5)?,
                        compression_enabled: r.get(6)?,
                        device: r.get(1)?,
                        revision: r.get(2)?,
                        protocol: r.get(3)?,
                        port: r.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let devices = db
                .prepare("SELECT d.id FROM devices d JOIN tenants w ON w.id=d.tenant_id WHERE w.enabled=1")?
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            (services, devices)
        };
        let mut connections = self.connections.lock().await;
        let udp_stale = connections
            .udp
            .keys()
            .filter(|id| !devices.contains(id) || !connections.control.contains_key(*id))
            .cloned()
            .collect::<Vec<_>>();
        for id in udp_stale {
            udp::disconnect(&mut connections, &id);
        }
        connections.control.retain(|id, session| {
            if !devices.contains(id) {
                session.cancel.cancel();
                false
            } else {
                true
            }
        });
        connections.data.retain(|id, session| {
            if !devices.contains(id) {
                session.cancel.cancel();
                false
            } else {
                true
            }
        });
        let stale = connections
            .listeners
            .iter()
            .filter(|(_, listener)| {
                listener.task.is_finished() || !wanted.contains(&listener.service)
            })
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in stale {
            if let Some(listener) = connections.listeners.remove(&id) {
                stop_listener(listener).await;
            }
        }
        let udp_failures = udp::reconcile(state, &mut connections, &wanted).await;
        let mut failures = HashMap::new();
        for service in wanted.iter().filter(|s| s.protocol != "udp").cloned() {
            if connections.listeners.contains_key(&service.id) {
                continue;
            }
            match self.listen(state, service.clone()).await {
                Ok(listener) => {
                    connections.listeners.insert(service.id, listener);
                }
                Err(error) => {
                    failures.insert(service.id, format!("无法建立服务入口：{error:#}"));
                }
            }
        }
        let listeners = connections
            .listeners
            .iter()
            .map(|(id, listener)| (id.clone(), listener.upstream.clone()))
            .collect::<HashMap<_, _>>();
        let online = connections.control.keys().cloned().collect::<Vec<_>>();
        let data = connections.data.keys().cloned().collect::<Vec<_>>();
        drop(connections);
        let tcp_states = refresh_status(state, &listeners, &online, &data, &failures)?;
        udp::refresh_status(state, &udp_failures, tcp_states).await?;
        crate::reverse_proxy::refresh_status(state)?;
        Ok(())
    }

    async fn listen(&self, state: &AppState, service: Service) -> Result<Listener> {
        let cancel = self.stop.child_token();
        if matches!(service.protocol.as_str(), "tcp" | "tcp_udp") {
            let listener =
                TcpListener::bind((self.bind, service.port.context("TCP 服务没有公网端口")?))
                    .await?;
            let task = tcp_listener(state.clone(), service.clone(), listener, cancel.clone());
            return Ok(Listener {
                service,
                upstream: None,
                path: None,
                cancel,
                task,
            });
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt, PermissionsExt};
            let directory = state.config.runtime_dir.join("tunnel-sockets");
            // 每个实例使用独占运行目录；拒绝目录符号链接，避免把临时入口写入其他位置。
            use std::os::unix::fs::DirBuilderExt;
            for dir in [&state.config.runtime_dir, &directory] {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)?;
                anyhow::ensure!(
                    std::fs::symlink_metadata(dir)?.file_type().is_dir(),
                    "运行目录必须是普通目录，不能是符号链接"
                );
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
            let path = directory.join(format!("{}.sock", service.id));
            if let Ok(metadata) = std::fs::symlink_metadata(&path) {
                anyhow::ensure!(
                    metadata.file_type().is_socket(),
                    "服务入口路径不是 socket，拒绝覆盖"
                );
                std::fs::remove_file(&path)?;
            }
            let listener = tokio::net::UnixListener::bind(&path)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            let task_state = state.clone();
            let task_service = service.clone();
            let task_cancel = cancel.clone();
            let task = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = task_cancel.cancelled() => break,
                        accepted = listener.accept() => match accepted {
                            Ok((socket, _)) => handoff(&task_state, &task_service, Box::new(socket), None, &task_cancel).await,
                            Err(error) => { tracing::warn!("Web 隧道监听停止：{error}"); break; }
                        }
                    }
                }
            });
            Ok(Listener {
                service,
                upstream: Some(format!("unix/{}", path.display())),
                path: Some((path.clone(), std::fs::symlink_metadata(&path)?)),
                cancel,
                task,
            })
        }
        #[cfg(not(unix))]
        {
            // Windows 没有 Tokio UnixListener，使用仅限本机的随机端口；不发布内部入口到公网。
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let upstream = listener.local_addr()?.to_string();
            let task = tcp_listener(state.clone(), service.clone(), listener, cancel.clone());
            Ok(Listener {
                service,
                upstream: Some(upstream),
                path: None,
                cancel,
                task,
            })
        }
    }
}

async fn stop_listener(listener: Listener) {
    listener.cancel.cancel();
    listener.task.abort();
    let _ = listener.task.await;
    #[cfg(unix)]
    if let Some((path, created)) = listener.path {
        use std::os::unix::fs::MetadataExt;
        // 只删除本监听器创建的节点；路径若被替换，不接管也不删除替代文件。
        if std::fs::symlink_metadata(&path)
            .is_ok_and(|current| current.dev() == created.dev() && current.ino() == created.ino())
        {
            let _ = std::fs::remove_file(path);
        }
    }
    #[cfg(not(unix))]
    let _ = listener.path;
}
fn tcp_listener(
    state: AppState,
    service: Service,
    listener: TcpListener,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok((socket, peer)) => handoff(&state, &service, Box::new(socket), Some(peer.ip()), &cancel).await,
                    Err(error) => { tracing::warn!("TCP 隧道监听停止：{error}"); break; }
                }
            }
        }
    })
}
async fn handoff(
    state: &AppState,
    service: &Service,
    socket: BoxIo,
    peer: Option<IpAddr>,
    cancel: &CancellationToken,
) {
    match state.tunnel_runtime.quotas.get(state, &service.tenant) {
        Ok(quota) if quota.connection().is_some() => {}
        Ok(_) => return,
        Err(error) => {
            tracing::error!("无法读取流量额度，拒绝转发：{error:#}");
            return;
        }
    }
    let session = state
        .tunnel_runtime
        .connections
        .lock()
        .await
        .data
        .get(&service.device)
        .cloned();
    let Some(session) = session else {
        return;
    };
    session
        .send(cancel, |permit| OpenStream {
            service: service.clone(),
            socket,
            peer,
            cancel: cancel.child_token(),
            permit,
        })
        .await;
}

fn ensure_device_enabled(db: &rusqlite::Connection, device: &str) -> Result<()> {
    let enabled: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM devices d JOIN tenants w ON w.id=d.tenant_id WHERE d.id=?1 AND w.enabled=1)", [device], |r| r.get(0))?;
    anyhow::ensure!(enabled, "设备所属账号已停用或设备已删除");
    Ok(())
}

/// 同出口仅是内网的近似判定，非公网或原生 IPv6 来源不参与，避免共享/保留网段误判。
pub(crate) fn public_ipv4(peer: IpAddr) -> Option<Ipv4Addr> {
    let ip = match peer {
        IpAddr::V4(ip) => ip,
        IpAddr::V6(ip) => ip.to_ipv4_mapped()?,
    };
    let [a, b, c, _] = ip.octets();
    let reserved = a == 0
        || a >= 240
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 88 && c == 99)
        || (a == 198 && (b == 18 || b == 19));
    (!reserved
        && !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_documentation()
        && !ip.is_multicast())
    .then_some(ip)
}

fn authenticated_device(
    state: &AppState,
    stream: &TlsStream<TcpStream>,
) -> Result<(String, String)> {
    let cert = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|chain| chain.first())
        .context("连接缺少设备证书")?;
    authenticated_certificate(state, cert.as_ref())
}
fn authenticated_certificate(state: &AppState, cert: &[u8]) -> Result<(String, String)> {
    let fingerprint = hex::encode(Sha256::digest(cert));
    let (_, parsed) =
        x509_parser::parse_x509_certificate(cert).map_err(|_| anyhow::anyhow!("设备证书无效"))?;
    let device = parsed
        .subject()
        .iter_common_name()
        .next()
        .and_then(|name| name.as_str().ok())
        .context("设备证书缺少身份")?
        .to_owned();
    let db = state
        .db
        .lock()
        .map_err(|_| anyhow::anyhow!("数据库锁不可用"))?;
    ensure_device_enabled(&db, &device)?;
    crate::identity_runtime::accept_certificate(&db, &device, &fingerprint)?;
    Ok((device, fingerprint))
}

/// 控制与数据端口都强制 mTLS；握手成功只证明 CA 信任，仍需查询本机注册身份。
pub async fn serve(state: AppState, listener: TcpListener, data: bool) -> Result<()> {
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            _ = state.tunnel_runtime.stop.cancelled() => break,
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
            incoming = listener.accept() => {
                let (socket, peer) = incoming?; let mut tls_config = (*state.authority.server_config()).clone();
                if data {
                    tls_config.alpn_protocols = vec![nexo_protocol::direct::ALPN.to_vec(), nexo_tunnel::reliable::POOL_ALPN.to_vec(),nexo_tunnel::lanes::ALPN.to_vec(), nexo_tunnel::compression::ALPN.to_vec()];
                }
                let acceptor = TlsAcceptor::from(Arc::new(tls_config)); let state = state.clone();
                tasks.spawn(async move {
                    let result: Result<()> = async {
                        nexo_tunnel::configure_tunnel_tcp_keepalive(&socket)?;
                        let stream = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(socket)).await.context("设备 TLS 握手超时")??;
                        if !data { if let Some(node)=crate::nodes::control::peer_id(&stream) { return crate::nodes::control::session(state,stream,node).await; } }
                        let (device, fingerprint) = authenticated_device(&state, &stream)?;
                        if data && stream.get_ref().1.alpn_protocol()==Some(nexo_protocol::direct::ALPN) { crate::direct::session(state,stream,device,fingerprint).await } else if data { data_session(state, stream, device, fingerprint).await } else { control_session(state, stream, device, fingerprint, peer.ip()).await }
                    }.await;
                    if let Err(error) = result { tracing::warn!(%peer, "设备连接结束：{error:#}"); }
                });
            }
        }
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    Ok(())
}

async fn control_session(
    state: AppState,
    stream: TlsStream<TcpStream>,
    device: String,
    mut fingerprint: String,
    peer: IpAddr,
) -> Result<()> {
    let mut diagnostics = nexo_tunnel::control_diagnostics::ControlDiagnostics::default();
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = FramedRead::new(read, LinesCodec::new_with_max_length(MAX_CONTROL_FRAME));
    let first = tokio::time::timeout(Duration::from_secs(10), lines.next())
        .await?
        .context("设备未发送 Hello")??;
    diagnostics.received();
    let AgentControlMessage::Hello {
        capabilities,
        device_id,
        agent_version,
    } = serde_json::from_str(&first)?
    else {
        anyhow::bail!("设备首帧必须是 Hello");
    };
    anyhow::ensure!(device_id == device, "设备 ID 与客户端证书不一致");
    let cancel = state.tunnel_runtime.stop.child_token();
    let (sender, mut receiver) = mpsc::channel(8);
    let capable = capabilities
        .iter()
        .any(|v| v == nexo_protocol::transport::CAPABILITY);
    let (mode_tx, mut modes) = tokio::sync::watch::channel(None);
    let (reports, latest) = tokio::sync::watch::channel(None);
    {
        let mut connections = state.tunnel_runtime.connections.lock().await;
        let db = state
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("数据库锁不可用"))?;
        ensure_device_enabled(&db, &device)?;
        crate::identity_runtime::accept_certificate(&db, &device, &fingerprint)?;
        if capable {
            mode_tx.send_replace(settings::mode(&db, &device)?);
        }
        db.execute(
            "UPDATE devices SET status='online',agent_version=?1,last_seen_at=?2 WHERE id=?3",
            params![agent_version, unix_now(), device],
        )?;
        db.execute(
            "UPDATE devices SET node_capable=?2 WHERE id=?1",
            params![
                device,
                capabilities
                    .iter()
                    .any(|c| c == nexo_protocol::nodes::CAPABILITY)
            ],
        )?;
        if let Some(previous) = connections.control.insert(
            device.clone(),
            ControlSession {
                transport: capable.then_some(settings::Live {
                    mode: mode_tx,
                    latest,
                }),
                sender: sender.clone(),
                cancel: cancel.clone(),
                public_ipv4: public_ipv4(peer),
                direct_capable: capabilities
                    .iter()
                    .any(|v| v == nexo_protocol::direct::CAPABILITY),
            },
        ) {
            previous.cancel.cancel();
            udp::disconnect(&mut connections, &device);
            if let Some(pool) = connections.data.remove(&device) {
                pool.cancel.cancel();
            }
        }
    }
    let result: Result<()> = async {
        let mut supported=vec![nexo_protocol::direct::CAPABILITY.into(),nexo_protocol::nodes::CAPABILITY.into()];
        if capable {supported.push(nexo_protocol::transport::CAPABILITY.into());}
        let stream_transport=*modes.borrow_and_update();
        diagnostics.send(&mut write, &ServerControlMessage::HelloAccepted {stream_transport, nodes: crate::nodes::services::agent_nodes(&state,&device)?, capabilities:supported, server_time: unix_now(), tunnels: desired_tunnels(&state, &device)?, tunnel_endpoint: state.tunnel_endpoint.clone(), udp_endpoint: state.udp_endpoint.clone() }).await?;
        let deadline = tokio::time::sleep(Duration::from_secs(45)); tokio::pin!(deadline);
        loop { tokio::select! {
            _ = cancel.cancelled() => break,
            _ = &mut deadline => anyhow::bail!("设备心跳超时（45 秒）"),
            changed=modes.changed(),if capable=>{
                if changed.is_err(){break;}
                let mode=*modes.borrow_and_update();
                diagnostics.send(&mut write,&ServerControlMessage::TransportSettings{mode}).await?;
            },
            command = receiver.recv() => { let Some(command) = command else { break; }; diagnostics.send(&mut write, &command).await?; },
            incoming = lines.next() => {
                let line = incoming.context("设备控制通道已断开")??;
                diagnostics.received();
                deadline.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(45));
                match serde_json::from_str::<AgentControlMessage>(&line)? {
                    AgentControlMessage::TransportReport{report}=>{
                        anyhow::ensure!(capable && settings::bounded(&report),"设备传输报告无效");
                        reports.send_replace(Some((unix_now(),report)));
                    },
                    AgentControlMessage::NodeLatency{node_id,rtt_ms}=>{
                        if node_id=="local" || crate::nodes::services::agent_nodes(&state,&device)?.iter().any(|n|n.id==node_id) {
                            let db=state.db.lock().map_err(|_|anyhow::anyhow!("数据库锁不可用"))?;
                            crate::nodes::selection::record(&db,&device,&node_id,rtt_ms,unix_now())?;
                        }
                    },
                    AgentControlMessage::NodeBudget{request_id,node_id,service_id,revision,bytes}=>{
                        let tenant={let db=state.db.lock().map_err(|_|anyhow::anyhow!("数据库锁不可用"))?;
                            db.query_row("SELECT t.tenant_id FROM tunnels t JOIN authorized_service_nodes s ON s.service_id=t.id JOIN relay_nodes n ON n.id=s.node_id JOIN relay_node_authorizations g ON g.node_id=n.id AND g.tenant_id=t.tenant_id JOIN tenants w ON w.id=t.tenant_id WHERE t.id=?1 AND t.device_id=?2 AND t.apply_revision=?3 AND s.node_id=?4 AND t.enabled=1 AND t.deleted_at IS NULL AND n.approved=1 AND n.enabled=1 AND n.removed_at IS NULL AND w.enabled=1",params![service_id,device,revision,node_id],|r|r.get::<_,String>(0)).optional()?};
                        let (grant_id,bytes)=if let Some(tenant)=tenant {state.tunnel_runtime.quotas.get(&state,&tenant)?.reserve_remote(&state,&device,&service_id,&tenant,bytes)?}else{(String::new(),0)};
                        diagnostics.send(&mut write,&ServerControlMessage::NodeBudget{request_id,grant_id,bytes}).await?;
                    },
                    AgentControlMessage::NodeUsage{grant_id,to_origin,to_public,finished}=>{
                        let tenant:String=state.db.lock().map_err(|_|anyhow::anyhow!("数据库锁不可用"))?.query_row("SELECT tenant_id FROM relay_budgets WHERE id=?1 AND device_id=?2",params![grant_id,device],|r|r.get(0))?;
                        state.tunnel_runtime.quotas.get(&state,&tenant)?.settle_remote(&state,&device,&grant_id,to_origin,to_public,finished)?;
                    },
                    AgentControlMessage::Heartbeat { device_id, agent_version } => {
                        anyhow::ensure!(device_id == device, "心跳设备 ID 与证书不一致");
                        state.db.lock().map_err(|_| anyhow::anyhow!("数据库锁不可用"))?.execute("UPDATE devices SET last_seen_at=?1,agent_version=?2 WHERE id=?3", params![unix_now(),agent_version,device])?;
                        diagnostics.send(&mut write, &ServerControlMessage::HeartbeatAck { nodes: crate::nodes::services::agent_nodes(&state,&device)?, capabilities: vec![nexo_protocol::direct::CAPABILITY.into(),nexo_protocol::nodes::CAPABILITY.into()], server_time: unix_now(), tunnels: desired_tunnels(&state, &device)?, tunnel_endpoint: state.tunnel_endpoint.clone(), udp_endpoint: state.udp_endpoint.clone() }).await?;
                    }
                    AgentControlMessage::TunnelApplyReport { results } => {
                        let ids = apply_results(&state, &device, results)?;
                        diagnostics.send(&mut write, &ServerControlMessage::TunnelApplyAccepted { tunnel_ids: ids }).await?;
                    }
                    AgentControlMessage::RenewCertificate { csr_pem } => {
                        let response = match crate::identity_runtime::renew_device(&state, &device, &fingerprint, &csr_pem, unix_now()) {
                            Ok(certificate_pem) => ServerControlMessage::CertificateRenewed { certificate_pem },
                            Err(error) => {
                                let message = format!("设备证书续签失败：{error:#}");
                                let next_retry_at = crate::identity_runtime::renewal_failed(&state,&device,&message,None)?;
                                ServerControlMessage::CertificateRenewalFailed { message,next_retry_at }
                            }
                        };
                        diagnostics.send(&mut write, &response).await?;
                    }
                    AgentControlMessage::CertificateInstalled { certificate_pem } => {
                        let digest = crate::identity_runtime::fingerprint(&certificate_pem)?;
                        let db = state.db.lock().map_err(|_| anyhow::anyhow!("数据库锁不可用"))?;
                        crate::identity_runtime::accept_certificate(&db,&device,&digest)?;
                        fingerprint = digest;
                    }
                    AgentControlMessage::CertificateRenewalFailed { error,next_retry_at } => {
                        crate::identity_runtime::renewal_failed(&state,&device,&error,Some(next_retry_at))?;
                    }
                    AgentControlMessage::Hello { .. } => anyhow::bail!("不能重复发送 Hello"),
                }
            }
        } }
        Ok(())
    }.await;
    let mut connections = state.tunnel_runtime.connections.lock().await;
    if connections
        .control
        .get(&device)
        .is_some_and(|current| current.sender.same_channel(&sender))
    {
        connections.control.remove(&device);
        udp::disconnect(&mut connections, &device);
        if let Some(session) = connections.data.remove(&device) {
            session.cancel.cancel();
        }
        state
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("数据库锁不可用"))?
            .execute("UPDATE devices SET status='offline' WHERE id=?1", [&device])?;
    }
    result.with_context(|| {
        format!("服务端控制通道诊断：device_id={device} peer={peer}；{diagnostics}")
    })
}

fn apply_results(
    state: &AppState,
    device: &str,
    results: Vec<TunnelApplyResult>,
) -> Result<Vec<String>> {
    let db = state
        .db
        .lock()
        .map_err(|_| anyhow::anyhow!("数据库锁不可用"))?;
    let tx = db.unchecked_transaction()?;
    let mut accepted = Vec::new();
    for mut report in results {
        report.protocol_statuses.retain(|protocol, status| {
            protocol == "udp" && matches!(status.status.as_str(), "ready" | "failed" | "disabled")
        });
        for status in report.protocol_statuses.values_mut() {
            status.error_message = status
                .error_message
                .take()
                .map(|message| message.chars().take(512).collect());
        }
        if !matches!(report.status.as_str(), "ready" | "failed" | "disabled") {
            continue;
        }
        let changed = tx.execute("INSERT INTO tunnel_applied_states (tunnel_id,revision,status,error_message,updated_at) SELECT id,?1,?2,?3,?4 FROM tunnels WHERE service_mode='tunnel' AND id=?5 AND device_id=?6 AND apply_revision=?1 AND deleted_at IS NULL AND (enabled=1 OR ?2='disabled') ON CONFLICT(tunnel_id) DO UPDATE SET revision=excluded.revision,status=excluded.status,error_message=excluded.error_message,updated_at=excluded.updated_at", params![report.revision,if report.applied { report.status.as_str() } else { "failed" },report.error_message.map(|s| s.chars().take(512).collect::<String>()),unix_now(),report.tunnel_id,device])?;
        if changed > 0 {
            tx.execute(
                "UPDATE tunnel_applied_states SET protocol_statuses=?1 WHERE tunnel_id=?2",
                params![
                    serde_json::to_string(&report.protocol_statuses)?,
                    report.tunnel_id
                ],
            )?;
            accepted.push(report.tunnel_id);
        }
    }
    tx.commit()?;
    Ok(accepted)
}

fn allowed(state: &AppState, service: &Service, device: &str) -> Result<bool> {
    if service.device != device {
        return Ok(false);
    }
    let grants = &state.tunnel_runtime.grants;
    if grants
        .lock()
        .map_err(|_| anyhow::anyhow!("授权快照不可用"))?
        .get(&service.id)
        == Some(service)
    {
        return Ok(true);
    }
    let db = state
        .db
        .lock()
        .map_err(|_| anyhow::anyhow!("数据库锁不可用"))?;
    let valid:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM tunnels t JOIN devices d ON d.id=t.device_id AND d.tenant_id=t.tenant_id JOIN tenants w ON w.id=t.tenant_id AND w.enabled=1 WHERE t.service_mode='tunnel' AND t.id=?1 AND t.device_id=?2 AND t.apply_revision=?3 AND t.tenant_id=?4 AND t.enabled=1 AND t.deleted_at IS NULL AND d.status='online' AND EXISTS(SELECT 1 FROM authorized_service_nodes a WHERE a.service_id=t.id AND a.node_id='local'))", params![service.id,device,service.revision,service.tenant], |r| r.get(0))?;
    // 先 DB 后快照，发布时仍持有 DB 锁，防止撤权后迟到的查询重新写入许可。
    if valid {
        grants
            .lock()
            .map_err(|_| anyhow::anyhow!("授权快照不可用"))?
            .insert(service.id.clone(), service.clone());
    }
    Ok(valid)
}

async fn data_session(
    state: AppState,
    mut stream: TlsStream<TcpStream>,
    device: String,
    fingerprint: String,
) -> Result<()> {
    let pooled = nexo_tunnel::reliable::pooled(stream.get_ref().1.alpn_protocol());
    let compression_supported =
        pooled || stream.get_ref().1.alpn_protocol() == Some(nexo_tunnel::compression::ALPN);
    // 仅普通 Yamux 数据连接禁用 Nagle，避免小帧等待；控制及其他 ALPN 路径不受影响。
    stream
        .get_ref()
        .0
        .set_nodelay(true)
        .context("设置隧道数据连接 TCP_NODELAY 失败")?;
    let (sender, mut receiver) = mpsc::channel::<OpenStream>(nexo_tunnel::DEFAULT_MAX_STREAMS);
    let (group, lane) = nexo_tunnel::lanes::hello(&mut stream, pooled).await?;
    let (pool, cancel) = {
        let mut connections = state.tunnel_runtime.connections.lock().await;
        let db = state
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("数据库锁不可用"))?;
        ensure_device_enabled(&db, &device)?;
        crate::identity_runtime::accept_certificate(&db, &device, &fingerprint)?;
        if !connections
            .data
            .get(&device)
            .is_some_and(|p| p.matches(group))
        {
            anyhow::ensure!(lane == 0, "额外数据通道所属会话已失效");
            let pool = Arc::new(nexo_tunnel::lanes::Pool::new(
                group,
                state.tunnel_runtime.stop.child_token(),
            ));
            if let Some(previous) = connections.data.insert(device.clone(), pool) {
                previous.cancel.cancel();
            }
        }
        let pool = connections.data[&device].clone();
        let stop = pool.attach(lane, sender.clone());
        (pool, stop)
    };
    let mut idle = tokio::time::interval(Duration::from_secs(60));
    idle.tick().await;
    let mut connection = nexo_tunnel::yamux_connection(stream, yamux::Mode::Server);
    let mut copies = JoinSet::new();
    let result: Result<()> = async { loop { tokio::select! {
        biased;
        _ = cancel.cancelled() => break,
        _ = idle.tick(),if lane!=0=>{if pool.retire_idle(&sender){break;}},
        // 优先驱动 Yamux 收发与回收，再消费开流请求。
        inbound = nexo_tunnel::next_inbound(&mut connection) => match inbound? {
            Some(_) => anyhow::bail!("设备不允许主动打开服务端逻辑流"),
            None => break,
        },
        Some(_) = copies.join_next(), if !copies.is_empty() => {},
        command = receiver.recv() => {
            let Some(mut command) = command else { break; };
            if command.cancel.is_cancelled() || !allowed(&state, &command.service, &device)? { continue; }
            let quota = state.tunnel_runtime.quotas.get(&state, &command.service.tenant)?;
            let Some(quota_cancel) = quota.connection() else { continue; };
            let (mut stream,owner)=pool.open(&mut connection).await?;
            if command.cancel.is_cancelled() || !allowed(&state,&command.service,&device)? {continue;}
            let meter = state.tunnel_runtime.traffic.meter(&command.service.tenant, &command.service.id);
            let observed=matches!(command.service.protocol.as_str(),"tcp"|"tcp_udp").then(||Arc::new(std::sync::Mutex::new(state.tunnel_runtime.analytics.session(&command.service.id,"tcp",command.peer))));
            owner.spawn(&mut copies,state.tunnel_runtime.transfers.track_future(async move {
                let _permit = command.permit;
                let transfer = async {
                    let mut header = LogicalStreamHeader::new(&command.service.id, uuid::Uuid::new_v4().to_string(), command.service.revision)?;
                    header.compressed = compression_supported && command.service.compression_enabled;
                    tokio::time::timeout(Duration::from_secs(10), nexo_tunnel::write_logical_header(&mut stream, &header)).await??;
                    let stream = nexo_tunnel::compression::wrap(stream, header.compressed);
                    let mut stream = crate::traffic::Counted::new(stream, meter.clone(), true).with_quota(quota.clone(), quota_cancel.clone());
                    let mut socket = crate::traffic::Counted::new(&mut command.socket, meter, false).with_quota(quota, quota_cancel.clone());
                    let mut stream=nexo_tunnel::observation::Observed::new(&mut stream,observed.clone(),true);
                    let mut socket=nexo_tunnel::observation::Observed::new(&mut socket,observed.clone(),false);
                    nexo_tunnel::transfer::copy(&mut socket,&mut stream,matches!(command.service.protocol.as_str(),"http"|"https")).await?;
                    anyhow::Ok(())
                };
                tokio::select! {
                    _ = command.cancel.cancelled() => nexo_tunnel::observation::finish(&observed,"authorization_revoked"),
                    _ = quota_cancel.cancelled() => nexo_tunnel::observation::finish(&observed,"quota_exhausted"),
                    result = transfer => {nexo_tunnel::observation::finish(&observed,if result.is_ok(){"closed"}else{"network_error"});if let Err(error)=result{tracing::debug!("隧道转发结束：{error:#}");}}
                }
            }));
        }
    } } Ok(()) }.await;
    cancel.cancel();
    copies.abort_all();
    while copies.join_next().await.is_some() {}
    let mut connections = state.tunnel_runtime.connections.lock().await;
    if connections
        .data
        .get(&device)
        .is_some_and(|current| Arc::ptr_eq(current, &pool) && pool.detach(&sender))
    {
        connections.data.remove(&device);
    }
    result
}

/// 本地探测、数据会话、公网监听与 Caddy/TLS 全部满足时，才在服务页显示正常。
/// 一轮协调的最终状态；反代不更新协议明细，组合服务只提交聚合结果。
pub(crate) struct StatusUpdate {
    pub id: String,
    pub revision: i64,
    pub status: String,
    pub error: Option<String>,
    pub protocols: Option<String>,
}

/// 先在数据库锁外计算，再用短事务批量提交；版本与删除条件防止迟到状态覆盖新配置。
/// IS NOT 同时覆盖 NULL 错误恢复，稳定状态不触发行更新。
pub(crate) fn save_statuses(state: &AppState, updates: Vec<StatusUpdate>) -> Result<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let db = state
        .db
        .lock()
        .map_err(|_| anyhow::anyhow!("数据库锁不可用"))?;
    let tx = db.unchecked_transaction()?;
    {
        let mut statement = tx.prepare("UPDATE tunnels SET apply_status=?1,apply_error=?2,protocol_statuses=COALESCE(?3,protocol_statuses) WHERE id=?4 AND apply_revision=?5 AND deleted_at IS NULL AND (apply_status IS NOT ?1 OR apply_error IS NOT ?2 OR (?3 IS NOT NULL AND protocol_statuses IS NOT ?3))")?;
        for update in updates {
            statement.execute(params![
                update.status,
                update.error,
                update.protocols,
                update.id,
                update.revision
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn refresh_status(
    state: &AppState,
    listeners: &HashMap<String, Option<String>>,
    online: &[String],
    data: &[String],
    failures: &HashMap<String, String>,
) -> Result<HashMap<String, (i64, nexo_protocol::ProtocolStatus)>> {
    let rows = {
        let db = state
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("数据库锁不可用"))?;
        let mut query = db.prepare("SELECT t.id,t.device_id,(t.enabled AND EXISTS(SELECT 1 FROM tenants w WHERE w.id=t.tenant_id AND w.enabled=1)),t.protocol,t.apply_revision,a.revision,a.status,a.error_message,t.public_domain_id,t.hostname,p.domain,t.tenant_id,t.https_port FROM tunnels t LEFT JOIN tunnel_applied_states a ON a.tunnel_id=t.id LEFT JOIN public_domains p ON p.id=t.public_domain_id AND p.tenant_id=t.tenant_id WHERE t.service_mode='tunnel' AND t.deleted_at IS NULL")?;
        let rows = query
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, String>(11)?,
                    r.get::<_, u16>(12)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let mut combined = HashMap::new();
    let mut updates = Vec::new();
    for (
        id,
        device,
        enabled,
        protocol,
        revision,
        applied_revision,
        applied_status,
        applied_error,
        domain_id,
        hostname,
        domain_name,
        tenant,
        https_port,
    ) in rows
    {
        let quota_available = state
            .tunnel_runtime
            .quotas
            .get(state, &tenant)?
            .connection()
            .is_some();
        let (status, error) = if !enabled {
            ("disabled", None)
        } else if !quota_available {
            ("checking", Some(crate::traffic::quota::EXHAUSTED.into()))
        } else if let Some(error) = failures.get(&id) {
            ("failed", Some(error.clone()))
        } else if device
            .as_ref()
            .is_none_or(|device| !online.contains(device))
        {
            ("checking", Some("设备未连接控制通道".into()))
        } else if device.as_ref().is_none_or(|device| !data.contains(device)) {
            ("checking", Some("设备数据通道未连接".into()))
        } else if !listeners.contains_key(&id) {
            ("failed", Some("服务入口尚未建立".into()))
        } else if applied_revision != Some(revision) {
            ("checking", Some("等待设备应用当前配置".into()))
        } else if applied_status.as_deref() != Some("ready") {
            (
                "failed",
                Some(applied_error.unwrap_or_else(|| "本地服务无法连接".into())),
            )
        } else if !nexo_tunnel::udp::is_port(&protocol) {
            let runtime = state
                .domain_runtime
                .status(domain_id.as_deref().unwrap_or_default());
            let host = format!(
                "{}.{}",
                hostname.unwrap_or_default(),
                domain_name.unwrap_or_default()
            );
            if let Some(error) = runtime.service_errors.get(&id) {
                ("failed", Some(error.clone()))
            } else if runtime.config_status != "applied" {
                (
                    "checking",
                    Some(
                        runtime
                            .config_error
                            .unwrap_or_else(|| "等待 Caddy 加载配置".into()),
                    ),
                )
            } else if runtime
                .loaded_routes
                .get(&crate::https_ports::url(&protocol, &host, https_port))
                != listeners.get(&id).and_then(Option::as_ref)
            {
                ("checking", Some("等待 Caddy 更新服务入口".into()))
            } else if protocol == "https" {
                let now = unix_now();
                let certificate = runtime.certificates.iter().find(|cert| {
                    (cert.hostname == host
                        || cert.hostname.strip_prefix("*.").is_some_and(|suffix| {
                            host.split_once('.').is_some_and(|(_, rest)| rest == suffix)
                        }))
                        && cert.expires_at.is_some_and(|expiry| expiry > now)
                        && cert.not_before.is_some_and(|start| start <= now)
                });
                if certificate.is_some() {
                    ("ready", None)
                } else {
                    ("checking", Some("等待 HTTPS 证书签发或续期".into()))
                }
            } else {
                ("ready", None)
            }
        } else {
            ("ready", None)
        };
        if matches!(protocol.as_str(), "http" | "https" | "tcp") {
            let db = state
                .db
                .lock()
                .map_err(|_| anyhow::anyhow!("数据库锁不可用"))?;
            // 先记录内置入口的实际状态，再合并远端状态，避免远端健康把故障的本机重新加入 DNS。
            db.execute("INSERT INTO relay_service_health(node_id,service_id,revision,healthy,checked_at,error,public_probe_supported) SELECT 'local',t.id,t.apply_revision,?3,?4,?5,1 FROM tunnels t JOIN authorized_service_nodes s ON s.service_id=t.id AND s.node_id='local' WHERE t.id=?1 AND t.apply_revision=?2 AND t.deleted_at IS NULL ON CONFLICT(node_id,service_id) DO UPDATE SET revision=excluded.revision,healthy=excluded.healthy,checked_at=excluded.checked_at,error=excluded.error,public_probe_supported=1",params![id,revision,status=="ready",unix_now(),error])?;
        }
        let entry_status = {
            let db = state
                .db
                .lock()
                .map_err(|_| anyhow::anyhow!("数据库锁不可用"))?;
            if crate::nodes::dns::managed(&db, &id)? {
                let healthy:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM relay_healthy_service_nodes WHERE service_id=?1 AND revision=?2)",params![id,revision],|r|r.get(0))?;
                let dns_error: Option<String> = db
                    .query_row(
                        "SELECT error FROM relay_dns_state WHERE service_id=?1",
                        [&id],
                        |r| r.get(0),
                    )
                    .optional()?
                    .flatten();
                if let Some(error) = dns_error {
                    Some(("failed", Some(format!("DNS 更新失败：{error}"))))
                } else if healthy {
                    Some(("ready", None))
                } else {
                    Some(("checking", Some("暂无可用 IPv4 入口".into())))
                }
            } else {
                None
            }
        };
        let (status, error) = if enabled && quota_available {
            entry_status.unwrap_or((status, error))
        } else {
            (status, error)
        };
        // 组合服务只写入聚合后的状态，避免两次落库之间短暂把部分可用误报为全部可用。
        if nexo_tunnel::udp::has_udp(&protocol) {
            combined.insert(
                id,
                (
                    revision,
                    nexo_protocol::ProtocolStatus {
                        status: status.into(),
                        error_message: error,
                    },
                ),
            );
            continue;
        }
        updates.push(StatusUpdate {
            id,
            revision,
            status: status.into(),
            error,
            protocols: Some("{}".into()),
        });
    }
    save_statuses(state, updates)?;
    Ok(combined)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[tokio::test]
    async fn socket_cleanup_preserves_replaced_files_and_rejects_links() {
        use std::os::unix::fs::symlink;
        let (state, _) = crate::tests::domain_fixture();
        let service = Service {
            id: "test".into(),
            tenant: "default".into(),
            device: "device".into(),
            revision: 1,
            protocol: "http".into(),
            compression_enabled: false,
            port: None,
        };
        let directory = state.config.runtime_dir.join("tunnel-sockets");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("test.sock");
        std::fs::write(&path, "keep").unwrap();
        assert!(state
            .tunnel_runtime
            .listen(&state, service.clone())
            .await
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"keep");
        std::fs::remove_file(&path).unwrap();
        let target = directory.join("target");
        std::fs::write(&target, "keep").unwrap();
        symlink(&target, &path).unwrap();
        assert!(state
            .tunnel_runtime
            .listen(&state, service.clone())
            .await
            .is_err());
        assert!(std::fs::symlink_metadata(&path).unwrap().is_symlink());
        std::fs::remove_file(&path).unwrap();
        let listener = state
            .tunnel_runtime
            .listen(&state, service.clone())
            .await
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "replacement").unwrap();
        stop_listener(listener).await;
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        std::fs::remove_file(&path).unwrap();
        let listener = state.tunnel_runtime.listen(&state, service).await.unwrap();
        stop_listener(listener).await;
        assert!(!path.exists());
        std::fs::remove_file(target).unwrap();
        std::fs::remove_dir(directory).unwrap();
        std::fs::remove_dir(&state.config.runtime_dir).unwrap();
    }
    use super::*;
    use crate::{create_tunnel, TunnelInput};
    use axum::{extract::State, Json};
    use nexo_tunnel::identity::write_message;
    use tokio::io::{AsyncBufReadExt, BufReader};

    type ClientStream = tokio_rustls::client::TlsStream<TcpStream>;

    #[tokio::test]
    async fn busy_data_session_keeps_the_live_stream_and_serves_the_waiter() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (state, _) = crate::tests::domain_fixture();
        populate(&state);
        let config = test_client_config(&state, "mine");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(serve(state.clone(), listener, true));
        let tls = tokio_rustls::TlsConnector::from(config)
            .connect(
                nexo_tunnel::identity::SERVER_NAME.try_into().unwrap(),
                TcpStream::connect(address).await.unwrap(),
            )
            .await
            .unwrap();
        let mut mux = nexo_tunnel::yamux_connection(tls, yamux::Mode::Client);
        let (accepted, mut streams) = mpsc::channel(2);
        let agent = tokio::spawn(async move {
            while let Ok(Some(stream)) = nexo_tunnel::next_inbound(&mut mux).await {
                accepted
                    .send(nexo_tunnel::into_tokio_io(stream))
                    .await
                    .unwrap();
            }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(session) = state
                    .tunnel_runtime
                    .connections
                    .lock()
                    .await
                    .data
                    .get_mut("mine")
                {
                    session
                        .permits
                        .forget_permits(nexo_tunnel::FORWARDING_SLOTS - 1);
                    break;
                }
                tokio::task::yield_now().await;
            }
            let service = Service {
                id: "own".into(),
                tenant: "default".into(),
                device: "mine".into(),
                revision: 2,
                protocol: "tcp".into(),
                compression_enabled: false,
                port: None,
            };
            let cancel = CancellationToken::new();
            let (mut first, socket) = tokio::io::duplex(128);
            handoff(&state, &service, Box::new(socket), None, &cancel).await;
            let mut live = streams.recv().await.unwrap();
            nexo_tunnel::read_logical_header(&mut live).await.unwrap();
            let (mut second, socket) = tokio::io::duplex(128);
            let waiter = handoff(&state, &service, Box::new(socket), None, &cancel);
            tokio::pin!(waiter);
            assert!(
                futures_util::poll!(&mut waiter).is_pending(),
                "已有流仍占用唯一许可"
            );
            live.write_all(b"a").await.unwrap();
            assert_eq!(first.read_u8().await.unwrap(), b'a');
            drop(first);
            drop(live);
            waiter.await;
            let mut next = streams.recv().await.unwrap();
            nexo_tunnel::read_logical_header(&mut next).await.unwrap();
            next.write_all(b"b").await.unwrap();
            assert_eq!(second.read_u8().await.unwrap(), b'b');
        })
        .await
        .unwrap();
        state.tunnel_runtime.stop.cancel();
        server.await.unwrap().unwrap();
        agent.abort();
    }

    fn test_client_config(state: &AppState, device: &str) -> Arc<rustls::ClientConfig> {
        let key = rcgen::KeyPair::generate().unwrap();
        let csr = rcgen::CertificateParams::new(Vec::<String>::new())
            .unwrap()
            .serialize_request(&key)
            .unwrap()
            .pem()
            .unwrap();
        let certificate = state.authority.issue_device(&csr, device).unwrap();
        state.db.lock().unwrap().execute(
            "INSERT INTO device_identities (device_id,secret_digest,created_at) VALUES (?1,?2,0)",
            params![device, crate::identity_runtime::fingerprint(&certificate).unwrap()],
        ).unwrap();
        nexo_tunnel::identity::client_config(
            &state.authority.ca_pem(),
            &certificate,
            &key.serialize_pem(),
        )
        .unwrap()
    }

    // 使用真实 mTLS 和生产控制循环，仅替换 accept 的来源地址以模拟不同公网出口。
    async fn test_control_connection(
        state: &AppState,
        config: Arc<rustls::ClientConfig>,
        peer: &str,
    ) -> (ClientStream, JoinHandle<Result<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = state.clone();
        let peer = peer.parse().unwrap();
        let task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await?;
            let stream = TlsAcceptor::from(state.authority.server_config())
                .accept(socket)
                .await?;

            let (device, fingerprint) = authenticated_device(&state, &stream)?;
            control_session(state, stream, device, fingerprint, peer).await
        });
        let client = tokio::time::timeout(Duration::from_secs(3), async {
            tokio_rustls::TlsConnector::from(config)
                .connect(
                    nexo_tunnel::identity::SERVER_NAME.try_into().unwrap(),
                    TcpStream::connect(address).await.unwrap(),
                )
                .await
                .unwrap()
        })
        .await
        .unwrap();
        (client, task)
    }

    async fn test_hello(client: &mut ClientStream, device: &str) {
        write_message(
            client,
            &AgentControlMessage::Hello {
                capabilities: vec![],
                device_id: device.into(),
                agent_version: "test".into(),
            },
        )
        .await
        .unwrap();
        let mut response = String::new();
        tokio::time::timeout(
            Duration::from_secs(3),
            BufReader::new(client).read_line(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(
            serde_json::from_str::<ServerControlMessage>(&response).unwrap(),
            ServerControlMessage::HelloAccepted { .. }
        ));
    }

    #[tokio::test]
    async fn transport_policy_is_scoped_persisted_and_negotiated() {
        use crate::Path;
        let (state, headers) = crate::tests::domain_fixture();
        populate(&state);
        let save = |id: &str, mode: &str, headers| {
            settings::update(
                State(state.clone()),
                headers,
                Path(id.into()),
                Json(settings::Input { mode: mode.into() }),
            )
        };
        let mut missing = headers.clone();
        missing.remove("x-nexo-csrf");
        assert_eq!(
            save("mine", "tcp", missing).await.unwrap_err().status,
            axum::http::StatusCode::FORBIDDEN
        );
        assert_eq!(
            save("foreign", "tcp", headers.clone())
                .await
                .unwrap_err()
                .status,
            axum::http::StatusCode::NOT_FOUND
        );
        assert_eq!(
            save("mine", "invalid", headers.clone())
                .await
                .unwrap_err()
                .status,
            axum::http::StatusCode::BAD_REQUEST
        );
        let saved = save("mine", "tcp", headers.clone()).await.unwrap().0;
        assert_eq!(saved["mode"], "tcp");
        assert_eq!(saved["online"], false);
        let config = test_client_config(&state, "mine");
        let (mut client, task) = test_control_connection(&state, config.clone(), "127.0.0.1").await;
        test_hello(&mut client, "mine").await;
        assert_eq!(
            save("mine", "auto", headers.clone())
                .await
                .unwrap_err()
                .status,
            axum::http::StatusCode::CONFLICT
        );
        drop(client);
        let _ = task.await;
        let (mut client, task) = test_control_connection(&state, config, "127.0.0.1").await;
        write_message(
            &mut client,
            &AgentControlMessage::Hello {
                capabilities: vec![nexo_protocol::transport::CAPABILITY.into()],
                device_id: "mine".into(),
                agent_version: "test".into(),
            },
        )
        .await
        .unwrap();
        let mut lines = BufReader::new(client).lines();
        let reply = lines.next_line().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&reply).unwrap()["stream_transport"],
            "tcp"
        );
        let _ = save("mine", "inherit", headers).await.unwrap();
        let reply = lines.next_line().await.unwrap().unwrap();
        assert!(matches!(
            serde_json::from_str::<ServerControlMessage>(&reply).unwrap(),
            ServerControlMessage::TransportSettings { mode: None }
        ));
        drop(lines);
        let _ = task.await;
    }

    #[tokio::test]
    async fn heartbeat_timeout_keeps_io_diagnostics_and_disconnects_device() {
        let (state, _) = crate::tests::domain_fixture();
        populate(&state);
        let config = test_client_config(&state, "mine");
        let (mut client, task) = test_control_connection(&state, config, "8.8.8.8").await;
        test_hello(&mut client, "mine").await;
        // 真实 TLS 握手完成后暂停测试时钟，保留生产环境的 45 秒超时和清理路径。
        tokio::time::pause();
        let error = tokio::time::timeout(Duration::from_secs(50), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        let detail = format!("{error:#}");
        assert!(detail.contains("设备心跳超时（45 秒）"), "{detail}");
        assert!(detail.contains("device_id=mine peer=8.8.8.8"), "{detail}");
        assert!(
            detail.contains("最后接收：[") && detail.contains("最后发送：["),
            "{detail}"
        );
        assert_eq!(detail.matches("累计 1 条").count(), 2, "{detail}");
        assert!(state.tunnel_runtime.agent_public_ipv4s().await.is_empty());
        assert_eq!(
            state
                .db
                .lock()
                .unwrap()
                .query_row("SELECT status FROM devices WHERE id='mine'", [], |r| r
                    .get::<_, String>(
                    0
                ))
                .unwrap(),
            "offline"
        );
        drop(client);
    }

    #[tokio::test]
    async fn direct_alpn_requires_capable_control_and_keeps_data_stream_restrictions() {
        use nexo_protocol::direct::{
            Request as DirectRequest, Response as DirectResponse, ALPN, CAPABILITY,
        };
        let (state, _) = crate::tests::domain_fixture();
        populate(&state);
        let config = test_client_config(&state, "mine");
        let (mut control, control_task) =
            test_control_connection(&state, config.clone(), "8.8.8.8").await;
        write_message(
            &mut control,
            &AgentControlMessage::Hello {
                device_id: "mine".into(),
                agent_version: "test".into(),
                capabilities: vec![CAPABILITY.into()],
            },
        )
        .await
        .unwrap();
        let mut line = String::new();
        BufReader::new(&mut control)
            .read_line(&mut line)
            .await
            .unwrap();
        assert!(state.tunnel_runtime.direct_session("mine").await.is_some());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(serve(state.clone(), listener, true));
        for management in [false, true] {
            let mut tls = (*config).clone();
            if management {
                tls.alpn_protocols = vec![ALPN.to_vec()];
            }
            let stream = tokio_rustls::TlsConnector::from(Arc::new(tls))
                .connect(
                    nexo_tunnel::identity::SERVER_NAME.try_into().unwrap(),
                    TcpStream::connect(address).await.unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                stream.get_ref().1.alpn_protocol(),
                if management { Some(ALPN) } else { None }
            );
            let mut mux = nexo_tunnel::yamux_connection(stream, yamux::Mode::Client);
            let outbound = nexo_tunnel::new_outbound(&mut mux).await.unwrap();
            let driver = tokio::spawn(async move { nexo_tunnel::next_inbound(&mut mux).await });
            let mut stream = nexo_tunnel::into_tokio_io(outbound);
            let sent = write_message(
                &mut stream,
                &DirectRequest::Sync {
                    analytics: None,
                    addresses: vec!["2001:4860::1".into()],
                    reports: vec![],
                },
            )
            .await;
            let mut reply = String::new();
            let result = tokio::time::timeout(
                Duration::from_secs(3),
                BufReader::new(&mut stream).read_line(&mut reply),
            )
            .await
            .unwrap();
            if management {
                sent.unwrap();
                result.unwrap();
                assert!(matches!(
                    serde_json::from_str::<DirectResponse>(&reply).unwrap(),
                    DirectResponse::Services { .. }
                ));
                assert_eq!(
                    state
                        .db
                        .lock()
                        .unwrap()
                        .query_row(
                            "SELECT selected_address FROM direct_agents WHERE device_id='mine'",
                            [],
                            |r| r.get::<_, String>(0)
                        )
                        .unwrap(),
                    "2001:4860::1"
                );
                state
                    .tunnel_runtime
                    .direct_session("mine")
                    .await
                    .unwrap()
                    .cancel();
                assert!(tokio::time::timeout(Duration::from_secs(3), driver)
                    .await
                    .is_ok());
            } else {
                assert!(
                    result.is_err() || reply.is_empty(),
                    "普通数据通道不得接受设备主动管理流"
                );
                driver.abort();
            }
        }
        drop(control);
        let _ = test_session_finished(control_task).await;
        state.tunnel_runtime.stop.cancel();
        server.await.unwrap().unwrap();
    }

    async fn test_session_finished(task: JoinHandle<Result<()>>) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap()
    }

    #[test]
    fn agent_exit_requires_public_ipv4_and_normalizes_mapped_addresses() {
        for address in [
            "0.0.0.0",
            "0.1.2.3",
            "10.1.2.3",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.1.2",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "198.18.0.1",
            "198.19.255.254",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "239.255.255.255",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::8.8.8.8",
            "fc00::1",
            "2001:4860::8888",
            "::ffff:192.168.1.2",
            "::ffff:100.64.0.1",
        ] {
            assert_eq!(public_ipv4(address.parse().unwrap()), None, "{address}");
        }
        for address in [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "192.0.1.1",
            "198.17.255.255",
            "198.20.0.1",
            "223.255.255.254",
        ] {
            assert_eq!(
                public_ipv4(address.parse().unwrap()),
                Some(address.parse().unwrap()),
                "{address}"
            );
        }
        assert_eq!(
            public_ipv4("::ffff:8.8.8.8".parse().unwrap()),
            Some("8.8.8.8".parse().unwrap())
        );
    }

    #[tokio::test]
    async fn exit_is_unavailable_until_certificate_identity_and_hello_are_accepted() {
        let (state, _) = crate::tests::domain_fixture();
        populate(&state);
        let config = test_client_config(&state, "mine");
        let (mut client, task) = test_control_connection(&state, config.clone(), "8.8.8.8").await;
        assert!(state.tunnel_runtime.agent_public_ipv4s().await.is_empty());
        write_message(
            &mut client,
            &AgentControlMessage::Hello {
                capabilities: vec![],
                device_id: "foreign".into(),
                agent_version: "test".into(),
            },
        )
        .await
        .unwrap();
        assert!(test_session_finished(task).await.is_err());
        assert!(state.tunnel_runtime.agent_public_ipv4s().await.is_empty());
        state
            .db
            .lock()
            .unwrap()
            .execute(
                "UPDATE device_identities SET secret_digest='revoked' WHERE device_id='mine'",
                [],
            )
            .unwrap();
        let (_client, task) = test_control_connection(&state, config, "8.8.8.8").await;
        assert!(test_session_finished(task).await.is_err());
        assert!(state.tunnel_runtime.agent_public_ipv4s().await.is_empty());
    }

    #[tokio::test]
    async fn new_exit_survives_old_connection_cleanup_and_disconnect_only_removes_its_device() {
        let (state, _) = crate::tests::domain_fixture();
        populate(&state);
        let config = test_client_config(&state, "mine");
        let foreign = test_client_config(&state, "foreign");
        let (mut old, old_task) = test_control_connection(&state, config.clone(), "8.8.8.8").await;
        test_hello(&mut old, "mine").await;
        let (mut other, other_task) = test_control_connection(&state, foreign, "9.9.9.9").await;
        test_hello(&mut other, "foreign").await;
        let (mut new, new_task) = test_control_connection(&state, config, "::ffff:1.1.1.1").await;
        test_hello(&mut new, "mine").await;
        test_session_finished(old_task).await.unwrap();
        assert_eq!(
            state.tunnel_runtime.agent_public_ipv4s().await,
            HashMap::from([
                ("mine".into(), "1.1.1.1".parse().unwrap()),
                ("foreign".into(), "9.9.9.9".parse().unwrap()),
            ])
        );
        drop(new);
        assert!(test_session_finished(new_task).await.is_err());
        assert_eq!(
            state.tunnel_runtime.agent_public_ipv4s().await,
            HashMap::from([("foreign".into(), "9.9.9.9".parse().unwrap())])
        );
        state.tunnel_runtime.shutdown().await;
        test_session_finished(other_task).await.unwrap();
        assert!(state.tunnel_runtime.agent_public_ipv4s().await.is_empty());
    }

    #[tokio::test]
    async fn failed_registration_preserves_the_existing_session_and_exit() {
        let (state, _) = crate::tests::domain_fixture();
        populate(&state);
        let config = test_client_config(&state, "mine");
        let (mut old, old_task) = test_control_connection(&state, config.clone(), "8.8.8.8").await;
        test_hello(&mut old, "mine").await;
        state.db.lock().unwrap().execute_batch(
            "CREATE TRIGGER fail_online BEFORE UPDATE OF status ON devices WHEN NEW.status='online' BEGIN SELECT RAISE(ABORT,'test write failure'); END;",
        ).unwrap();
        let (mut new, new_task) = test_control_connection(&state, config, "1.1.1.1").await;
        write_message(
            &mut new,
            &AgentControlMessage::Hello {
                capabilities: vec![],
                device_id: "mine".into(),
                agent_version: "test".into(),
            },
        )
        .await
        .unwrap();
        assert!(test_session_finished(new_task).await.is_err());
        assert_eq!(
            state.tunnel_runtime.agent_public_ipv4s().await,
            HashMap::from([("mine".into(), "8.8.8.8".parse().unwrap())])
        );
        assert!(!old_task.is_finished());
        state.tunnel_runtime.shutdown().await;
        test_session_finished(old_task).await.unwrap();
    }

    async fn test_udp_connection(
        state: &AppState,
        config: &rustls::ClientConfig,
    ) -> (quinn::Endpoint, quinn::Endpoint, quinn::Connection) {
        let server = quinn::Endpoint::server(
            nexo_tunnel::udp::server_config(&state.authority.server_config()).unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let mut client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        client.set_default_client_config(nexo_tunnel::udp::client_config(config).unwrap());
        let (outgoing, incoming) = tokio::join!(
            client
                .connect(
                    server.local_addr().unwrap(),
                    nexo_tunnel::identity::SERVER_NAME
                )
                .unwrap(),
            async { server.accept().await.unwrap().await.unwrap() }
        );
        let certs = incoming
            .peer_identity()
            .unwrap()
            .downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
            .unwrap();
        let (device, _) = authenticated_certificate(state, certs[0].as_ref()).unwrap();
        state
            .tunnel_runtime
            .connections
            .lock()
            .await
            .udp
            .insert(device, nexo_tunnel::udp::Peer::new(incoming));
        (server, client, outgoing.unwrap())
    }

    #[test]
    fn current_agent_receives_all_protocols() {
        let (state, _) = crate::tests::domain_fixture();
        populate(&state);
        state.db.lock().unwrap().execute_batch("UPDATE tunnels SET protocol='tcp_udp' WHERE id='own'; INSERT INTO tunnels(id,tenant_id,device_id,name,protocol,local_address,local_port,created_at,updated_at) VALUES('udp','default','mine','udp','udp','localhost',1234,0,0)").unwrap();
        let new = desired_tunnels(&state, "mine").unwrap();
        assert_eq!(new.len(), 2);
        assert!(new.iter().any(|t| t.protocol == "tcp_udp"));
    }

    #[test]
    fn healthy_remote_keeps_mixed_service_ready_without_reviving_local_health() {
        let (state, _) = crate::tests::domain_fixture();
        populate(&state);
        {
            let db = state.db.lock().unwrap();
            db.execute("INSERT INTO relay_nodes(id,name,approved,last_seen,created_at) VALUES('remote','remote',1,?1,0)",[unix_now()]).unwrap();
            db.execute(
                "INSERT INTO relay_node_grants VALUES('remote','default')",
                [],
            )
            .unwrap();
            db.execute("INSERT INTO service_nodes VALUES('own','remote')", [])
                .unwrap();
            db.execute("INSERT INTO relay_service_health(node_id,service_id,revision,healthy,checked_at) SELECT 'remote',id,apply_revision,1,?1 FROM tunnels WHERE id='own'",[unix_now()]).unwrap();
            db.execute("INSERT INTO relay_public_health(node_id,service_id,revision,healthy,checked_at) SELECT 'remote',id,apply_revision,1,?1 FROM tunnels WHERE id='own'",[unix_now()]).unwrap();
            db.execute("INSERT INTO tunnel_applied_states(tunnel_id,revision,status,updated_at) VALUES('own',2,'ready',?1)",[unix_now()]).unwrap();
        }
        refresh_status(
            &state,
            &HashMap::new(),
            &["mine".into()],
            &[],
            &HashMap::new(),
        )
        .unwrap();
        let db = state.db.lock().unwrap();
        assert_eq!(
            db.query_row("SELECT apply_status FROM tunnels WHERE id='own'", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "ready"
        );
        assert!(!db.query_row("SELECT healthy FROM relay_service_health WHERE node_id='local' AND service_id='own'",[],|r|r.get::<_,bool>(0)).unwrap());
        // 远端撤出且本机刚失效时，不能先读本机上一轮健康再发布整体 ready。
        db.execute(
            "UPDATE relay_public_health SET healthy=0 WHERE node_id='remote'",
            [],
        )
        .unwrap();
        db.execute(
            "UPDATE relay_service_health SET healthy=1 WHERE node_id='local'",
            [],
        )
        .unwrap();
        db.execute("INSERT INTO relay_public_health(node_id,service_id,revision,healthy,checked_at) VALUES('local','own',2,1,?1)",[unix_now()]).unwrap();
        drop(db);
        refresh_status(
            &state,
            &HashMap::new(),
            &["mine".into()],
            &[],
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(
            state
                .db
                .lock()
                .unwrap()
                .query_row(
                    "SELECT apply_status,apply_error FROM tunnels WHERE id='own'",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                )
                .unwrap(),
            ("checking".into(), Some("暂无可用 IPv4 入口".into()))
        );
    }

    #[test]
    fn local_origin_certificate_failure_remains_available_in_node_details() {
        let (state, headers) = crate::tests::domain_fixture();
        populate(&state);
        {
            let db = state.db.lock().unwrap();
            db.execute("INSERT INTO tunnel_applied_states(tunnel_id,revision,status,error_message,updated_at) VALUES('own',2,'failed','本地 HTTPS 证书验证失败: UnknownIssuer',?1)", [unix_now()]).unwrap();
        }
        refresh_status(
            &state,
            &HashMap::from([("own".into(), None)]),
            &["mine".into()],
            &["mine".into()],
            &HashMap::new(),
        )
        .unwrap();
        let db = state.db.lock().unwrap();
        let tunnel = crate::query_tunnels(&db, "default", Some("own"), &headers, 80, None)
            .unwrap()
            .remove(0);
        let local = tunnel
            .node_statuses
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["node_id"] == "local")
            .unwrap();
        assert_eq!(local["error"], "本地 HTTPS 证书验证失败: UnknownIssuer");
        assert!(local["public_probe"]["checked_at"].is_null());
    }

    #[test]
    fn combined_status_is_not_published_before_udp_is_aggregated() {
        let (state, _) = crate::tests::domain_fixture();
        populate(&state);
        state.db.lock().unwrap().execute_batch("UPDATE tunnels SET protocol='tcp_udp',apply_status='partial' WHERE id='own'; INSERT INTO tunnel_applied_states(tunnel_id,revision,status,updated_at) VALUES('own',2,'ready',0)").unwrap();
        let listeners = HashMap::from([("own".into(), None)]);
        let statuses = refresh_status(
            &state,
            &listeners,
            &["mine".into()],
            &["mine".into()],
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(statuses["own"].1.status, "ready");
        let persisted: String = state
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT apply_status FROM tunnels WHERE id='own'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            persisted, "partial",
            "不能将 TCP 检查结果单独发布为组合服务状态"
        );
    }

    #[tokio::test]
    async fn cancellation_identity_recovery_and_removed_ownership_revoke_exits() {
        for reason in ["cancel", "identity", "workspace", "device", "tenant"] {
            let (state, _) = crate::tests::domain_fixture();
            populate(&state);
            let config = test_client_config(&state, "mine");
            let (mut client, task) =
                test_control_connection(&state, config.clone(), "8.8.8.8").await;
            test_hello(&mut client, "mine").await;
            let (_udp_server, _udp_client, udp_connection) =
                test_udp_connection(&state, &config).await;
            assert_eq!(state.tunnel_runtime.agent_public_ipv4s().await.len(), 1);
            match reason {
                "cancel" => state.tunnel_runtime.connections.lock().await.control["mine"]
                    .cancel
                    .cancel(),
                "identity" => state
                    .tunnel_runtime
                    .replace_identity("mine", || Ok(()))
                    .await
                    .unwrap(),
                "workspace" => state
                    .tunnel_runtime
                    .remove_workspace(|| {
                        state
                            .db
                            .lock()
                            .unwrap()
                            .execute("DELETE FROM tenants WHERE id='default'", [])
                            .unwrap();
                        Ok((vec!["mine".into()], vec!["own".into()]))
                    })
                    .await
                    .unwrap(),
                "device" | "tenant" => {
                    let query = if reason == "device" {
                        "DELETE FROM devices WHERE id='mine'"
                    } else {
                        "UPDATE tenants SET enabled=0 WHERE id='default'"
                    };
                    state.db.lock().unwrap().execute(query, []).unwrap();
                    state.tunnel_runtime.reconcile(&state).await.unwrap();
                }
                _ => unreachable!(),
            }
            assert!(
                state.tunnel_runtime.agent_public_ipv4s().await.is_empty(),
                "{reason}"
            );
            test_session_finished(task).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), udp_connection.closed())
                .await
                .expect("撤销必须关闭 UDP 通道");
            assert!(!state
                .tunnel_runtime
                .connections
                .lock()
                .await
                .udp
                .contains_key("mine"));
            state.tunnel_runtime.shutdown().await;
        }
    }

    fn populate(state: &AppState) {
        state.db.lock().unwrap().execute_batch("INSERT INTO tenants(id,name,created_at) VALUES ('other','other',0);
        INSERT INTO devices (id,tenant_id,name,status,created_at,updated_at) VALUES ('mine','default','mine','online',0,0),('foreign','other','foreign','online',0,0);
        INSERT INTO tunnels (id,tenant_id,device_id,name,protocol,local_address,local_port,enabled,apply_revision,created_at,updated_at) VALUES ('own','default','mine','own','tcp','127.0.0.1',1234,1,2,0,0),('foreign','other','foreign','foreign','tcp','127.0.0.1',1234,1,1,0,0);").unwrap();
    }
    #[test]
    fn warmed_grant_does_not_wait_for_db_and_revocation_is_immediate() {
        let (state, _) = crate::tests::domain_fixture();
        populate(&state);
        let service = Service {
            id: "own".into(),
            device: "mine".into(),
            tenant: "default".into(),
            revision: 2,
            protocol: "tcp".into(),
            port: None,
            compression_enabled: false,
        };
        assert!(allowed(&state, &service, "mine").unwrap());
        let db = state.db.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let other = state.clone();
        let s = service.clone();
        let worker = std::thread::spawn(move || tx.send(allowed(&other, &s, "mine").unwrap()));
        let hit = rx.recv_timeout(Duration::from_secs(1));
        db.execute("UPDATE tenants SET enabled=0 WHERE id='default'", [])
            .unwrap();
        drop(db);
        worker.join().unwrap().unwrap();
        assert_eq!(hit, Ok(true));
        assert!(!allowed(&state, &service, "mine").unwrap());
        state
            .db
            .lock()
            .unwrap()
            .execute("UPDATE tenants SET enabled=1 WHERE id='default'", [])
            .unwrap();
        assert!(allowed(&state, &service, "mine").unwrap());
        state
            .db
            .lock()
            .unwrap()
            .execute("DELETE FROM service_nodes WHERE service_id='own'", [])
            .unwrap();
        assert!(!allowed(&state, &service, "mine").unwrap());
    }

    #[test]
    fn status_batches_skip_unchanged_rows_and_reject_stale_or_deleted_updates() {
        let (state, _) = crate::tests::domain_fixture();
        populate(&state);
        let update = |revision, error: Option<&str>, protocols: Option<&str>| StatusUpdate {
            id: "own".into(),
            revision,
            status: "ready".into(),
            error: error.map(str::to_owned),
            protocols: protocols.map(str::to_owned),
        };
        save_statuses(&state, vec![update(2, Some("故障"), Some("{}"))]).unwrap();
        let count = || state.db.lock().unwrap().total_changes();
        let before = count();
        save_statuses(&state, vec![update(2, Some("故障"), Some("{}"))]).unwrap();
        assert_eq!(count(), before);
        save_statuses(&state, vec![update(2, None, Some("{}"))]).unwrap();
        assert_eq!(count(), before + 1, "NULL 错误恢复必须落库");
        save_statuses(
            &state,
            vec![update(2, None, Some(r#"{"tcp":{"status":"ready"}}"#))],
        )
        .unwrap();
        assert_eq!(count(), before + 2, "协议明细变化必须落库");
        save_statuses(
            &state,
            vec![update(2, None, None), update(1, Some("迟到"), Some("{}"))],
        )
        .unwrap();
        assert_eq!(count(), before + 2, "反代保留明细，旧版本不覆盖");
        state
            .db
            .lock()
            .unwrap()
            .execute("UPDATE tunnels SET deleted_at=1 WHERE id='own'", [])
            .unwrap();
        let before = count();
        save_statuses(&state, vec![update(2, Some("迟到"), Some("{}"))]).unwrap();
        assert_eq!(count(), before);
    }

    #[test]
    fn failed_status_batch_rolls_back_earlier_rows() {
        let (state, _) = crate::tests::domain_fixture();
        populate(&state);
        state.db.lock().unwrap().execute_batch("CREATE TRIGGER reject_status BEFORE UPDATE ON tunnels WHEN NEW.id='foreign' BEGIN SELECT RAISE(ABORT,'test failure'); END;").unwrap();
        let updates = [("own", 2), ("foreign", 1)]
            .into_iter()
            .map(|(id, revision)| StatusUpdate {
                id: id.into(),
                revision,
                status: "ready".into(),
                error: None,
                protocols: None,
            })
            .collect();
        assert!(save_statuses(&state, updates).is_err());
        let status: String = state
            .db
            .lock()
            .unwrap()
            .query_row("SELECT apply_status FROM tunnels WHERE id='own'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_ne!(status, "ready");
    }
    #[test]
    fn reports_cannot_cross_device_boundary_or_overwrite_a_newer_revision() {
        let (state, _) = crate::tests::domain_fixture();
        populate(&state);
        let report = |id: &str, revision| TunnelApplyResult {
            protocol_statuses: Default::default(),
            tunnel_id: id.into(),
            revision,
            applied: true,
            status: "ready".into(),
            error_message: None,
        };
        let accepted = apply_results(
            &state,
            "mine",
            vec![report("foreign", 1), report("own", 1), report("own", 2)],
        )
        .unwrap();
        assert_eq!(accepted, vec!["own"]);
        let db = state.db.lock().unwrap();
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM tunnel_applied_states", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            db.query_row(
                "SELECT revision FROM tunnel_applied_states WHERE tunnel_id='own'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
    }
    #[tokio::test]
    async fn foreign_agent_is_rejected_and_port_conflicts_remain_visible() {
        let (state, headers) = crate::tests::domain_fixture();
        populate(&state);
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = occupied.local_addr().unwrap().port();
        let input = |device: &str| TunnelInput {
            node_group_id: None,
            node_ids: None,
            distribution_mode: None,
            preferred_node_id: None,
            icon_id: None,
            icon_upload: None,
            https_port: None,
            ipv6_direct_enabled: None,
            http_redirect_enabled: None,
            compression_enabled: None,
            access_mode: None,
            access_password: None,
            service_mode: None,
            device_id: Some(device.into()),
            name: "test".into(),
            protocol: "tcp".into(),
            origin_protocol: None,
            origin_tls_verification: None,
            origin_ca_pem: None,
            local_address: "127.0.0.1".into(),
            local_port: 1234,
            public_port: Some(port),
            hostname: None,
            enabled: Some(true),
            public_domain_id: None,
            lan_redirect_enabled: None,
        };
        assert_eq!(
            create_tunnel(
                State(state.clone()),
                headers.clone(),
                Json(input("foreign"))
            )
            .await
            .unwrap_err()
            .status,
            axum::http::StatusCode::BAD_REQUEST
        );
        let created = create_tunnel(State(state.clone()), headers, Json(input("mine")))
            .await
            .unwrap()
            .0;
        assert_eq!(created.apply_status, "failed");
        assert!(created.apply_error.unwrap().contains("无法建立服务入口"));
        drop(occupied);
        state.tunnel_runtime.reconcile(&state).await.unwrap();
        assert!(state
            .tunnel_runtime
            .connections
            .lock()
            .await
            .listeners
            .contains_key(&created.id));
        state.tunnel_runtime.shutdown().await;
    }
}
