use std::time::Duration;

use bevy_renet2::prelude::{AckConfig, ChannelConfig, ConnectionConfig, SendType};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sim::{EntityId, PlayerInput, SERVER_TICK_HZ};

mod input;

pub use input::{
    ACTION_SLOT_COUNT, Action, ActionReceiver, ActionSender, DODGE_ACTION_SLOT, InputRejection,
    Look, MAX_ACTION_RETRY_TICKS, MAX_ACTIONS_PER_TICK, MAX_INPUT_BYTES,
    MAX_INPUT_MESSAGES_PER_TICK, MAX_PENDING_ACTIONS, MAX_REWIND_TICKS, MAX_SEQ_LEAD,
    STALE_INPUT_TICKS, validate_input_packet,
};

pub const PROTOCOL_ID: u64 = 0x5052_494D_414D_4D50; // No need to update this for local testing phase (current)
pub const DEFAULT_SERVER_ADDR: &str = "127.0.0.1:42069";
pub const DEFAULT_MAX_CLIENTS: usize = 1024; // Max renet2 clients
pub const SNAPSHOT_HZ: u32 = 32;
pub const SNAPSHOT_TICK_INTERVAL: u64 = (SERVER_TICK_HZ / SNAPSHOT_HZ) as u64;
pub const MAX_SNAPSHOT_PLAYERS: usize = 70;

#[allow(clippy::manual_is_multiple_of)]
const _: () = assert!(SERVER_TICK_HZ % SNAPSHOT_HZ == 0);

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

pub fn encode<T: Serialize + ?Sized>(value: &T) -> postcard::Result<Vec<u8>> {
    postcard::to_allocvec(value)
}

pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> postcard::Result<T> {
    postcard::from_bytes(bytes)
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PlayerSnapshot {
    pub id: EntityId,
    pub position: [f32; 3],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientMessage {
    Input {
        seq: u64,
        input: PlayerInput,
        actions: Vec<Action>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ServerMessage {
    PlayerJoined(PlayerSnapshot),
    PlayerLeft {
        id: EntityId,
    },
    Snapshot {
        server_tick: u64,
        players: Vec<PlayerSnapshot>,
    },
    LocalPlayerAssigned {
        id: EntityId,
    },
    InputAck {
        last_action_id: u32,
        last_input_seq: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT_INPUT: &[u8] = &[
        0x00, 0xac, 0x02, 0x05, 0x80, 0x80, 0x01, 0x01, 0x2a, 0xac, 0x02, 0x78, 0x03, 0x01, 0x80,
        0x80, 0x01, 0xbf, 0xbb, 0x01,
    ];
    const INPUT_ACK: &[u8] = &[0x04, 0x2a, 0xac, 0x02];
    const PLAYER_JOINED: &[u8] = &[
        0x00, 0x2a, 0x00, 0x00, 0x80, 0x3f, 0x00, 0x00, 0x20, 0x40, 0x00, 0x00, 0x40, 0xc0,
    ];
    const PLAYER_LEFT: &[u8] = &[0x01, 0xac, 0x02];
    const SNAPSHOT: &[u8] = &[
        0x02, 0x78, 0x02, 0x2a, 0x00, 0x00, 0x80, 0x3f, 0x00, 0x00, 0x20, 0x40, 0x00, 0x00, 0x40,
        0xc0, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3f, 0x00, 0x00, 0x80, 0xbf,
    ];
    const LOCAL_PLAYER_ASSIGNED: &[u8] = &[0x03, 0x2a];

    #[test]
    fn client_input_wire_format_is_stable() {
        let message = ClientMessage::Input {
            seq: 300,
            input: PlayerInput {
                buttons: sim::button::UP | sim::button::LEFT,
                yaw: 16384,
            },
            actions: vec![Action {
                id: 42,
                seq: 300,
                view_tick: 120,
                slot: 3,
                aim: Some(Look {
                    yaw: 16384,
                    pitch: -12000,
                }),
            }],
        };

        assert_eq!(encode(&message).unwrap(), CLIENT_INPUT);
    }

    #[test]
    fn maximal_input_fits_without_fragmentation() {
        let message = ClientMessage::Input {
            seq: u64::MAX,
            input: PlayerInput {
                buttons: u16::MAX,
                yaw: u16::MAX,
            },
            actions: vec![
                Action {
                    id: u32::MAX,
                    seq: u64::MAX,
                    view_tick: u64::MAX,
                    slot: u8::MAX,
                    aim: Some(Look {
                        yaw: u16::MAX,
                        pitch: i16::MIN,
                    }),
                };
                MAX_PENDING_ACTIONS
            ],
        };

        let encoded = encode(&message).unwrap();
        assert_eq!(encoded.len(), 1074);
        assert!(encoded.len() <= 1106);
        assert!(encoded.len() <= MAX_INPUT_BYTES);
    }

    #[test]
    fn maximal_snapshot_chunk_fits_without_fragmentation() {
        let message = ServerMessage::Snapshot {
            // Very large (but not theoretical-maximum) ids and ticks still fit
            // 70 players under the 1200-byte unfragmented limit. Ids are never
            // reused, so a long-running server reaches these sizes.
            server_tick: u64::from(u32::MAX),
            players: vec![
                PlayerSnapshot {
                    id: EntityId(u64::from(u32::MAX)),
                    position: [f32::MAX; 3],
                };
                MAX_SNAPSHOT_PLAYERS
            ],
        };

        let encoded = encode(&message).unwrap();
        assert_eq!(encoded.len(), 1197);
        assert!(encoded.len() <= 1200);
    }

    #[test]
    fn input_ack_wire_format_is_stable() {
        let message = ServerMessage::InputAck {
            last_action_id: 42,
            last_input_seq: 300,
        };

        assert_eq!(encode(&message).unwrap(), INPUT_ACK);
    }

    #[test]
    fn player_joined_wire_format_is_stable() {
        let message = ServerMessage::PlayerJoined(PlayerSnapshot {
            id: EntityId(42),
            position: [1.0, 2.5, -3.0],
        });

        assert_eq!(encode(&message).unwrap(), PLAYER_JOINED);
    }

    #[test]
    fn player_left_wire_format_is_stable() {
        let message = ServerMessage::PlayerLeft { id: EntityId(300) };

        assert_eq!(encode(&message).unwrap(), PLAYER_LEFT);
    }

    #[test]
    fn snapshot_wire_format_is_stable() {
        let message = ServerMessage::Snapshot {
            server_tick: 120,
            players: vec![
                PlayerSnapshot {
                    id: EntityId(42),
                    position: [1.0, 2.5, -3.0],
                },
                PlayerSnapshot {
                    id: EntityId(7),
                    position: [0.0, 0.5, -1.0],
                },
            ],
        };

        assert_eq!(encode(&message).unwrap(), SNAPSHOT);
    }

    #[test]
    fn local_player_assigned_wire_format_is_stable() {
        let message = ServerMessage::LocalPlayerAssigned { id: EntityId(42) };

        assert_eq!(encode(&message).unwrap(), LOCAL_PLAYER_ASSIGNED);
    }
}
