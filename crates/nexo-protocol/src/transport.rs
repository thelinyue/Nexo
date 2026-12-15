//! 可靠流管理仅在双方声明能力后启用。统计由 Agent 采样，不参与授权、计量或节点打分。
use serde::{Deserialize, Serialize};

pub const CAPABILITY: &str = "stream_transport_v1";
pub const MAX_PATHS: usize = 128;
pub const MAX_FLOWS: usize = 512;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Tcp,
    #[default]
    Auto,
    Quic,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuicState {
    #[default]
    Waiting,
    Disabled,
    Idle,
    Unsupported,
    Connecting,
    Ready,
    Unavailable,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Flow {
    pub service_id: String,
    pub revision: i64,
    pub quic: bool,
    pub compressed: bool,
}

/// 每条活跃可靠流分别记录，避免同一服务的混合传输被误报为单一协议。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Link {
    pub node_id: String,
    pub tcp_lanes: u8,
    pub quic: QuicState,
    pub quic_rtt_ms: Option<u32>,
    pub flows: Vec<Flow>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Report {
    pub local_mode: Mode,
    pub effective_mode: Mode,
    pub links: Vec<Link>,
    pub truncated: bool,
}
