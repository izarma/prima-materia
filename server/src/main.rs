use std::{
    collections::{BTreeMap, HashMap},
    net::{SocketAddr, UdpSocket},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(debug_assertions)]
use bevy::ecs::schedule::{LogLevel, ScheduleBuildSettings};
use bevy::{app::ScheduleRunnerPlugin, log::LogPlugin, prelude::*};
use bevy_renet2::{
    netcode::{
        NativeSocket, NetcodeServerPlugin, NetcodeServerTransport, NetcodeTransportError,
        ServerAuthentication, ServerSetupConfig,
    },
    prelude::{ClientId, RenetReceive, RenetServer, RenetServerPlugin, ServerEvent},
};
use clap::Parser;
use protocol::{
    Action, ActionReceiver, ClientChannel, ClientMessage, DEFAULT_MAX_CLIENTS, DEFAULT_SERVER_ADDR,
    MAX_ACTIONS_PER_TICK, MAX_INPUT_BYTES, MAX_INPUT_MESSAGES_PER_TICK, MAX_PENDING_ACTIONS,
    PROTOCOL_ID, PlayerSnapshot, SNAPSHOT_TICK_INTERVAL, STALE_INPUT_TICKS, ServerChannel,
    ServerMessage, connection_config, validate_input_packet,
};
use sim::{EntityId, PlayerInput, SERVER_TICK_HZ};

#[derive(Debug, Parser)]
#[command(about = "Prima Materia dedicated game server")]
struct Cli {
    #[arg(long, default_value = DEFAULT_SERVER_ADDR)]
    addr: SocketAddr,
    #[arg(long, default_value_t = DEFAULT_MAX_CLIENTS)]
    max_clients: usize,
}

#[derive(Debug, thiserror::Error)]
enum ServerError {
    #[error("failed to bind server socket at {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        source: std::io::Error,
    },
    #[error("failed to initialize netcode server transport: {0}")]
    Transport(#[from] bevy_renet2::netcode::NetcodeError),
    #[error("failed to configure server transport socket: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Default, Resource, Deref, DerefMut)]
struct Simulation(sim::World);

#[derive(Debug, Default, Resource)]
struct Lobby {
    players: HashMap<ClientId, PlayerSession>,
    next_entity_id: u64,
}

#[derive(Debug)]
struct PlayerSession {
    entity_id: EntityId,
    last_input_seq: u64,
    actions: ActionReceiver,
    idle_ticks: u32,
    rejected_packets: u64,
    expired_actions: usize,
}

#[derive(Debug, Default, Resource)]
struct PendingInputs(BTreeMap<EntityId, PlayerInput>);

#[derive(Debug, Default, Resource)]
struct PendingActions(Vec<(EntityId, Action)>);

#[derive(Debug, SystemSet, Clone, PartialEq, Eq, Hash)]
enum ServerSet {
    Receive,
    Simulate,
    Send,
}

fn main() -> Result<(), ServerError> {
    let cli = Cli::parse();
    let (server, transport) = create_server_transport(cli.addr, cli.max_clients)?;

    let mut app = App::new();
    app.add_plugins(
        MinimalPlugins.set(ScheduleRunnerPlugin::run_loop(Duration::from_secs_f64(
            1.0 / SERVER_TICK_HZ as f64,
        ))),
    );
    app.add_plugins((LogPlugin::default(), bevy::app::TerminalCtrlCHandlerPlugin));
    app.add_plugins((RenetServerPlugin, NetcodeServerPlugin));

    app.insert_resource(server);
    app.insert_resource(transport);
    app.insert_resource(Time::<Fixed>::from_hz(SERVER_TICK_HZ as f64));
    app.init_resource::<Lobby>();
    app.init_resource::<Simulation>();
    app.init_resource::<PendingInputs>();
    app.init_resource::<PendingActions>();

    app.configure_sets(
        FixedUpdate,
        (ServerSet::Receive, ServerSet::Simulate, ServerSet::Send).chain(),
    );

    app.add_systems(PreUpdate, handle_client_events.after(RenetReceive));
    app.add_systems(
        FixedUpdate,
        receive_player_inputs.in_set(ServerSet::Receive),
    );
    app.add_systems(Update, log_transport_errors);
    app.add_systems(FixedUpdate, step_world.in_set(ServerSet::Simulate));
    app.add_systems(FixedUpdate, send_snapshots.in_set(ServerSet::Send));

    #[cfg(debug_assertions)]
    app.configure_schedules(ScheduleBuildSettings {
        ambiguity_detection: LogLevel::Error,
        ..default()
    });
    info!("Server listening on udp://{}", cli.addr);
    app.run();
    Ok(())
}

fn create_server_transport(
    addr: SocketAddr,
    max_clients: usize,
) -> Result<(RenetServer, NetcodeServerTransport), ServerError> {
    let socket = UdpSocket::bind(addr).map_err(|source| ServerError::Bind { addr, source })?;
    let current_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before UNIX epoch");

    let server_config = ServerSetupConfig {
        current_time,
        max_token_lifetime: 5,
        max_clients,
        protocol_id: PROTOCOL_ID,
        socket_addresses: vec![vec![addr]],
        authentication: ServerAuthentication::Unsecure,
    };

    let transport = NetcodeServerTransport::new(server_config, NativeSocket::new(socket)?)?;
    let server = RenetServer::new(connection_config());
    Ok((server, transport))
}

fn handle_client_events(
    mut server: ResMut<RenetServer>,
    mut events: MessageReader<ServerEvent>,
    mut lobby: ResMut<Lobby>,
    mut world: ResMut<Simulation>,
) {
    for event in events.read() {
        match event {
            ServerEvent::ClientConnected { client_id } => {
                info!("Player {} connected", client_id);
                let id = EntityId(lobby.next_entity_id);
                lobby.next_entity_id += 1;
                world.spawn(id);
                let position = world.players[&id].position;

                server.send_message(
                    *client_id,
                    ServerChannel::Events,
                    protocol::encode(&ServerMessage::LocalPlayerAssigned { id }).unwrap(),
                );

                for (&other_id, other) in &world.players {
                    if other_id == id {
                        continue;
                    }
                    let msg = ServerMessage::PlayerJoined(PlayerSnapshot {
                        id: other_id,
                        position: other.position,
                    });
                    server.send_message(
                        *client_id,
                        ServerChannel::Events,
                        protocol::encode(&msg).unwrap(),
                    );
                }

                lobby.players.insert(
                    *client_id,
                    PlayerSession {
                        entity_id: id,
                        last_input_seq: 0,
                        actions: ActionReceiver::default(),
                        idle_ticks: 0,
                        rejected_packets: 0,
                        expired_actions: 0,
                    },
                );
                server.broadcast_message(
                    ServerChannel::Events,
                    protocol::encode(&ServerMessage::PlayerJoined(PlayerSnapshot {
                        id,
                        position,
                    }))
                    .unwrap(),
                );
            }
            ServerEvent::ClientDisconnected { client_id, reason } => {
                info!("Player {} disconnected: {}", client_id, reason);
                if let Some(session) = lobby.players.remove(client_id) {
                    world.remove(session.entity_id);
                    server.broadcast_message(
                        ServerChannel::Events,
                        protocol::encode(&ServerMessage::PlayerLeft {
                            id: session.entity_id,
                        })
                        .unwrap(),
                    );
                }
            }
        }
    }
}

fn receive_player_inputs(
    mut server: ResMut<RenetServer>,
    mut lobby: ResMut<Lobby>,
    world: Res<Simulation>,
    mut pending: ResMut<PendingInputs>,
    mut pending_actions: ResMut<PendingActions>,
) {
    for (&client_id, session) in &mut lobby.players {
        let messages =
            std::iter::from_fn(|| server.receive_message(client_id, ClientChannel::Input));
        ingest_player_inputs(
            client_id,
            session,
            &world,
            messages,
            &mut pending.0,
            &mut pending_actions.0,
        );
    }
}

fn ingest_player_inputs<M>(
    client_id: ClientId,
    session: &mut PlayerSession,
    world: &sim::World,
    messages: impl IntoIterator<Item = M>,
    pending: &mut BTreeMap<EntityId, PlayerInput>,
    pending_actions: &mut Vec<(EntityId, Action)>,
) where
    M: AsRef<[u8]>,
{
    session.idle_ticks = session.idle_ticks.saturating_add(1);
    let mut decoded_messages = 0;
    let mut remaining_actions = MAX_ACTIONS_PER_TICK;
    for bytes in messages {
        if decoded_messages >= MAX_INPUT_MESSAGES_PER_TICK {
            continue;
        }
        decoded_messages += 1;
        let bytes = bytes.as_ref();
        if bytes.len() > MAX_INPUT_BYTES {
            continue;
        }

        match protocol::decode::<ClientMessage>(bytes) {
            Ok(message) => process_player_input(
                session,
                world.tick,
                world.players.contains_key(&session.entity_id),
                message,
                &mut remaining_actions,
                pending,
                pending_actions,
            ),
            Err(err) => warn!("Invalid input from player {}: {}", client_id, err),
        }
    }

    if session.idle_ticks >= STALE_INPUT_TICKS
        && let Some(player) = world.players.get(&session.entity_id)
    {
        pending.insert(
            session.entity_id,
            PlayerInput {
                buttons: 0,
                yaw: player.input.yaw,
            },
        );
    }
}

fn process_player_input(
    session: &mut PlayerSession,
    world_tick: u64,
    entity_exists: bool,
    message: ClientMessage,
    remaining_actions: &mut usize,
    pending: &mut BTreeMap<EntityId, PlayerInput>,
    pending_actions: &mut Vec<(EntityId, Action)>,
) {
    let ClientMessage::Input {
        seq,
        input,
        actions,
    } = message;
    if actions.len() > MAX_PENDING_ACTIONS {
        session.rejected_packets = session.rejected_packets.saturating_add(1);
        debug!(
            "Rejected input from player {}: action_count={} rejected_packets={}",
            session.entity_id.0,
            actions.len(),
            session.rejected_packets
        );
        return;
    }
    if let Err(reason) = validate_input_packet(
        seq,
        session.last_input_seq,
        session.idle_ticks,
        world_tick,
        &actions,
    ) {
        session.rejected_packets = session.rejected_packets.saturating_add(1);
        debug!(
            "Rejected input from player {}: reason={:?} rejected_packets={}",
            session.entity_id.0, reason, session.rejected_packets
        );
        return;
    }

    let newest_seq = session.last_input_seq.max(seq);
    let (accepted, expired) = session
        .actions
        .accept(&actions, newest_seq, *remaining_actions);
    *remaining_actions = remaining_actions.saturating_sub(accepted.len());
    if expired > 0 {
        session.expired_actions = session.expired_actions.saturating_add(expired);
        debug!(
            "Expired actions for player {}: expired={} total_expired={}",
            session.entity_id.0, expired, session.expired_actions
        );
    }
    pending_actions.extend(
        accepted
            .into_iter()
            .map(|action| (session.entity_id, action)),
    );

    if seq > session.last_input_seq && entity_exists {
        session.last_input_seq = seq;
        session.idle_ticks = 0;
        pending.insert(session.entity_id, input);
    }
}

fn step_world(
    mut world: ResMut<Simulation>,
    mut pending: ResMut<PendingInputs>,
    mut actions: ResMut<PendingActions>,
) {
    world.step(&pending.0);
    pending.0.clear();

    let apply_tick = world.tick;
    actions.0.sort_by_key(|(entity_id, _)| *entity_id);
    for (entity_id, action) in actions.0.drain(..) {
        debug!(
            "Action entity={} id={} slot={} apply_tick={} view_tick={} apply_view_delta={}",
            entity_id.0,
            action.id,
            action.slot,
            apply_tick,
            action.view_tick,
            apply_tick.saturating_sub(action.view_tick)
        );
    }
}

fn send_snapshots(mut server: ResMut<RenetServer>, world: Res<Simulation>, lobby: Res<Lobby>) {
    if !world.tick.is_multiple_of(SNAPSHOT_TICK_INTERVAL) {
        return;
    }

    let players = world
        .players
        .iter()
        .map(|(&id, player)| PlayerSnapshot {
            id,
            position: player.position,
        })
        .collect();
    let snapshot = ServerMessage::Snapshot {
        server_tick: world.tick,
        players,
    };
    server.broadcast_message(
        ServerChannel::Snapshot,
        protocol::encode(&snapshot).unwrap(),
    );

    for (&client_id, session) in &lobby.players {
        let ack = ServerMessage::InputAck {
            last_action_id: session.actions.last_id(),
            last_input_seq: session.last_input_seq,
        };
        server.send_message(
            client_id,
            ServerChannel::Snapshot,
            protocol::encode(&ack).unwrap(),
        );
    }
}

fn log_transport_errors(mut errors: MessageReader<NetcodeTransportError>) {
    for error in errors.read() {
        error!("Netcode transport error: {}", error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> PlayerSession {
        PlayerSession {
            entity_id: EntityId(1),
            last_input_seq: 0,
            actions: ActionReceiver::default(),
            idle_ticks: 0,
            rejected_packets: 0,
            expired_actions: 0,
        }
    }

    fn test_world() -> sim::World {
        let mut world = sim::World::default();
        world.spawn(EntityId(1));
        world.tick = 100;
        world
    }

    fn run_ingest(
        session: &mut PlayerSession,
        world: &sim::World,
        messages: Vec<Vec<u8>>,
    ) -> (BTreeMap<EntityId, PlayerInput>, Vec<(EntityId, Action)>) {
        let mut pending = BTreeMap::new();
        let mut pending_actions = Vec::new();
        ingest_player_inputs(
            1,
            session,
            world,
            messages,
            &mut pending,
            &mut pending_actions,
        );
        (pending, pending_actions)
    }

    fn encoded(message: ClientMessage) -> Vec<u8> {
        protocol::encode(&message).unwrap()
    }

    fn encoded_input(seq: u64, input: PlayerInput) -> Vec<u8> {
        encoded(ClientMessage::Input {
            seq,
            input,
            actions: Vec::new(),
        })
    }

    fn action(id: u32, seq: u64) -> Action {
        Action {
            id,
            seq,
            view_tick: 0,
            slot: 0,
            aim: None,
        }
    }

    fn input(seq: u64, actions: Vec<Action>) -> ClientMessage {
        ClientMessage::Input {
            seq,
            input: PlayerInput::default(),
            actions,
        }
    }

    #[test]
    fn rejected_packet_preserves_state_and_the_next_good_packet_works() {
        let mut session = PlayerSession {
            entity_id: EntityId(1),
            last_input_seq: 0,
            actions: ActionReceiver::default(),
            idle_ticks: 0,
            rejected_packets: 0,
            expired_actions: 0,
        };
        let mut pending = BTreeMap::new();
        let mut pending_actions = Vec::new();
        let mut budget = MAX_ACTIONS_PER_TICK;
        process_player_input(
            &mut session,
            100,
            true,
            input(100, vec![action(1, 100)]),
            &mut budget,
            &mut pending,
            &mut pending_actions,
        );
        pending.clear();
        pending_actions.clear();

        let mut invalid_action = action(2, 101);
        invalid_action.seq = u64::MAX;
        process_player_input(
            &mut session,
            100,
            true,
            input(101, vec![invalid_action]),
            &mut budget,
            &mut pending,
            &mut pending_actions,
        );

        assert_eq!(session.last_input_seq, 100);
        assert_eq!(session.actions.last_id(), 1);
        assert_eq!(session.rejected_packets, 1);
        assert!(pending.is_empty());
        assert!(pending_actions.is_empty());

        process_player_input(
            &mut session,
            101,
            true,
            input(101, vec![action(2, 101)]),
            &mut budget,
            &mut pending,
            &mut pending_actions,
        );
        assert_eq!(session.last_input_seq, 101);
        assert_eq!(session.actions.last_id(), 2);
        assert_eq!(pending_actions, vec![(EntityId(1), action(2, 101))]);
    }

    #[test]
    fn newest_sequence_wins_movement() {
        let first = PlayerInput {
            buttons: sim::button::UP,
            yaw: 10,
        };
        let newest = PlayerInput {
            buttons: sim::button::RIGHT,
            yaw: 30,
        };
        let older = PlayerInput {
            buttons: sim::button::DOWN,
            yaw: 20,
        };
        let mut session = session();
        let world = test_world();

        let (pending, _) = run_ingest(
            &mut session,
            &world,
            vec![
                encoded_input(1, first),
                encoded_input(3, newest),
                encoded_input(2, older),
            ],
        );

        assert_eq!(session.last_input_seq, 3);
        assert_eq!(pending.get(&EntityId(1)), Some(&newest));
    }

    #[test]
    fn stale_input_is_neutralized_while_keeping_yaw() {
        let mut session = session();
        session.idle_ticks = STALE_INPUT_TICKS - 1;
        let mut world = test_world();
        world.players.get_mut(&EntityId(1)).unwrap().input = PlayerInput {
            buttons: sim::button::RUN,
            yaw: 4_242,
        };

        let (pending, _) = run_ingest(&mut session, &world, Vec::new());

        assert_eq!(session.idle_ticks, STALE_INPUT_TICKS);
        assert_eq!(
            pending.get(&EntityId(1)),
            Some(&PlayerInput {
                buttons: 0,
                yaw: 4_242,
            })
        );
    }

    #[test]
    fn only_the_first_64_messages_are_processed() {
        let total_messages = MAX_INPUT_MESSAGES_PER_TICK + 1;
        let messages = (1..=total_messages)
            .map(|seq| {
                encoded_input(
                    u64::try_from(seq).unwrap(),
                    PlayerInput {
                        buttons: 0,
                        yaw: u16::try_from(seq).unwrap(),
                    },
                )
            })
            .collect();
        let mut session = session();
        let world = test_world();

        let (pending, _) = run_ingest(&mut session, &world, messages);

        let expected_seq = u64::try_from(MAX_INPUT_MESSAGES_PER_TICK).unwrap();
        let expected_yaw = u16::try_from(MAX_INPUT_MESSAGES_PER_TICK).unwrap();
        assert_eq!(session.last_input_seq, expected_seq);
        assert_eq!(
            pending.get(&EntityId(1)),
            Some(&PlayerInput {
                buttons: 0,
                yaw: expected_yaw,
            })
        );
    }

    #[test]
    fn oversized_packets_are_ignored_and_the_next_good_packet_works() {
        let mut oversized = encoded_input(1, PlayerInput::default());
        oversized.resize(MAX_INPUT_BYTES + 1, 0);
        let mut session = session();
        let world = test_world();

        let (pending, _) = run_ingest(&mut session, &world, vec![oversized]);
        assert_eq!(session.last_input_seq, 0);
        assert!(pending.is_empty());

        let expected = PlayerInput {
            buttons: sim::button::UP,
            yaw: 10,
        };
        let (pending, _) = run_ingest(&mut session, &world, vec![encoded_input(1, expected)]);
        assert_eq!(session.last_input_seq, 1);
        assert_eq!(pending.get(&EntityId(1)), Some(&expected));
    }

    #[test]
    fn ingest_rejects_invalid_packets_without_changing_state() {
        let mut future_seq = action(1, 1);
        future_seq.seq = u64::MAX;
        let mut invalid_slot = action(1, 1);
        invalid_slot.slot = protocol::ACTION_SLOT_COUNT;
        let mut future_view = action(1, 1);
        future_view.view_tick = 101;
        let mut session = session();
        let world = test_world();

        let (pending, pending_actions) = run_ingest(
            &mut session,
            &world,
            vec![
                encoded_input(u64::MAX, PlayerInput::default()),
                encoded(input(1, vec![future_seq])),
                encoded(input(1, vec![invalid_slot])),
                encoded(input(1, vec![future_view])),
            ],
        );

        assert_eq!(session.last_input_seq, 0);
        assert_eq!(session.actions.last_id(), 0);
        assert_eq!(session.rejected_packets, 4);
        assert!(pending.is_empty());
        assert!(pending_actions.is_empty());

        let (_, pending_actions) = run_ingest(
            &mut session,
            &world,
            vec![encoded(input(1, vec![action(1, 1)]))],
        );
        assert_eq!(session.last_input_seq, 1);
        assert_eq!(session.actions.last_id(), 1);
        assert_eq!(pending_actions, vec![(EntityId(1), action(1, 1))]);
    }
}
