//! 原生 VPS 数据面。仅内存持有控制器授权快照；冷启动及失联均不会从旧磁盘配置开放业务。
use anyhow::{Context, Result};
use axum::{extract::State, http::StatusCode, response::IntoResponse, routing::get, Router};
use nexo_core::unix_now;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    caddy::{CaddyRuntimeConfig, CaddySupervisor, Settings},
    routes,
};
use futures_util::StreamExt;
use nexo_protocol::nodes::{self as wire, Snapshot};
use nexo_tunnel::{identity, LogicalStreamHeader};
use std::{
    collections::HashMap,
    fs,
    net::Ipv4Addr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch, Mutex as AsyncMutex},
    task::JoinSet,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_util::{
    codec::{FramedRead, LinesCodec},
    sync::CancellationToken,
};
#[path = "runtime_budget.rs"]
mod budget;

#[derive(serde::Serialize, Deserialize)]
struct NodeIdentity {
    server_url: String,
    id: String,
    certificate: String,
    ca: String,
    key: String,
    control_endpoint: String,
    data_port: u16,
}
struct Open {
    service: wire::Service,
    socket: TcpStream,
    cancel: CancellationToken,
    permit: nexo_tunnel::lanes::Permit,
}
#[derive(Clone)]
struct Session {
    public_ipv4: Option<Ipv4Addr>,
    pool: Arc<nexo_tunnel::lanes::Pool<Open>>,
}
impl Session {
    async fn open(&self, service: &wire::Service, socket: TcpStream, cancel: &CancellationToken) {
        self.pool
            .send(cancel, |permit| Open {
                service: service.clone(),
                socket,
                cancel: cancel.clone(),
                permit,
            })
            .await;
    }
}
/// 所有监听和会话受同一个快照约束；更新配置会取消旧服务的已有连接。
struct Runtime {
    snapshot: watch::Sender<Snapshot>,
    analytics: Arc<nexo_core::telemetry::Hub>,
    sessions: AsyncMutex<HashMap<String, Session>>,
    connections: Arc<AtomicU64>,
    health: AsyncMutex<Vec<wire::ServiceHealth>>,
    access: AsyncMutex<Option<mpsc::Sender<Access>>>,
    configured: AtomicBool,
    stop: CancellationToken,
    caddy: AsyncMutex<Option<Arc<CaddySupervisor>>>,
}
struct Access {
    request: wire::Request,
    reply: budget::Reply,
}
struct Listener {
    service: wire::Service,
    cancel: CancellationToken,
    port: u16,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Listener {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

pub async fn run(
    directory: PathBuf,
    server_url: Option<String>,
    enroll: bool,
    enroll_only: bool,
) -> Result<()> {
    let path = directory.join("node-identity.json");
    let identity: NodeIdentity = if path.exists() {
        serde_json::from_slice(&fs::read(&path)?)?
    } else {
        anyhow::ensure!(enroll, "请先使用一键安装命令接入节点");
        let server_url = server_url.context("首次接入缺少 --server-url")?;
        let url = reqwest::Url::parse(&server_url)?;
        anyhow::ensure!(
            url.scheme() == "https"
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "管理地址必须是 HTTPS，不得包含凭据或查询参数"
        );
        let mut token = String::new();
        std::io::stdin().read_line(&mut token)?;
        let key = rcgen::KeyPair::generate()?;
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new())?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        let csr = params.serialize_request(&key)?.pem()?;
        let client = nexo_core::http_client_builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let response = client
            .post(format!(
                "{}/api/v1/node/register",
                server_url.trim_end_matches('/')
            ))
            .json(&wire::Register {
                token: token.trim().into(),
                csr,
            })
            .send()
            .await?;
        anyhow::ensure!(
            response.status().is_success(),
            "节点注册失败（HTTP {}），请检查接入凭证与管理地址",
            response.status()
        );
        let registered: wire::Registered = response.json().await?;
        let result = NodeIdentity {
            server_url,
            id: registered.id,
            certificate: registered.certificate,
            ca: registered.ca,
            key: key.serialize_pem(),
            control_endpoint: registered.control_endpoint,
            data_port: registered.data_port,
        };
        identity::node_server_config(&result.ca, &result.certificate, &result.key)?;
        identity::write_private_file(&path, &serde_json::to_vec(&result)?)?;
        result
    };
    if enroll_only {
        return Ok(());
    }
    let identity = Arc::new(identity);
    let (snapshot, _) = watch::channel(Snapshot::default());
    let runtime = Arc::new(Runtime {
        snapshot,
        analytics: Arc::new(nexo_core::telemetry::Hub::persistent(&directory)?),
        sessions: Default::default(),
        connections: Default::default(),
        health: Default::default(),
        access: Default::default(),
        configured: AtomicBool::new(false),
        stop: CancellationToken::new(),
        caddy: Default::default(),
    });
    let _geoip_refresh = runtime.analytics.start_geoip_refresh();
    let mut tasks = JoinSet::new();
    tasks.spawn(control(runtime.clone(), identity.clone()));
    tasks.spawn(data(runtime.clone(), identity.clone()));
    tasks.spawn(listeners(runtime.clone(), directory, identity.id.clone()));
    let health = runtime.clone();
    let instance = uuid::Uuid::new_v4().to_string();
    tasks.spawn(async move {
        let socket = TcpListener::bind("127.0.0.1:8282").await?;
        axum::serve(
            socket,
            Router::new().route(
                "/health",
                get(move || {
                    let r = health.clone();
                    let instance = instance.clone();
                    async move {
                        let ready = r.configured.load(Ordering::Acquire)
                            && r.access.lock().await.is_some()
                            && r.health.lock().await.iter().all(|s| s.ready)
                            && r.caddy.lock().await.is_some();
                        (
                            if ready {
                                StatusCode::OK
                            } else {
                                StatusCode::SERVICE_UNAVAILABLE
                            },
                            axum::Json(
                                json!({"version":env!("CARGO_PKG_VERSION"),"instance":instance}),
                            ),
                        )
                    }
                }),
            ),
        )
        .await?;
        anyhow::Ok(())
    });
    let result = tokio::select! {
        _=crate::shutdown_signal()=>Ok(()),
        result=tasks.join_next()=>match result {Some(Ok(result))=>result,Some(Err(error))=>Err(error.into()),None=>Err(anyhow::anyhow!("节点任务为空"))}
    };
    runtime.snapshot.send_replace(Snapshot::default());
    runtime.stop.cancel();
    if let Some(caddy) = runtime.caddy.lock().await.take() {
        if let Err(error) = caddy.shutdown().await {
            tracing::warn!("节点 Caddy 关闭未完成：{error:#}");
        }
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    result
}
async fn control(runtime: Arc<Runtime>, identity: Arc<NodeIdentity>) -> Result<()> {
    loop {
        let result = control_session(&runtime, &identity).await;
        // 不复用上一条管理连接的授权；管理通道恢复后重新下发完整快照。
        runtime.configured.store(false, Ordering::Release);
        runtime.snapshot.send_replace(Snapshot::default());
        *runtime.access.lock().await = None;
        if let Err(error) = result {
            tracing::warn!("节点管理连接中断，将重新连接：{error:#}");
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}
async fn control_session(runtime: &Arc<Runtime>, saved: &NodeIdentity) -> Result<()> {
    let tls = TlsConnector::from(identity::client_config(
        &saved.ca,
        &saved.certificate,
        &saved.key,
    )?);
    let socket = tokio::time::timeout(
        Duration::from_secs(10),
        TcpStream::connect(&saved.control_endpoint),
    )
    .await??;
    let stream = tokio::time::timeout(
        Duration::from_secs(10),
        tls.connect(
            rustls::pki_types::ServerName::try_from(identity::SERVER_NAME.to_owned())?,
            socket,
        ),
    )
    .await??;
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = FramedRead::new(
        read,
        LinesCodec::new_with_max_length(identity::MAX_CONTROL_FRAME),
    );
    let mut interval = tokio::time::interval(Duration::from_secs(10));
    let (sender, mut access) = mpsc::channel::<Access>(32);
    *runtime.access.lock().await = Some(sender);
    let (usage_sender, mut usage) = mpsc::unbounded_channel();
    let mut requests = HashMap::new();
    let mut sequence = 0u64;
    let mut pending_analytics = None;
    let mut analytics_supported = false;
    let mut analytics_tick = tokio::time::interval(Duration::from_secs(1));
    let deadline = tokio::time::sleep(Duration::from_secs(45));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _=&mut deadline=>anyhow::bail!("管理服务端 45 秒未响应，停止转发"),
            Some(mut call)=access.recv()=>{
                sequence=sequence.wrapping_add(1);
                match &mut call.request {wire::Request::Access{request_id,..}|wire::Request::Budget{request_id,..}=>*request_id=sequence,_=>{}}
                requests.retain(|_,reply:&mut budget::Reply|!reply.closed());
                if call.reply.closed() || requests.len()>=64{continue;}
                tokio::time::timeout_at(deadline.deadline(), identity::write_message(&mut write,&call.request)).await.context("节点管理通道发送超时，停止转发")??;
                requests.insert(sequence,call.reply);
            },
            Some(report)=usage.recv()=>{
                tokio::time::timeout_at(deadline.deadline(),identity::write_message(&mut write,&report)).await.context("节点流量结算发送超时")??;
            },
            _=analytics_tick.tick(),if analytics_supported&&pending_analytics.is_none()=>{
                let batch=runtime.analytics.batch();
                if !batch.events.is_empty(){
                    tokio::time::timeout_at(deadline.deadline(),identity::write_message(&mut write,&wire::Request::Analytics{batch:batch.clone()})).await??;
                    pending_analytics=Some(batch);
                }
            },
            _=interval.tick()=>{
                let services=runtime.health.lock().await.clone();
                let analytics=if pending_analytics.is_none(){Some(runtime.analytics.batch())}else{None};
                tokio::time::timeout_at(deadline.deadline(), identity::write_message(&mut write,&wire::Request::Poll{analytics:analytics.clone(),traffic_quota_supported:true,reverse_proxy_supported:true,version:env!("CARGO_PKG_VERSION").into(),os:operating_system(),architecture:std::env::consts::ARCH.into(),connections:runtime.connections.load(Ordering::Relaxed),services,update:update_report()})).await.context("节点管理通道发送超时，停止转发")??;
                if analytics.is_some(){pending_analytics=analytics;}
            },
            line=lines.next()=>{
                let line=line.context("管理连接关闭")??;
                deadline.as_mut().reset(tokio::time::Instant::now()+Duration::from_secs(45));
                match serde_json::from_str::<wire::Response>(&line)?{
                    wire::Response::AnalyticsAck{id}=>{
                        if let Some(batch)=pending_analytics.take(){
                            if id.as_deref()==Some(batch.events.last().map(|e|e.id.as_str()).unwrap_or("")){runtime.analytics.ack(&batch);}
                        }
                    },
                    wire::Response::State{analytics_ack,snapshot,command}=>{
                        if analytics_ack.is_some(){analytics_supported=true;}
                        if pending_analytics.as_ref().is_some_and(|b:&nexo_core::telemetry::Batch|Some(b.events.last().map(|e|e.id.as_str()).unwrap_or(""))==analytics_ack.as_deref()) {
                            if let Some(batch)=pending_analytics.take(){runtime.analytics.ack(&batch);}
                        }
                        if analytics_ack.is_none() {pending_analytics=None;}
                        if let Some(command)=command{submit_update(command)?;}
                        runtime.snapshot.send_if_modified(|old|if *old!=snapshot{runtime.configured.store(false,Ordering::Release);*old=snapshot;true}else{false});},
                    wire::Response::Error{message}=>anyhow::bail!("控制器拒绝：{message}"),
                    response@wire::Response::Access{request_id,..}|response@wire::Response::Budget{request_id,..}=>budget::deliver(requests.remove(&request_id),response,&usage_sender),
                }
            }
        }
    }
}
async fn data(runtime: Arc<Runtime>, saved: Arc<NodeIdentity>) -> Result<()> {
    let mut listener = TcpListener::bind(("0.0.0.0", saved.data_port))
        .await
        .context("节点数据端口被占用")?;
    let mut config = identity::node_server_config(&saved.ca, &saved.certificate, &saved.key)?;
    let mut endpoint = quic_endpoint(&config, saved.data_port);
    let permits = Arc::new(tokio::sync::Semaphore::new(64));
    Arc::make_mut(&mut config).alpn_protocols = vec![
        nexo_tunnel::reliable::POOL_ALPN.to_vec(),
        nexo_tunnel::lanes::ALPN.to_vec(),
        nexo_tunnel::compression::ALPN.to_vec(),
    ];
    let acceptor = TlsAcceptor::from(config.clone());
    let mut tasks = JoinSet::new();
    let mut snapshot = runtime.snapshot.subscribe();
    loop {
        tokio::select! {
            change=snapshot.changed()=>{
                change?;let port=snapshot.borrow_and_update().data_port;
                if port!=0 && port!=listener.local_addr()?.port(){
                    listener=TcpListener::bind(("0.0.0.0",port)).await.context("新的节点数据端口被占用")?;
                    if let Some(old)=endpoint.take(){old.close(0u32.into(),b"port changed");}
                    endpoint=quic_endpoint(&config,port);
                }
            },
            Some(incoming)=async {endpoint.as_ref()?.accept().await},if endpoint.is_some()=>{
                let Ok(permit)=permits.clone().try_acquire_owned() else {incoming.refuse();continue;};
                let runtime=runtime.clone();
                tasks.spawn(async move {
                    if let Err(error)=reliable_session(runtime,incoming,permit).await {tracing::debug!("节点 QUIC 会话结束：{error:#}");}
                });
            },
            Some(_)=tasks.join_next(),if !tasks.is_empty()=>{},
            incoming=listener.accept()=>{
                let (socket,_)=incoming?;let acceptor=acceptor.clone();let runtime=runtime.clone();
                tasks.spawn(async move{if let Err(error)=data_session(runtime,acceptor,socket).await{tracing::debug!("节点设备连接结束：{error:#}");}});
            }
        }
    }
}
fn quic_endpoint(config: &rustls::ServerConfig, port: u16) -> Option<quinn::Endpoint> {
    let result = nexo_tunnel::reliable::node_config(config)
        .and_then(|cfg| Ok(quinn::Endpoint::server(cfg, ([0, 0, 0, 0], port).into())?));
    match result {
        Ok(endpoint) => Some(endpoint),
        Err(error) => {
            tracing::warn!("节点 UDP {port} 不可用，继续使用 TCP：{error:#}");
            None
        }
    }
}

async fn reliable_session(
    runtime: Arc<Runtime>,
    incoming: quinn::Incoming,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<()> {
    let c = tokio::time::timeout(Duration::from_secs(10), incoming).await??;
    anyhow::ensure!(nexo_tunnel::reliable::negotiated(&c), "未协商 QUIC 可靠流");
    let certs = c
        .peer_identity()
        .and_then(|v| {
            v.downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
                .ok()
        })
        .context("缺少节点设备证书")?;
    let cert = certs.first().context("设备证书为空")?;
    let hello = nexo_tunnel::reliable::hello(&c).await?;
    drop(permit);
    let mut snapshot = runtime.snapshot.subscribe();
    let device = agent_for(&snapshot.borrow(), cert.as_ref()).context("设备未获节点授权")?;
    let pool = runtime
        .sessions
        .lock()
        .await
        .get(&device)
        .filter(|s| s.pool.matches(Some(hello.group)))
        .context("节点可靠流所属会话已失效")?
        .pool
        .clone();
    let path = pool.reliable.serve(c.clone(), hello, &pool.cancel);
    tokio::pin!(path);
    loop {
        tokio::select! {
            result=&mut path=>return result,
            changed=snapshot.changed()=>{
                if changed.is_err() || agent_for(&snapshot.borrow(),cert.as_ref()).as_ref()!=Some(&device){
                    c.close(0u32.into(),b"revoked");return Ok(());
                }
            }
        }
    }
}
fn agent_for(snapshot: &Snapshot, cert: &[u8]) -> Option<String> {
    snapshot
        .agents
        .iter()
        .find(|agent| {
            agent.certificates.iter().any(|pem| {
                identity::certificates(pem)
                    .is_ok_and(|chain| chain.first().is_some_and(|v| v.as_ref() == cert))
            })
        })
        .map(|v| v.id.clone())
}
async fn data_session(
    runtime: Arc<Runtime>,
    acceptor: TlsAcceptor,
    socket: TcpStream,
) -> Result<()> {
    let public_ipv4 = match socket.peer_addr()?.ip() {
        std::net::IpAddr::V4(ip) => Some(ip),
        std::net::IpAddr::V6(ip) => ip.to_ipv4_mapped(),
    };
    nexo_tunnel::configure_tunnel_tcp_keepalive(&socket)?;
    socket.set_nodelay(true)?;
    let mut stream =
        tokio::time::timeout(Duration::from_secs(10), acceptor.accept(socket)).await??;
    let pooled = nexo_tunnel::reliable::pooled(stream.get_ref().1.alpn_protocol());
    let compression_supported =
        pooled || stream.get_ref().1.alpn_protocol() == Some(nexo_tunnel::compression::ALPN);
    let (group, lane) = nexo_tunnel::lanes::hello(&mut stream, pooled).await?;
    let cert = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|v| v.first())
        .context("缺少设备证书")?
        .as_ref()
        .to_vec();
    let mut snapshot = runtime.snapshot.subscribe();
    let device = agent_for(&snapshot.borrow(), &cert).context("设备未获此节点授权")?;
    let (sender, mut receiver) = mpsc::channel::<Open>(nexo_tunnel::DEFAULT_MAX_STREAMS);
    let (pool, cancel) = {
        let mut sessions = runtime.sessions.lock().await;
        if !sessions.get(&device).is_some_and(|s| s.pool.matches(group)) {
            anyhow::ensure!(lane == 0, "节点额外通道所属会话已失效");
            let pool = Arc::new(nexo_tunnel::lanes::Pool::new(
                group,
                runtime.stop.child_token(),
            ));
            if let Some(old) = sessions.insert(device.clone(), Session { public_ipv4, pool }) {
                old.pool.cancel.cancel();
            }
        }
        let pool = sessions[&device].pool.clone();
        let stop = pool.attach(lane, sender.clone());
        (pool, stop)
    };
    let mut idle = tokio::time::interval(Duration::from_secs(60));
    idle.tick().await;
    let mut connection = nexo_tunnel::yamux_connection(stream, yamux::Mode::Server);
    let mut copies = JoinSet::new();
    let result:Result<()>=async{loop{tokio::select!{
        biased;
        _=cancel.cancelled()=>break,
        _=idle.tick(),if lane!=0=>{if pool.retire_idle(&sender){break;}},
        changed=snapshot.changed()=>{changed?;anyhow::ensure!(agent_for(&snapshot.borrow(),&cert).as_deref()==Some(&device),"设备授权已撤销");},
        inbound=nexo_tunnel::next_inbound(&mut connection)=>match inbound?{None=>break,Some(stream)=>{
            copies.spawn(async move{
                let mut stream=nexo_tunnel::into_tokio_io(stream);
                if let Ok(Ok(header))=tokio::time::timeout(Duration::from_secs(3),nexo_tunnel::read_logical_header(&mut stream)).await{
                    if header.tunnel_id=="node-probe"&&header.revision==1{let _=tokio::io::AsyncWriteExt::write_all(&mut stream,&[1]).await;}
                }
            });
        }},
        Some(_)=copies.join_next(),if !copies.is_empty()=>{},
        request=receiver.recv()=>{
            let Some(mut request)=request else{break;};
            if request.cancel.is_cancelled()||!snapshot.borrow().accepting||!snapshot.borrow().services.contains(&request.service){continue;}
            let (mut stream,owner)=pool.open(&mut connection).await?;
            let count=runtime.connections.clone();
            let metered_runtime=runtime.clone();
            owner.spawn(&mut copies,async move{
                let _permit = request.permit;
                struct Count(Arc<AtomicU64>);impl Drop for Count{fn drop(&mut self){self.0.fetch_sub(1,Ordering::Relaxed);}}
                count.fetch_add(1,Ordering::Relaxed);
                let _count=Count(count);
                let transfer=async{
                    let mut header = LogicalStreamHeader::new(&request.service.id, Uuid::new_v4().to_string(), request.service.revision)?;
                    header.compressed = compression_supported && request.service.compression_enabled;
                    nexo_tunnel::write_logical_header(&mut stream, &header).await?;
                    let mut stream = nexo_tunnel::compression::wrap(stream, header.compressed);
                    budget::copy(&mut request.socket,&mut stream,metered_runtime,&request.service).await?;anyhow::Ok(())
                };
                tokio::select!{_=request.cancel.cancelled()=>{},result=transfer=>if let Err(error)=result{tracing::debug!("节点转发结束：{error:#}");}}
            });
        },
    }}Ok(())}.await;
    cancel.cancel();
    copies.abort_all();
    while copies.join_next().await.is_some() {}
    let mut sessions = runtime.sessions.lock().await;
    if sessions
        .get(&device)
        .is_some_and(|v| Arc::ptr_eq(&v.pool, &pool) && pool.detach(&sender))
    {
        sessions.remove(&device);
    }
    result
}
async fn listeners(runtime: Arc<Runtime>, directory: PathBuf, node_id: String) -> Result<()> {
    let access_listener = TcpListener::bind("127.0.0.1:0").await?;
    let access_address = access_listener.local_addr()?.to_string();
    let app = Router::new()
        .fallback(access_request)
        .layer(axum::extract::DefaultBodyLimit::max(2048))
        .with_state(runtime.clone());
    let mut local_tasks = JoinSet::new();
    local_tasks.spawn(async move { axum::serve(access_listener, app).await });
    let settings = Settings {
        binary: std::env::var("NEXO_CADDY_BINARY")
            .unwrap_or_else(|_| "caddy".into())
            .into(),
        ..Default::default()
    };
    let caddy = Arc::new(CaddySupervisor::new(CaddyRuntimeConfig::new(
        &directory, &settings,
    )));
    let empty = json!({"admin":{"listen":"127.0.0.1:8290"},"apps":{"http":{"servers":{}}}});
    caddy.set_analytics(runtime.analytics.clone());
    caddy.write_startup_config(&empty)?;
    caddy.clone().start().await?;
    *runtime.caddy.lock().await = Some(caddy.clone());
    let mut snapshot = runtime.snapshot.subscribe();
    let mut listeners: HashMap<String, Listener> = HashMap::new();
    let mut applied = Value::Null;
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {_=runtime.stop.cancelled()=>return Ok(()),_=tick.tick()=>{},changed=snapshot.changed()=>{changed?;}}
        let next = snapshot.borrow_and_update().clone();
        let stale = listeners
            .iter()
            .filter(|(_, l)| !next.services.contains(&l.service))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in stale {
            if let Some(listener) = listeners.remove(&id) {
                listener.cancel.cancel();
                listener.task.abort();
            }
        }
        let mut health = Vec::new();
        let mut servers = serde_json::Map::new();
        let mut certificates = Vec::<Value>::new();
        for service in &next.services {
            let mut error = if service.reverse_proxy_target.is_some() && !next.accepting {
                Some("节点正在维护，暂不接受新请求".into())
            } else {
                None
            };
            if service.protocol == "https"
                && (service.certificate.is_none() || service.private_key.is_none())
            {
                error = Some("服务证书尚未就绪".to_owned());
            }
            if service.reverse_proxy_target.is_none()
                && !listeners.contains_key(&service.id)
                && error.is_none()
            {
                let addr = if service.protocol == "tcp" {
                    format!("0.0.0.0:{}", service.port)
                } else {
                    "127.0.0.1:0".into()
                };
                match TcpListener::bind(addr).await {
                    Ok(listener) => {
                        let port = listener.local_addr()?.port();
                        let cancel = CancellationToken::new();
                        let served = service.clone();
                        let rt = runtime.clone();
                        let stop = cancel.clone();
                        let task = tokio::spawn(async move {
                            loop {
                                tokio::select! {
                                    _=stop.cancelled()=>break,
                                    incoming=listener.accept()=>{
                                        let Ok((socket,_))=incoming else{break;};
                                        if !rt.snapshot.borrow().accepting{continue;}
                                        let session = rt.sessions.lock().await.get(&served.device).cloned();
                                        if let Some(session) = session { session.open(&served, socket, &stop).await; }
                                    }
                                }
                            }
                        });
                        listeners.insert(
                            service.id.clone(),
                            Listener {
                                service: service.clone(),
                                cancel,
                                port,
                                task,
                            },
                        );
                    }
                    Err(e) => error = Some(format!("入口监听失败：{e}")),
                }
            }
            // Caddy 仍负责 HTTPS 回源握手和证书校验；计量桥只转发原始 TCP 字节。
            // 仅将 dial 改为回环地址，TLS SNI 和 Host 均继续来自原目标。
            if let Some(target) = service.reverse_proxy_target.as_ref().filter(|_| {
                next.traffic_quota.is_some()
                    && !listeners.contains_key(&service.id)
                    && error.is_none()
            }) {
                match TcpListener::bind("127.0.0.1:0").await {
                    Ok(listener) => {
                        let port = listener.local_addr()?.port();
                        let cancel = CancellationToken::new();
                        let stop = cancel.clone();
                        let rt = runtime.clone();
                        let served = service.clone();
                        let target = reqwest::Url::parse(target)?;
                        let host = target
                            .host_str()
                            .context("回源主机缺失")?
                            .trim_matches(['[', ']'])
                            .to_owned();
                        let target_port = target.port_or_known_default().context("回源端口缺失")?;
                        let task = tokio::spawn(async move {
                            let mut copies = JoinSet::new();
                            loop {
                                tokio::select! {
                                    _=stop.cancelled()=>break,
                                    Some(_)=copies.join_next(),if !copies.is_empty()=>{},
                                    incoming=listener.accept()=>{
                                        let Ok((mut socket,_))=incoming else{break;};
                                        if !rt.snapshot.borrow().accepting {continue;}
                                        let rt=rt.clone();let served=served.clone();let host=host.clone();
                                        copies.spawn(async move {
                                            let count=rt.connections.clone();count.fetch_add(1,Ordering::Relaxed);
                                            struct Count(Arc<AtomicU64>);impl Drop for Count{fn drop(&mut self){self.0.fetch_sub(1,Ordering::Relaxed);}}
                                            let _count=Count(count);
                                            let transfer=async {
                                                let mut origin=tokio::time::timeout(Duration::from_secs(10),TcpStream::connect((host.as_str(),target_port))).await??;
                                                budget::copy(&mut socket,&mut origin,rt,&served).await
                                            };
                                            if let Err(error)=transfer.await {tracing::debug!("节点反向代理计量连接结束：{error:#}");}
                                        });
                                    }
                                }
                            }
                        });
                        listeners.insert(
                            service.id.clone(),
                            Listener {
                                service: service.clone(),
                                cancel,
                                port,
                                task,
                            },
                        );
                    }
                    Err(e) => error = Some(format!("反向代理计量入口监听失败：{e}")),
                }
            }
            let upstream = service.reverse_proxy_target.clone().or_else(|| {
                listeners
                    .get(&service.id)
                    .map(|l| format!("127.0.0.1:{}", l.port))
            });
            if let Some(upstream) = upstream.filter(|_| error.is_none()) {
                if service.protocol != "tcp" {
                    let host = service.hostname.clone().context("网页服务缺少域名")?;
                    {
                        let port = if service.protocol == "https" {
                            service.https_port
                        } else {
                            service.http_port
                        };
                        let server=servers.entry(format!("port_{port}")).or_insert_with(||json!({"listen":[format!(":{port}")],"automatic_https":{"disable":true},"routes":[]}));
                        if service.protocol == "https" {
                            server["tls_connection_policies"] = json!([{}]);
                            let root = directory.join("certificates").join(&service.id);
                            identity::write_private_file(
                                &root.join("chain.pem"),
                                service.certificate.as_ref().unwrap().as_bytes(),
                            )?;
                            identity::write_private_file(
                                &root.join("key.pem"),
                                service.private_key.as_ref().unwrap().as_bytes(),
                            )?;
                            certificates.push(json!({"certificate":root.join("chain.pem"),"key":root.join("key.pem")}));
                        }
                        let (endpoint, check) =
                            routes::access_handlers(&access_address, &service.id);
                        let routes = server["routes"].as_array_mut().unwrap();
                        routes.push(routes::probe_route(
                            &host,
                            &node_id,
                            &service.id,
                            service.revision,
                        ));
                        if let Some(origin) = &service.lan_redirect_url {
                            if let Some(ip) = runtime
                                .sessions
                                .lock()
                                .await
                                .get(&service.device)
                                .and_then(|s| s.public_ipv4)
                            {
                                routes.push(routes::lan_redirect(&service.id, &host, ip, origin));
                            }
                        }
                        routes.push(json!({"match":[{"host":[host],"path":["/.nexo-access/*"]}],"handle":[endpoint],"terminal":true}));
                        let mut handlers = Vec::new();
                        // 直接回源必须逐请求核对内存授权，避免 Caddy 拒绝新配置后旧路由仍可访问。
                        if service.access_mode == "password"
                            || service.reverse_proxy_target.is_some()
                        {
                            handlers.push(check);
                        }
                        let mut proxy = routes::proxy_handler(&upstream)?;
                        if service.reverse_proxy_target.is_some() && next.traffic_quota.is_some() {
                            proxy["upstreams"][0]["dial"] = json!(format!(
                                "127.0.0.1:{}",
                                listeners.get(&service.id).context("计量入口缺失")?.port
                            ));
                        }
                        // 撤权后由 Caddy 立即关闭旧配置中的长连接，沿用节点原有关闭行为。
                        proxy.as_object_mut().unwrap().remove("stream_close_delay");
                        proxy["headers"]["request"]["delete"] =
                            json!(["X-Nexo-Access-*", "X-Nexo-Upstream-Cookie"]);
                        if service.reverse_proxy_target.is_none() {
                            proxy = routes::tunnel_web_handler(proxy);
                        }
                        handlers.push(proxy);
                        routes.push(
                            json!({"match":[{"host":[host]}],"handle":handlers,"terminal":true}),
                        );
                    }
                    if service.protocol == "https" && service.http_redirect {
                        let http=servers.entry(format!("port_{}", service.http_port)).or_insert_with(||json!({"listen":[format!(":{}", service.http_port)],"automatic_https":{"disable":true},"routes":[]}));
                        http["routes"]
                            .as_array_mut()
                            .unwrap()
                            .push(routes::https_redirect(&host, service.https_port));
                    }
                }
            }
            if service.reverse_proxy_target.is_none()
                && !runtime.sessions.lock().await.contains_key(&service.device)
            {
                error = Some("等待设备数据连接".into());
            }
            health.push(wire::ServiceHealth {
                public_probe_supported: matches!(service.protocol.as_str(), "http" | "https"),
                id: service.id.clone(),
                revision: service.revision,
                ready: error.is_none(),
                error,
            });
        }
        let mut config = json!({"admin":{"listen":"127.0.0.1:8290"},"apps":{"http":{"servers":servers},"tls":{"certificates":{"load_files":certificates}}}});
        let hosts = next
            .services
            .iter()
            .filter_map(|s| s.hostname.as_ref().map(|h| (h.clone(), s.id.clone())))
            .collect::<Vec<_>>();
        nexo_core::telemetry::configure(&mut config, &hosts);
        if applied != config {
            match caddy.apply_json(&config).await {
                Ok(()) => applied = config,
                Err(error) => {
                    for item in &mut health {
                        item.ready = false;
                        item.error = Some(format!("Caddy 配置失败：{error}"));
                    }
                }
            }
        }
        *runtime.health.lock().await = health;
        if *runtime.snapshot.borrow() == next {
            runtime.configured.store(true, Ordering::Release);
        }
    }
}
async fn access_request(
    State(runtime): State<Arc<Runtime>>,
    request: axum::extract::Request,
) -> axum::response::Response {
    let result: Result<axum::response::Response> = async {
        let (parts, body) = request.into_parts();
        let service_id = parts
            .headers
            .get("x-nexo-access-service")
            .and_then(|v| v.to_str().ok())
            .context("缺少服务标识")?
            .to_owned();
        let service = {
            let snapshot = runtime.snapshot.borrow();
            let service = snapshot
                .services
                .iter()
                .find(|s| s.id == service_id)
                .context("服务授权已撤销")?
                .clone();
            anyhow::ensure!(
                service.reverse_proxy_target.is_none() || snapshot.accepting,
                "节点正在维护"
            );
            service
        };
        if service.reverse_proxy_target.is_some()
            && service.access_mode == "public"
            && parts.uri.path() == "/check"
        {
            // 公开服务只在本机检查快照，不增加控制器往返；保留业务 Cookie。
            let cookie = parts
                .headers
                .get("cookie")
                .cloned()
                .unwrap_or_else(|| axum::http::HeaderValue::from_static(""));
            return Ok(
                (StatusCode::NO_CONTENT, [("x-nexo-upstream-cookie", cookie)]).into_response(),
            );
        }
        let headers = parts
            .headers
            .iter()
            .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.to_string(), v.to_owned())))
            .collect();
        let body = String::from_utf8(axum::body::to_bytes(body, 2048).await?.to_vec())?;
        let (reply, receive) = tokio::sync::oneshot::channel();
        runtime
            .access
            .lock()
            .await
            .as_ref()
            .context("管理认证连接不可用")?
            .try_send(Access {
                request: wire::Request::Access {
                    request_id: 0,
                    service_id,
                    method: parts.method.to_string(),
                    path: parts.uri.to_string(),
                    headers,
                    body,
                },
                reply: budget::Reply::Access(reply),
            })
            .map_err(|_| anyhow::anyhow!("认证请求繁忙"))?;
        let wire::Response::Access {
            status,
            headers,
            body,
            ..
        } = tokio::time::timeout(Duration::from_secs(10), receive).await??
        else {
            anyhow::bail!("认证响应无效");
        };
        let mut response = axum::response::Response::builder().status(status);
        for (key, value) in headers {
            response = response.header(key, value);
        }
        Ok(response.body(axum::body::Body::from(body))?)
    }
    .await;
    result.unwrap_or_else(|_| (StatusCode::SERVICE_UNAVAILABLE, "访问认证暂不可用").into_response())
}

/// 更新助手由 systemd 独立运行；节点只能投递固定动作，不能控制可执行路径或下载地址。
fn submit_update(command: wire::UpdateCommand) -> Result<()> {
    anyhow::ensure!(
        matches!(command.action.as_str(), "prepare" | "install" | "restart")
            && crate::parse_version(&command.version).is_some()
            && command.task_id.len() <= 100
            && command
                .task_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "节点更新指令无效"
    );
    let inbox = PathBuf::from("/var/lib/nexo-node-update/inbox");
    let path = inbox.join("request.json");
    let data = serde_json::to_vec(&command)?;
    if fs::read(&path).ok().as_deref() == Some(data.as_slice()) {
        return Ok(());
    }
    identity::write_private_file(&inbox.join("request.tmp"), &data)?;
    fs::rename(inbox.join("request.tmp"), path)?;
    Ok(())
}
fn update_report() -> wire::UpdateReport {
    fs::read("/var/lib/nexo-node-update/status.json")
        .ok()
        .filter(|v| v.len() <= 16384)
        .and_then(|v| serde_json::from_slice(&v).ok())
        .unwrap_or_default()
}
pub fn operating_system() -> String {
    fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                line.strip_prefix("PRETTY_NAME=")
                    .map(|value| value.trim_matches('"').chars().take(120).collect())
            })
        })
        .unwrap_or_else(|| std::env::consts::OS.into())
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
