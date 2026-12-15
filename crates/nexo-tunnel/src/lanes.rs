//! 设备到同一入口的多条独立 Yamux 连接。只有双方协商成功才发送组标识，
//! 老版本仍从第一个字节开始读 Yamux。组标识只区分连接代次，不代替 mTLS 身份。
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{mpsc, OwnedSemaphorePermit, Semaphore},
};
use tokio_util::sync::CancellationToken;

pub const ALPN: &[u8] = b"nexo-stream-pool-deflate-v1";
pub const MAX: usize = 4;
pub type Group = [u8; 16];

/// 入口只在认证完成后读取固定长度的前缀，0 表示主连接。
pub async fn hello(
    io: &mut (impl AsyncRead + Unpin),
    pooled: bool,
) -> anyhow::Result<(Option<Group>, u8)> {
    if !pooled {
        return Ok((None, 0));
    }
    let mut bytes = [0u8; 17];
    tokio::time::timeout(Duration::from_secs(5), io.read_exact(&mut bytes)).await??;
    let lane = bytes[16];
    anyhow::ensure!(usize::from(lane) < MAX, "数据通道编号无效");
    Ok((Some(bytes[..16].try_into().unwrap()), lane))
}

struct Lane<T> {
    id: u8,
    tx: mpsc::Sender<T>,
    stop: CancellationToken,
    slots: Arc<Semaphore>,
}

/// 总并发仍限制为 64。每个新流只调度一次，持有通道名额直到转发任务结束，
/// 短请求优先落到空闲连接；大流的后续字节始终顺序通过原连接。
pub struct Pool<T> {
    group: Option<Group>,
    pub cancel: CancellationToken,
    pub permits: Arc<Semaphore>,
    lanes: Mutex<Vec<Lane<T>>>,
    pub reliable: crate::reliable::Path,
}

impl<T> Pool<T> {
    pub fn new(group: Option<Group>, cancel: CancellationToken) -> Self {
        Self {
            group,
            cancel,
            permits: Arc::new(Semaphore::new(crate::FORWARDING_SLOTS)),
            lanes: Mutex::new(Vec::new()),
            reliable: Default::default(),
        }
    }
    pub fn matches(&self, group: Option<Group>) -> bool {
        group.is_some() && group == self.group && !self.cancel.is_cancelled()
    }
    /// 可靠流使用同一设备的总名额；QUIC 不可用时在已选 TCP 通道开流。
    pub async fn open<S>(
        &self,
        mux: &mut yamux::Connection<S>,
    ) -> anyhow::Result<(crate::reliable::Stream, crate::reliable::Owner)>
    where
        S: futures_io::AsyncRead + futures_io::AsyncWrite + Unpin,
    {
        if let Some(stream) = self
            .reliable
            .open(crate::FORWARDING_SLOTS - self.permits.available_permits())
        {
            return Ok(stream);
        }
        let stream =
            tokio::time::timeout(Duration::from_secs(10), crate::new_outbound(mux)).await??;
        Ok((
            Box::new(crate::into_tokio_io(stream)),
            crate::reliable::Owner::tcp(),
        ))
    }
    pub fn attach(&self, id: u8, tx: mpsc::Sender<T>) -> CancellationToken {
        let mut lanes = self.lanes.lock().unwrap();
        if let Some(pos) = lanes.iter().position(|l| l.id == id) {
            lanes.remove(pos).stop.cancel();
        }
        let stop = self.cancel.child_token();
        lanes.push(Lane {
            id,
            tx,
            stop: stop.clone(),
            slots: Arc::new(Semaphore::new(crate::FORWARDING_SLOTS)),
        });
        stop
    }
    /// 旧连接的清理不可删除替代它的新连接。
    pub fn detach(&self, tx: &mpsc::Sender<T>) -> bool {
        let mut lanes = self.lanes.lock().unwrap();
        lanes.retain(|l| !l.tx.same_channel(tx));
        if lanes.is_empty() {
            self.cancel.cancel();
            true
        } else {
            false
        }
    }
    /// 空闲回收与选路互斥，确保没有刚入队但尚未交给 Yamux 的连接。
    pub fn retire_idle(&self, tx: &mpsc::Sender<T>) -> bool {
        let mut lanes = self.lanes.lock().unwrap();
        if self.permits.available_permits() != crate::FORWARDING_SLOTS || lanes.len() < 2 {
            return false;
        }
        if let Some(pos) = lanes
            .iter()
            .position(|l| l.id != 0 && l.tx.same_channel(tx))
        {
            lanes.remove(pos).stop.cancel();
            return true;
        }
        false
    }
    pub async fn send(&self, cancel: &CancellationToken, make: impl FnOnce(Permit) -> T) {
        let Some(total) =
            crate::reserve_forwarding_slot(self.permits.clone(), cancel, &self.cancel).await
        else {
            return;
        };
        let lanes = self.lanes.lock().unwrap();
        let best = lanes
            .iter()
            .filter(|l| !l.stop.is_cancelled() && !l.tx.is_closed())
            .max_by_key(|l| (l.slots.available_permits(), std::cmp::Reverse(l.id)));
        if let Some(lane) = best {
            if let Ok(slot) = lane.slots.clone().try_acquire_owned() {
                let _ = lane.tx.try_send(make(Permit {
                    _total: total,
                    _slot: slot,
                }));
            }
        }
    }
}

/// 总名额和通道名额同生共死，排队、错误及取消路径均由 Drop 释放。
pub struct Permit {
    _total: OwnedSemaphorePermit,
    _slot: OwnedSemaphorePermit,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn least_busy_lane_replacement_and_retirement() {
        let cancel = CancellationToken::new();
        let pool = Pool::new(Some([1; 16]), cancel.clone());
        assert!(!pool.matches(Some([2; 16])));
        assert!(!pool.matches(None));
        let (a, mut ra) = mpsc::channel(4);
        let (b, mut rb) = mpsc::channel(4);
        let first = pool.attach(0, a.clone());
        let second = pool.attach(1, b.clone());
        pool.send(&cancel, |p| p).await;
        pool.send(&cancel, |p| p).await;
        assert!(!pool.retire_idle(&b));
        drop(ra.try_recv().unwrap());
        drop(rb.try_recv().unwrap());
        let (c, _rc) = mpsc::channel(4);
        let third = pool.attach(1, c.clone());
        assert!(second.is_cancelled());
        assert!(!first.is_cancelled());
        assert!(!pool.detach(&b));
        assert!(pool.retire_idle(&c));
        assert!(third.is_cancelled());
        assert!(pool.detach(&a));
        assert!(first.is_cancelled());
    }
}
