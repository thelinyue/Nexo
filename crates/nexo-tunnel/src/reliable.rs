//! QUIC 可靠流和 UDP 数据报使用不同的 ALPN。QUIC 只作为已认证 TCP 连接组的附加路径；
//! 开流前即可回退，发出首部后不重放，避免重复发送 POST 或非幂等 TCP 数据。
use crate::lanes::Group;
use anyhow::{Context, Result};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

pub const ALPN: &[u8] = b"nexo-reliable/1";
pub const POOL_ALPN: &[u8] = b"nexo-stream-pool-quic-v1";
pub fn pooled(protocol: Option<&[u8]>) -> bool {
    protocol == Some(POOL_ALPN) || protocol == Some(crate::lanes::ALPN)
}

pub trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}
pub type Stream = Box<dyn Io>;

fn limits() -> Arc<quinn::TransportConfig> {
    let mut config = quinn::TransportConfig::default();
    config
        .max_concurrent_bidi_streams((crate::DEFAULT_MAX_STREAMS as u32).into())
        .max_concurrent_uni_streams(0u32.into())
        .stream_receive_window((4u32 * 1024 * 1024).into())
        .receive_window((crate::DEFAULT_MAX_CONNECTION_WINDOW as u32).into())
        .send_window(crate::DEFAULT_MAX_CONNECTION_WINDOW as u64)
        .max_idle_timeout(Some(Duration::from_secs(12).try_into().unwrap()));
    Arc::new(config)
}

pub fn client_config(tls: &rustls::ClientConfig) -> Result<quinn::ClientConfig> {
    let mut tls = tls.clone();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.enable_early_data = false;
    let mut cfg = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls)?,
    ));
    cfg.transport_config(limits());
    Ok(cfg)
}

pub fn node_config(tls: &rustls::ServerConfig) -> Result<quinn::ServerConfig> {
    let mut tls = tls.clone();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.max_early_data_size = 0;
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(tls)?,
    ));
    cfg.transport_config(limits());
    Ok(cfg)
}

pub fn negotiated(c: &quinn::Connection) -> bool {
    c.handshake_data()
        .and_then(|v| v.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
        .is_some_and(|v| v.protocol.as_deref() == Some(ALPN))
}

/// 首个 Agent 发起的流只承载组标识和探活，不接收来自 Agent 的目标地址。
pub struct Hello {
    pub group: Group,
    prefer: bool,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}
pub async fn hello(c: &quinn::Connection) -> Result<Hello> {
    timeout(Duration::from_secs(4), async {
        let (send, mut recv) = c.accept_bi().await?;
        let mut bytes = [0; 17];
        recv.read_exact(&mut bytes).await?;
        anyhow::ensure!(bytes[16] <= 1, "未知 QUIC 传输模式");
        Ok(Hello {
            group: bytes[..16].try_into().unwrap(),
            prefer: bytes[16] == 1,
            send,
            recv,
        })
    })
    .await
    .context("QUIC 数据通道登记超时")?
}

/// 路径绑定设备和 TCP 会话代次。探活超时后撤销路径，TCP 池仍服务新请求。
struct Active {
    connection: quinn::Connection,
    prefer: bool,
    used: bool,
    last_ack: tokio::time::Instant,
    tasks: tokio::sync::mpsc::Sender<Job>,
}
type Job = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// 开流的 TCP 通道只负责调度。QUIC 转发任务由 QUIC 会话持有，避免无关的 TCP 断线中止下载。
pub struct Owner(Option<tokio::sync::mpsc::Sender<Job>>);
impl Owner {
    pub(crate) fn tcp() -> Self {
        Self(None)
    }
    pub fn spawn(
        self,
        lane: &mut tokio::task::JoinSet<()>,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        if let Some(queue) = self.0 {
            // 入口已持有整个连接组的名额，队列同样大。会话刚好被撤销时丢弃任务，不重放。
            let _ = queue.try_send(Box::pin(task));
        } else {
            lane.spawn(task);
        }
    }
}
#[derive(Default)]
pub struct Path(Mutex<Option<Active>>);
impl Path {
    pub async fn serve(
        &self,
        c: quinn::Connection,
        mut hello: Hello,
        stop: &CancellationToken,
    ) -> Result<()> {
        let mut registered = false;
        let (tasks, mut queued) = tokio::sync::mpsc::channel::<Job>(crate::FORWARDING_SLOTS);
        let mut copies = tokio::task::JoinSet::new();
        let run = async {
            loop {
                timeout(Duration::from_secs(6), async {
                    hello.send.write_all(&[1]).await?;
                    let mut ack = [0];
                    hello.recv.read_exact(&mut ack).await?;
                    anyhow::ensure!(ack == [1], "QUIC 路径探测响应无效");
                    anyhow::Ok(())
                })
                .await
                .context("QUIC 路径失去响应")??;
                if !registered {
                    if let Some(old) = self.0.lock().unwrap().replace(Active {
                        connection: c.clone(),
                        prefer: hello.prefer,
                        used: false,
                        last_ack: tokio::time::Instant::now(),
                        tasks: tasks.clone(),
                    }) {
                        old.connection.close(0u32.into(), b"replaced");
                    }
                    registered = true;
                    tracing::info!("QUIC 可靠流已就绪");
                } else if let Some(active) = self
                    .0
                    .lock()
                    .unwrap()
                    .as_mut()
                    .filter(|a| a.connection.stable_id() == c.stable_id())
                {
                    active.last_ack = tokio::time::Instant::now();
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        };
        tokio::pin!(run);
        let result = loop {
            tokio::select! {
                biased;
                _=stop.cancelled()=>break Ok(()),
                _=c.closed()=>break Ok(()),
                _=c.accept_bi()=>break Err(anyhow::anyhow!("设备不能主动打开业务流")),
                result=&mut run=>break result,
                Some(_)=copies.join_next(),if !copies.is_empty()=>{},
                Some(job)=queued.recv()=>{copies.spawn(job);},
            }
        };
        let mut path = self.0.lock().unwrap();
        if path
            .as_ref()
            .is_some_and(|p| p.connection.stable_id() == c.stable_id())
        {
            path.take();
        }
        c.close(0u32.into(), b"path closed");
        result
    }

    /// 超过一个探活周期加宽限时间就停止开新流，存量流仍有恢复时间。
    /// 长 RTT 下保留多条 TCP 拥塞窗口，第四条及后续并发流再使用 QUIC。
    pub fn open(&self, streams: usize) -> Option<(Stream, Owner)> {
        use futures_util::FutureExt;
        let mut path = self.0.lock().unwrap();
        let active = path.as_mut()?;
        let c = &active.connection;
        if active.last_ack.elapsed() > Duration::from_secs(4)
            || c.close_reason().is_some()
            || (!active.prefer && (streams < 4 || c.rtt() < Duration::from_millis(25)))
        {
            return None;
        }
        let (send, recv) = c.open_bi().now_or_never()?.ok()?;
        if !active.used {
            tracing::info!("首条业务流使用 QUIC");
            active.used = true;
        }
        Some((
            Box::new(tokio::io::join(recv, send)),
            Owner(Some(active.tasks.clone())),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn authenticated_stream_survives_lane_exit_but_not_pool_revocation() {
        timeout(Duration::from_secs(5), async {
            let authority = identity::Authority::generate()?;
            let key = rcgen::KeyPair::generate()?;
            let csr = rcgen::CertificateParams::new(vec!["agent.nexo".into()])?
                .serialize_request(&key)?
                .pem()?;
            let cert = authority.issue_device(&csr, "agent")?;
            let tls = identity::client_config(&authority.ca_pem, &cert, &key.serialize_pem())?;
            let server = quinn::Endpoint::server(
                crate::udp::server_config(authority.server_config()?.as_ref())?,
                "127.0.0.1:0".parse()?,
            )?;
            let mut client = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
            client.set_default_client_config(client_config(&tls)?);
            let (agent, server_side) = tokio::join!(
                client.connect(server.local_addr()?, identity::SERVER_NAME)?,
                async { server.accept().await.unwrap().await }
            );
            let (agent, c) = (agent?, server_side?);
            assert!(negotiated(&c) && c.peer_identity().is_some());
            let (mut send, mut recv) = agent.open_bi().await?;
            send.write_all(&[1; 17]).await?;
            let hello = hello(&c).await?;
            assert_eq!(hello.group, [1; 16]);
            let path = Arc::new(Path::default());
            let stop = CancellationToken::new();
            let task = tokio::spawn({
                let path = path.clone();
                let stop = stop.clone();
                async move { path.serve(c, hello, &stop).await }
            });
            let mut ping = [0];
            recv.read_exact(&mut ping).await?;
            assert!(path.open(1).is_none());
            send.write_all(&ping).await?;
            let (mut stream, owner) = loop {
                if let Some(pair) = path.open(1) {
                    break pair;
                }
                tokio::task::yield_now().await;
            };
            let (alive, closed) = tokio::sync::oneshot::channel::<()>();
            let mut lane = tokio::task::JoinSet::new();
            owner.spawn(&mut lane, async move {
                stream.write_all(b"ok").await.unwrap();
                let _alive = alive;
                std::future::pending::<()>().await;
            });
            drop(lane);
            let (_tx, mut rx) = agent.accept_bi().await?;
            let mut data = [0; 2];
            rx.read_exact(&mut data).await?;
            assert_eq!(&data, b"ok");
            stop.cancel();
            task.await??;
            assert!(closed.await.is_err());
            assert!(path.open(1).is_none());
            anyhow::Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    }
}
