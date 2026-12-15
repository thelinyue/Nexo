//! 节点数据在 Agent 端扣减中央预留预算，不信任 VPS 自报流量。预算不能跨逻辑流重用。
use super::*;
use tokio::sync::{mpsc, oneshot};
pub type Reply = oneshot::Sender<Option<Grant>>;
pub struct Request {
    pub node: String,
    pub service: String,
    pub revision: i64,
    pub bytes: u32,
    pub reply: Reply,
}
#[derive(Clone)]
pub struct Client {
    pub requests: mpsc::Sender<Request>,
    pub reports: mpsc::UnboundedSender<AgentControlMessage>,
}
impl Client {
    /// 从收到有效额度起即由 Grant 持有。等待方已清理、发送失败、入队后取消都走同一结算路径。
    pub fn deliver(&self, reply: Option<Reply>, id: String, bytes: u64) {
        let grant = (bytes > 0 && !id.is_empty()).then(|| Grant {
            id,
            remaining: bytes,
            origin: 0,
            public: 0,
            client: self.clone(),
        });
        if let Some(reply) = reply {
            let _ = reply.send(grant);
        }
    }
}
pub struct Grant {
    id: String,
    remaining: u64,
    origin: u64,
    public: u64,
    client: Client,
}
impl Drop for Grant {
    fn drop(&mut self) {
        let _ = self.client.reports.send(AgentControlMessage::NodeUsage {
            grant_id: self.id.clone(),
            to_origin: self.origin,
            to_public: self.public,
            finished: true,
        });
    }
}
impl Grant {
    async fn acquire(
        client: &Client,
        node: &str,
        service: String,
        revision: i64,
        bytes: u32,
    ) -> Result<Self> {
        let (reply, receive) = oneshot::channel();
        client
            .requests
            .send(Request {
                node: node.into(),
                service,
                revision,
                bytes,
                reply,
            })
            .await?;
        tokio::time::timeout(Duration::from_secs(15), receive)
            .await??
            .context("工作空间转发额度已用尽或节点授权已撤销")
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
pub async fn copy<A, B>(
    local: &mut A,
    stream: &mut B,
    client: Client,
    node: &str,
    tunnel: &TunnelDesiredState,
    compressed: bool,
) -> Result<()>
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + ?Sized,
    B: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (local_read, local_write) = tokio::io::split(local);
    let (remote_read, remote_write) = tokio::io::split(stream);
    let acquire = |bytes| {
        let client = client.clone();
        let node = node.to_owned();
        let service = tunnel.tunnel_id.clone();
        let revision = tunnel.revision;
        async move { Grant::acquire(&client, &node, service, revision, bytes).await }
    };
    nexo_tunnel::transfer::duplex(
        matches!(tunnel.protocol.as_str(), "http" | "https"),
        nexo_tunnel::transfer::metered(remote_read, local_write, true, false, acquire),
        nexo_tunnel::transfer::metered(local_read, remote_write, false, compressed, acquire),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_budget_returns_credit_once_even_after_delivery() {
        let (reports, mut usage) = mpsc::unbounded_channel();
        let client = Client {
            requests: mpsc::channel(1).0,
            reports,
        };
        client.deliver(None, "late".into(), 128);
        let (tx, rx) = oneshot::channel();
        drop(rx);
        client.deliver(Some(tx), "closed".into(), 128);
        let (tx, rx) = oneshot::channel();
        client.deliver(Some(tx), "queued".into(), 128);
        drop(rx);
        client.deliver(None, String::new(), 0);
        for id in ["late", "closed", "queued"] {
            assert!(
                matches!(usage.try_recv(), Ok(AgentControlMessage::NodeUsage{grant_id,to_origin:0,to_public:0,finished:true}) if grant_id==id)
            );
        }
        assert!(usage.try_recv().is_err());
    }
}
