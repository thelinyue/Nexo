//! 可靠 QUIC 只在主连接确认支持后尝试。通道可独立退避，绝不替换 UDP 数据报会话。
use super::*;
use nexo_protocol::transport::{Mode, QuicState};
use nexo_tunnel::{lanes::Group, reliable::client_config};

type Budget = Option<(node_budget::Client, String)>;

fn target(snapshot: &Desired, remote: bool, mode: Mode) -> Option<TunnelDataEndpoint> {
    if !snapshot.tunnels.iter().any(|t| {
        t.enabled
            && (matches!(t.protocol.as_str(), "http" | "https" | "tcp")
                || (mode == Mode::Quic && t.protocol == "tcp_udp"))
    }) {
        return None;
    }
    if remote {
        Some(snapshot.endpoint.clone())
    } else {
        snapshot.udp_endpoint.clone()
    }
}

pub async fn run(
    connectors: watch::Receiver<TlsConnector>,
    mut desired: watch::Receiver<Desired>,
    budget: Budget,
    group: Group,
    path: Arc<network::Path>,
    mut ready: watch::Receiver<bool>,
    count: Arc<std::sync::atomic::AtomicUsize>,
) {
    let mut delay = 2;
    let mut modes = path.mode.clone();
    loop {
        let mode = *modes.borrow_and_update();
        let target = target(&desired.borrow_and_update(), budget.is_some(), mode);
        let enabled = *ready.borrow_and_update();
        if let Some(target) = target.filter(|_| enabled && mode != Mode::Tcp) {
            let connector = connectors.borrow().clone();
            let start = tokio::time::Instant::now();
            path.quic(QuicState::Connecting, None);
            // 模式改变只重建可靠 QUIC，保留 Yamux、UDP 数据报和控制会话。
            let result = tokio::select! {
                change=modes.changed()=>{if change.is_err(){return;}delay=2;continue;},
                result=session(
                &connector,
                &target,
                desired.clone(),
                budget.clone(),
                group,
                path.clone(),
                &count,
            )=>result};
            if let Err(error) = result {
                tracing::debug!("QUIC 可靠流不可用，继续使用 TCP：{error:#}");
            } else {
                delay = 2;
                continue;
            }
            path.quic(QuicState::Unavailable, None);
            if start.elapsed() > Duration::from_secs(30) {
                delay = 2;
            }
            tokio::select! {_=tokio::time::sleep(Duration::from_secs(delay))=>{},change=modes.changed()=>{if change.is_err(){return;}delay=2;continue;}}
            delay = (delay * 2).min(60);
        } else {
            path.quic(
                if mode == Mode::Tcp {
                    QuicState::Disabled
                } else if !enabled {
                    QuicState::Unsupported
                } else {
                    QuicState::Idle
                },
                None,
            );
            tokio::select! {
                change=modes.changed()=>if change.is_err(){return;},
                change=ready.changed()=>if change.is_err(){return;},
                change=desired.changed()=>if change.is_err(){return;},
            }
        }
    }
}

async fn session(
    connector: &TlsConnector,
    endpoint: &TunnelDataEndpoint,
    mut desired: watch::Receiver<Desired>,
    budget: Budget,
    group: Group,
    path: Arc<network::Path>,
    count: &Arc<std::sync::atomic::AtomicUsize>,
) -> Result<()> {
    let mode = *path.mode.borrow();
    let address = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host(&endpoint.address),
    )
    .await??
    .next()
    .context("QUIC 入口地址为空")?;
    let mut socket = quinn::Endpoint::client(
        if address.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        }
        .parse()?,
    )?;
    socket.set_default_client_config(client_config(connector.config())?);
    let c = tokio::time::timeout(
        Duration::from_secs(5),
        socket.connect(address, &endpoint.server_name)?,
    )
    .await??;
    let (mut send, mut recv) = c.open_bi().await?;
    let mut hello = [0; 17];
    hello[..16].copy_from_slice(&group);
    hello[16] = u8::from(mode == Mode::Quic);
    send.write_all(&hello).await?;
    let mut tasks = JoinSet::new();
    let mut registered = false;
    let mut ping = [0];
    loop {
        tokio::select! {
            change=desired.changed()=>{
                if change.is_err() || target(&desired.borrow(),budget.is_some(),mode).as_ref()!=Some(endpoint){
                    c.close(0u32.into(),b"endpoint changed");return Ok(());
                }
            },
            n=recv.read(&mut ping)=>{
                anyhow::ensure!(n?==Some(1)&&ping==[1],"QUIC 探测通道已关闭");
                send.write_all(&ping).await?;
                path.quic(QuicState::Ready,Some(c.rtt()));
                if !registered {tracing::info!("QUIC 可靠流已连接");registered=true;}
            },
            Some(_)=tasks.join_next(),if !tasks.is_empty()=>{},
            incoming=c.accept_bi(),if registered && tasks.len()<nexo_tunnel::FORWARDING_SLOTS=>{
                let (send,recv)=incoming?;
                let snapshot=desired.clone();let budget=budget.clone();
                count.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
                let guard=ActiveStream(count.clone());
                let path=path.clone();
                tasks.spawn(async move {
                    let _guard=guard;
                    if let Err(error)=forward_with_budget(tokio::io::join(recv,send),snapshot,budget,true,path,true).await {
                        tracing::debug!("QUIC 业务流结束：{error:#}");
                    }
                });
            }
        }
    }
}
