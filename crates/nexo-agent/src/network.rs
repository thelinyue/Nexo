//! 运行统计仅随控制会话存在。按入口注册弱引用，节点撤销不会残留旧会话；
//! 只在开流/结束时更新，不在转发字节的热路径加锁。
use nexo_protocol::transport::{Flow, Link, Mode, QuicState, Report, MAX_FLOWS, MAX_PATHS};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::watch;

#[derive(Clone)]
pub struct Network {
    pub mode: watch::Receiver<Mode>,
    links: Arc<Mutex<Vec<Weak<Path>>>>,
}
pub struct Path {
    pub mode: watch::Receiver<Mode>,
    link: Mutex<Link>,
}

impl Network {
    pub fn new(mode: watch::Receiver<Mode>) -> Self {
        Self {
            mode,
            links: Default::default(),
        }
    }
    pub fn register(&self, node_id: String) -> Arc<Path> {
        let path = Arc::new(Path {
            mode: self.mode.clone(),
            link: Mutex::new(Link {
                node_id,
                tcp_lanes: 0,
                quic: QuicState::Waiting,
                quic_rtt_ms: None,
                flows: vec![],
            }),
        });
        let mut links = self.links.lock().unwrap();
        links.retain(|l| l.strong_count() > 0);
        links.push(Arc::downgrade(&path));
        path
    }
    pub fn report(&self, local_mode: Mode) -> Report {
        let mut links = Vec::new();
        let mut left = MAX_FLOWS;
        let mut truncated = false;
        for path in self.links.lock().unwrap().iter().filter_map(Weak::upgrade) {
            if links.len() == MAX_PATHS {
                truncated = true;
                break;
            }
            let mut link = path.link.lock().unwrap().clone();
            if link.flows.len() > left {
                truncated = true;
                link.flows.truncate(left);
            }
            left -= link.flows.len();
            links.push(link);
        }
        Report {
            local_mode,
            effective_mode: *self.mode.borrow(),
            links,
            truncated,
        }
    }
}

impl Path {
    pub fn quic(&self, state: QuicState, rtt: Option<std::time::Duration>) {
        let mut link = self.link.lock().unwrap();
        link.quic = state;
        link.quic_rtt_ms = rtt.map(|v| v.as_millis().clamp(1, 30000) as u32);
    }
    pub fn lane(&self) -> impl Drop + '_ {
        self.link.lock().unwrap().tcp_lanes += 1;
        struct Guard<'a>(&'a Path);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.link.lock().unwrap().tcp_lanes -= 1;
            }
        }
        Guard(self)
    }
    pub fn stream(&self, flow: Flow) -> impl Drop + '_ {
        self.link.lock().unwrap().flows.push(flow.clone());
        struct Guard<'a>(&'a Path, Flow);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                let mut link = self.0.link.lock().unwrap();
                if let Some(index) = link.flows.iter().position(|v| v == &self.1) {
                    link.flows.swap_remove(index);
                }
            }
        }
        Guard(self, flow)
    }
}
