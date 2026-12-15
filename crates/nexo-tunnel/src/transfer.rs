//! 两端共用的转发缓冲与计量流水线。预算始终属于原逻辑流的一个方向，
//! 只在写入成功后扣减；预取失败不能使当前尚可使用的预算作废。
use std::{future::Future, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Instant,
};
use tokio_util::task::AbortOnDropHandle;

const SMALL: usize = 8192;
const LARGE: usize = 65536;
const FIRST_GRANT: u32 = 64 * 1024;
pub const MAX_GRANT: u32 = 1024 * 1024;

/// 只限制额外扩容；超过上限继续用基础缓冲，不阻塞其他连接。
struct Buffer {
    bytes: Vec<u8>,
    extra: Option<OwnedSemaphorePermit>,
    full: u8,
}
impl Buffer {
    fn new() -> Self {
        Self {
            bytes: vec![0; SMALL],
            extra: None,
            full: 0,
        }
    }
    fn adapt(&mut self, n: usize) {
        static SLOTS: std::sync::OnceLock<Arc<Semaphore>> = std::sync::OnceLock::new();
        if self.extra.is_some() {
            return;
        }
        if n != SMALL {
            self.full = 0;
            return;
        }
        self.full += 1;
        if self.full < 4 {
            return;
        }
        self.full = 0;
        if let Ok(slot) = SLOTS
            .get_or_init(|| Arc::new(Semaphore::new(1024)))
            .clone()
            .try_acquire_owned()
        {
            self.extra = Some(slot);
            self.bytes.resize(LARGE, 0);
        }
    }
}

async fn plain<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    mut r: R,
    mut w: W,
) -> std::io::Result<()> {
    let mut buf = Buffer::new();
    loop {
        let n = r.read(&mut buf.bytes).await?;
        if n == 0 {
            return w.shutdown().await;
        }
        w.write_all(&buf.bytes[..n]).await?;
        w.flush().await?;
        buf.adapt(n);
    }
}

/// HTTP 请求边界由 Caddy 解析，入口 socket 的 EOF 表示整条回源连接已关闭，
/// 继续等待视频源站 EOF 会白白传输剩余内容。原始 TCP 必须保留半关闭语义。
pub async fn duplex<E>(
    web: bool,
    upload: impl Future<Output = Result<(), E>>,
    download: impl Future<Output = Result<(), E>>,
) -> Result<(), E> {
    if web {
        tokio::select! {r=upload=>r,r=download=>r}
    } else {
        tokio::try_join!(upload, download)?;
        Ok(())
    }
}

/// 参数顺序固定为入口、回源，便于与计量路径使用相同的取消逻辑。
pub async fn copy<
    A: AsyncRead + AsyncWrite + Unpin + ?Sized,
    B: AsyncRead + AsyncWrite + Unpin + ?Sized,
>(
    a: &mut A,
    b: &mut B,
    web: bool,
) -> std::io::Result<()> {
    let (ar, aw) = tokio::io::split(a);
    let (br, bw) = tokio::io::split(b);
    duplex(web, plain(ar, bw), plain(br, aw)).await
}

/// 实际的归还协议由 Agent/节点各自的 Drop 实现。收到后尚未被取走的额度也必须归还。
pub trait Credit: Send + 'static {
    fn remaining(&self) -> u64;
    fn charge(&mut self, bytes: u64, to_origin: bool);
}

type Pending<G> = AbortOnDropHandle<anyhow::Result<(G, Duration)>>;

pub async fn metered<R, W, G, F, Fut>(
    mut r: R,
    mut w: W,
    to_origin: bool,
    flush: bool,
    acquire: F,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    G: Credit,
    F: Fn(u32) -> Fut,
    Fut: Future<Output = anyhow::Result<G>> + Send + 'static,
{
    let mut buf = Buffer::new();
    let mut grant: Option<G> = None;
    let mut next: Option<Pending<G>> = None;
    let mut requested = FIRST_GRANT;
    let mut threshold = 0;
    let mut started = Instant::now();
    let mut initial = 0;
    let mut rtt = Duration::ZERO;
    loop {
        let n = tokio::select! {
            value=r.read(&mut buf.bytes)=>value?,
            _=tokio::time::sleep(Duration::from_millis(250)),if grant.is_some()=>{
                grant.take();next.take();requested=FIRST_GRANT;continue;
            }
        };
        if n == 0 {
            grant.take();
            next.take();
            w.shutdown().await?;
            return Ok(());
        }
        let mut offset = 0;
        while offset < n {
            if grant.as_ref().is_none_or(|g| g.remaining() == 0) {
                grant.take();
                let prefetched = if let Some(task) = next.take() {
                    task.await.ok().and_then(Result::ok)
                } else {
                    None
                };
                let credit = if let Some((g, elapsed)) = prefetched {
                    rtt = (rtt + elapsed) / 2;
                    g
                } else {
                    let sent = Instant::now();
                    let g = acquire(requested).await?;
                    rtt = sent.elapsed();
                    g
                };
                initial = credit.remaining();
                anyhow::ensure!(
                    initial > 0 && initial <= u64::from(MAX_GRANT),
                    "转发预算响应无效"
                );
                // 小额尾款不预取。下次仍申请首包大小，由控制器裁剪，避免其他流
                // 归还额度后本流仍逐字节往返。旧控制器的 256 KiB 上限仍可流水线续领。
                threshold = if initial < u64::from(FIRST_GRANT) {
                    requested = FIRST_GRANT;
                    0
                } else {
                    (initial * 3 / 4).min(initial.saturating_sub(32 * 1024))
                };
                started = Instant::now();
                grant = Some(credit);
            }
            let g = grant.as_mut().unwrap();
            let end = n.min(offset + g.remaining() as usize);
            let count = w.write(&buf.bytes[offset..end]).await?;
            anyhow::ensure!(count > 0, "计量转发写入中断");
            g.charge(count as u64, to_origin);
            offset += count;
            if next.is_none() && threshold > 0 && g.remaining() <= threshold {
                let elapsed = started.elapsed().as_micros().max(1);
                let bdp = u128::from(initial - g.remaining()) * rtt.as_micros() / elapsed;
                // 本机控制器往返很短，不让容量随单个数据包的间隔反复降回首包大小。
                let floor = if elapsed < 100_000 {
                    256 * 1024
                } else {
                    u128::from(FIRST_GRANT)
                };
                requested = (bdp * 2).clamp(floor, u128::from(MAX_GRANT)) as u32;
                // 持续写入时逐级扩容，每方向至多一个预取，不为小请求开启后台任务。
                requested = requested.min((initial * 4) as u32);
                let request = acquire(requested);
                next = Some(AbortOnDropHandle::new(tokio::spawn(async move {
                    let sent = Instant::now();
                    Ok((request.await?, sent.elapsed()))
                })));
            }
        }
        if flush {
            w.flush().await?;
        }
        buf.adapt(n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    struct TestCredit {
        available: u64,
        used: u64,
        report: mpsc::UnboundedSender<u64>,
    }
    impl Credit for TestCredit {
        fn remaining(&self) -> u64 {
            self.available - self.used
        }
        fn charge(&mut self, n: u64, _: bool) {
            self.used += n;
            assert!(self.used <= self.available);
        }
    }
    impl Drop for TestCredit {
        fn drop(&mut self) {
            let _ = self.report.send(self.used);
        }
    }

    #[tokio::test]
    async fn prefetch_before_exhaustion_returns_both_grants_on_cancel() {
        let (mut tx, rx) = tokio::io::duplex(65536);
        let (report, mut reports) = mpsc::unbounded_channel();
        let (issued, mut requests) = mpsc::unbounded_channel();
        let task = tokio::spawn(metered(rx, tokio::io::sink(), true, false, move |size| {
            let grant = TestCredit {
                available: u64::from(size),
                used: 0,
                report: report.clone(),
            };
            let issued = issued.clone();
            async move {
                issued.send(size).unwrap();
                Ok(grant)
            }
        }));
        tx.write_all(&[1; 32768]).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            assert_eq!(requests.recv().await, Some(65536));
            assert!(requests.recv().await.unwrap() <= MAX_GRANT);
        })
        .await
        .unwrap();
        task.abort();
        let _ = task.await;
        let mut counts = vec![];
        while let Some(count) = reports.recv().await {
            counts.push(count);
        }
        counts.sort_unstable();
        assert_eq!(counts, [0, 32768]);
    }

    #[tokio::test]
    async fn short_grant_limits_write_and_denial_stops_transfer() {
        let (report, mut reports) = mpsc::unbounded_channel();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let mut output = Vec::new();
        let result = metered(&b"abcdef"[..], &mut output, false, false, |size| {
            assert_eq!(size, FIRST_GRANT, "短授权不能永久压低下一次申请量");
            let first = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0;
            let report = report.clone();
            async move {
                anyhow::ensure!(first, "已用尽");
                Ok(TestCredit {
                    available: 3,
                    used: 0,
                    report,
                })
            }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(output, b"abc");
        assert_eq!(reports.try_recv().unwrap(), 3);
        assert!(reports.try_recv().is_err());
    }
}
