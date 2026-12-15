//! 节点本机两条业务路径共用预算泵；每次成功写入才消耗，取消时 Drop 提交最终累计量。
//! 预算只保存在当前连接内，不写回本机磁盘；控制器已持久化的未结算占用不会因重启消失。
use super::*;
use tokio::io::{AsyncRead, AsyncWrite};

pub(super) struct Grant {
    id: String,
    remaining: u64,
    origin: u64,
    public: u64,
    reports: mpsc::UnboundedSender<wire::Request>,
}
impl Drop for Grant {
    fn drop(&mut self) {
        let _ = self.reports.send(wire::Request::Usage {
            grant_id: self.id.clone(),
            to_origin: self.origin,
            to_public: self.public,
            finished: true,
        });
    }
}

impl nexo_tunnel::transfer::Credit for Grant {
    fn remaining(&self) -> u64 {
        self.remaining
    }
    fn charge(&mut self, bytes: u64, to_origin: bool) {
        self.remaining -= bytes;
        if to_origin {
            self.origin += bytes;
        } else {
            self.public += bytes;
        }
    }
}

/// 在控制通道收到响应时就持有预算，防止预取被取消、响应迟到或入队后无人接收时泄漏。
pub(super) enum Reply {
    Access(tokio::sync::oneshot::Sender<wire::Response>),
    Budget(tokio::sync::oneshot::Sender<Option<Grant>>),
}
impl Reply {
    pub(super) fn closed(&self) -> bool {
        match self {
            Self::Access(tx) => tx.is_closed(),
            Self::Budget(tx) => tx.is_closed(),
        }
    }
}
pub(super) fn deliver(
    reply: Option<Reply>,
    response: wire::Response,
    reports: &mpsc::UnboundedSender<wire::Request>,
) {
    match response {
        wire::Response::Budget {
            grant_id, bytes, ..
        } => {
            let grant = (bytes > 0 && !grant_id.is_empty()).then(|| Grant {
                id: grant_id,
                remaining: bytes,
                origin: 0,
                public: 0,
                reports: reports.clone(),
            });
            if let Some(Reply::Budget(tx)) = reply {
                let _ = tx.send(grant);
            }
        }
        other => {
            if let Some(Reply::Access(tx)) = reply {
                let _ = tx.send(other);
            }
        }
    }
}
async fn acquire(
    sender: mpsc::Sender<Access>,
    service_id: String,
    service_revision: i64,
    quota_revision: i64,
    month: i64,
    bytes: u32,
) -> Result<Grant> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let (reply, receive) = tokio::sync::oneshot::channel();
            sender
                .send(Access {
                    request: wire::Request::Budget {
                        request_id: 0,
                        service_id: service_id.clone(),
                        service_revision,
                        quota_revision,
                        month,
                        bytes,
                    },
                    reply: Reply::Budget(reply),
                })
                .await?;
            if let Some(grant) = receive.await? {
                return Ok(grant);
            }
            // 另一个方向或连接可能正在归还预算。零可用不等于实际耗尽，不能提前断流。
            // 真正耗尽、策略变更和撤权由 copy 的快照监听取消；失联占用则限时失败。
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("节点流量预算暂不可用，转发已停止")?
}

async fn pump<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    read: R,
    write: W,
    runtime: &Runtime,
    service: &wire::Service,
    q: &wire::NodeQuota,
    to_origin: bool,
) -> Result<()> {
    let sender = runtime
        .access
        .lock()
        .await
        .clone()
        .context("节点额度控制通道不可用")?;
    nexo_tunnel::transfer::metered(
        read,
        write,
        to_origin,
        to_origin && service.compression_enabled,
        |bytes| {
            acquire(
                sender.clone(),
                service.id.clone(),
                service.revision,
                q.revision,
                q.period_start,
                bytes,
            )
        },
    )
    .await
}

/// 服务、额度修订或月份变化立即取消旧流；预留占满只拒绝新的预算，不取消有效预算。
pub(super) async fn copy<B: AsyncRead + AsyncWrite + Unpin>(
    public: &mut TcpStream,
    origin: &mut B,
    runtime: Arc<Runtime>,
    service: &wire::Service,
) -> Result<()> {
    let mut snapshot = runtime.snapshot.subscribe();
    let initial = snapshot.borrow().clone();
    anyhow::ensure!(initial.services.contains(service), "节点服务授权已撤销");
    let quota = initial.traffic_quota.clone();
    let invalidated = async {
        loop {
            if let Some(q) = &quota {
                let wait = (q.period_end - unix_now()).max(0) as u64;
                tokio::select! {result=snapshot.changed()=>result?,_=tokio::time::sleep(Duration::from_secs(wait))=>return anyhow::Ok(())}
            } else {
                snapshot.changed().await?;
            }
            let next = snapshot.borrow_and_update();
            if !next.services.contains(service) || next.traffic_quota != quota {
                return Ok(());
            }
        }
    };
    let observation = (service.protocol == "tcp").then(|| {
        Arc::new(std::sync::Mutex::new(runtime.analytics.session(
            &service.id,
            "tcp",
            public.peer_addr().ok().map(|peer| peer.ip()),
        )))
    });
    let transfer = async {
        let mut public =
            nexo_tunnel::observation::Observed::new(public, observation.clone(), false);
        let mut origin = nexo_tunnel::observation::Observed::new(origin, observation.clone(), true);
        let web = matches!(service.protocol.as_str(), "http" | "https");
        if let Some(q) = &quota {
            anyhow::ensure!(!q.exhausted, "节点本月流量额度已用尽");
            let (public_read, public_write) = tokio::io::split(&mut public);
            let (origin_read, origin_write) = tokio::io::split(&mut origin);
            nexo_tunnel::transfer::duplex(
                web,
                pump(public_read, origin_write, &runtime, service, q, true),
                pump(origin_read, public_write, &runtime, service, q, false),
            )
            .await?;
        } else {
            nexo_tunnel::transfer::copy(&mut public, &mut origin, web).await?;
        }
        anyhow::Ok(())
    };
    tokio::select! {result=transfer=>{nexo_tunnel::observation::finish(&observation,if result.is_ok(){"closed"}else{"network_error"});result},result=invalidated=>{nexo_tunnel::observation::finish(&observation,"authorization_revoked");result?;anyhow::bail!("节点流量策略或服务授权已更新，关闭旧连接")}}
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancelled_and_queued_node_budget_replies_release_once() {
        let (reports, mut usage) = mpsc::unbounded_channel();
        let issue = |id: &str, reply| {
            deliver(
                reply,
                wire::Response::Budget {
                    request_id: 1,
                    grant_id: id.into(),
                    bytes: 1024,
                },
                &reports,
            )
        };
        issue("missing", None);
        let (tx, rx) = tokio::sync::oneshot::channel();
        drop(rx);
        issue("cancelled", Some(Reply::Budget(tx)));
        let (tx, rx) = tokio::sync::oneshot::channel();
        issue("queued", Some(Reply::Budget(tx)));
        drop(rx);
        for id in ["missing", "cancelled", "queued"] {
            assert!(
                matches!(usage.try_recv(),Ok(wire::Request::Usage{grant_id,to_origin:0,to_public:0,finished:true}) if grant_id==id)
            );
        }
        assert!(usage.try_recv().is_err());
    }
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };

    /// 首次 Pending 不消耗预算，之后只成功写入两个字节，再模拟网络失败。
    struct PartialWriter(usize);
    impl AsyncWrite for PartialWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.0 += 1;
            match self.0 {
                1 => {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
                2 => Poll::Ready(Ok(buf.len().min(2))),
                _ => Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "测试连接失败",
                ))),
            }
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn pending_partial_and_failed_writes_only_charge_successful_bytes_in_both_directions() {
        let service:wire::Service=serde_json::from_value(json!({"id":"s","tenant":"default","device":"agent","revision":1,"protocol":"http","port":0,"https_port":443,"access_mode":"public","http_redirect":false})).unwrap();
        let (snapshot, _) = watch::channel(Snapshot {
            services: vec![service.clone()],
            accepting: true,
            ..Default::default()
        });
        let runtime = Arc::new(Runtime {
            snapshot,
            analytics: Default::default(),
            sessions: Default::default(),
            connections: Default::default(),
            health: Default::default(),
            access: Default::default(),
            configured: AtomicBool::new(false),
            stop: CancellationToken::new(),
            caddy: Default::default(),
        });
        let (meter, controller) = super::super::tests::attach_meter(&runtime, &service).await;
        let q = runtime.snapshot.borrow().traffic_quota.clone().unwrap();
        let (a, b) = tokio::join!(
            pump(
                std::io::Cursor::new(b"hello"),
                PartialWriter(0),
                &runtime,
                &service,
                &q,
                true
            ),
            pump(
                std::io::Cursor::new(b"world"),
                PartialWriter(0),
                &runtime,
                &service,
                &q,
                false
            )
        );
        assert!(a.is_err() && b.is_err());
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let settled = {
                    let meter = meter.lock().unwrap();
                    meter.reserved_bytes() == 0 && meter.used_bytes == 4
                };
                if settled {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        controller.abort();
    }
}
