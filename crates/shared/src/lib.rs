use std::time::Duration;

use bevy_renet2::prelude::{AckConfig, ChannelConfig, ClientId, ConnectionConfig, SendType};
use serde::{Deserialize, Serialize};

pub const PROTOCOL_ID: u64 = 0x5052_494D_414D_4D4F;
pub const DEFAULT_SERVER_ADDR: &str = "127.0.0.1:5000";
pub const DEFAULT_MAX_CLIENTS: usize = 64;
pub const SERVER_TICK_HZ: u32 = 60;
pub const SNAPSHOT_HZ: u32 = 20;
pub const PLAYER_MOVE_SPEED: f32 = 6.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientChannel {
    Input,
    Command,
}

impl ClientChannel {
    pub fn channels_config() -> Vec<ChannelConfig> {
        vec![
            ChannelConfig {
                channel_id: Self::Input.into(),
                max_memory_usage_bytes: 1024 * 1024,
                send_type: SendType::Unreliable {
                    ordered_reliable_substrate: false,
                },
            },
            ChannelConfig {
                channel_id: Self::Command.into(),
                max_memory_usage_bytes: 5 * 1024 * 1024,
                send_type: SendType::ReliableOrdered {
                    resend_time: Duration::from_millis(200),
                },
            },
        ]
    }
}

impl From<ClientChannel> for u8 {
    fn from(channel: ClientChannel) -> Self {
        match channel {
            ClientChannel::Input => 0,
            ClientChannel::Command => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerChannel {
    Snapshot,
    Events,
}

impl ServerChannel {
    pub fn channels_config() -> Vec<ChannelConfig> {
        vec![
            ChannelConfig {
                channel_id: Self::Snapshot.into(),
                max_memory_usage_bytes: 5 * 1024 * 1024,
                send_type: SendType::Unreliable {
                    ordered_reliable_substrate: false,
                },
            },
            ChannelConfig {
                channel_id: Self::Events.into(),
                max_memory_usage_bytes: 5 * 1024 * 1024,
                send_type: SendType::ReliableOrdered {
                    resend_time: Duration::from_millis(200),
                },
            },
        ]
    }
}

impl From<ServerChannel> for u8 {
    fn from(channel: ServerChannel) -> Self {
        match channel {
            ServerChannel::Snapshot => 0,
            ServerChannel::Events => 1,
        }
    }
}

pub fn connection_config() -> ConnectionConfig {
    ConnectionConfig {
        available_bytes_per_tick: 1024 * 1024,
        ack_config: AckConfig::default(),
        client_channels_config: ClientChannel::channels_config(),
        server_channels_config: ServerChannel::channels_config(),
    }
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct PlayerInput {
    pub up: bool,
    pub down: bool,
    pub left: bool,
    pub right: bool,
}

impl PlayerInput {
    pub fn move_axis(self) -> [f32; 2] {
        let x = (self.right as i8 - self.left as i8) as f32;
        let z = (self.down as i8 - self.up as i8) as f32;
        let len_sq = x * x + z * z;
        if len_sq > 1.0 {
            let inv_len = len_sq.sqrt().recip();
            [x * inv_len, z * inv_len]
        } else {
            [x, z]
        }
    }
}

pub fn step_player_position(position: &mut [f32; 3], input: PlayerInput, dt: f32) {
    let [x, z] = input.move_axis();
    position[0] += x * PLAYER_MOVE_SPEED * dt;
    position[2] += z * PLAYER_MOVE_SPEED * dt;
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PlayerSnapshot {
    pub id: ClientId,
    pub position: [f32; 3],
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum ClientMessage {
    Input(PlayerInput),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ServerMessage {
    PlayerJoined(PlayerSnapshot),
    PlayerLeft { id: ClientId },
    Snapshot {
        server_tick: u64,
        players: Vec<PlayerSnapshot>,
    },
}
