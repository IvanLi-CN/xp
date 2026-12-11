//! Hysteria2 listener snapshot types shared by XP and `xp-proxy`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hysteria2BandwidthSnapshot {
    pub up_mbps: u32,
    pub down_mbps: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Hysteria2CongestionSnapshot {
    #[default]
    Bbr,
    Brutal,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Hysteria2MasqueradeSnapshot {
    Proxy {
        url: String,
    },
    File {
        dir: String,
    },
    String {
        content: String,
        #[serde(default = "default_200")]
        status: u16,
    },
    #[default]
    NotFound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hysteria2HopRangeSnapshot {
    pub start: u16,
    pub end: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hysteria2QuicSnapshot {
    pub stream_receive_window: u32,
    pub connection_receive_window: u32,
    pub max_idle_timeout_secs: u64,
    pub max_incoming_streams: u32,
}

impl Default for Hysteria2QuicSnapshot {
    fn default() -> Self {
        Self {
            stream_receive_window: 1 << 20,
            connection_receive_window: 4 << 20,
            max_idle_timeout_secs: 30,
            max_incoming_streams: 256,
        }
    }
}

fn default_200() -> u16 {
    200
}
