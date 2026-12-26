use std::{
    collections::{BTreeMap, HashMap, VecDeque},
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
    MAX_REWIND_TICKS, MAX_SNAPSHOT_PLAYERS, PROTOCOL_ID, PlayerSnapshot, SNAPSHOT_TICK_INTERVAL,
    STALE_INPUT_TICKS, ServerChannel, ServerMessage, connection_config, validate_input_packet,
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

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct InputMetrics {
    oversized_messages: u64,
    messages_over_tick_cap: u64,
    decode_failures: u64,
    validation_rejections: u64,
    expired_actions: u64,
    rewind_clamps: u64,
}

const ACTION_LATENESS_WINDOW_TICKS: u64 = SERVER_TICK_HZ as u64;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct LatenessMetrics {
    known_samples: u64,
    unknown_samples: u64,
    late_actions: u64,
    total_ticks: u64,
    max_ticks: u64,
}

#[derive(Debug, Clone, Copy)]
struct PacketOffsetSample {
    received_tick: u64,
    offset: u64,
}

#[derive(Debug, Default)]
struct ActionLateness {
    window: VecDeque<PacketOffsetSample>,
    /// Tick the effective baseline was last recomputed for. Computing it once
    /// per tick stops a batch of buffered packets from becoming each other's
    /// baseline.
    baseline_tick: u64,
    /// Most recent non-empty baseline, reused while the window is empty.
    last_baseline: Option<u64>,
    metrics: LatenessMetrics,
    reported_metrics: LatenessMetrics,
}

impl ActionLateness {
    /// The offset baseline for actions observed at `world_tick`.
    ///
    /// It is recomputed at most once per server tick. When a stall empties the
    /// window, the last non-empty baseline is reused so the buffered packets
    /// that follow a hitch are measured against the pre-hitch offset instead of
    /// being counted as on-time or unknown.
    fn baseline(&mut self, world_tick: u64) -> Option<u64> {
        while self.window.front().is_some_and(|sample| {
            world_tick.saturating_sub(sample.received_tick) >= ACTION_LATENESS_WINDOW_TICKS
        }) {
            self.window.pop_front();
        }

        if world_tick != self.baseline_tick {
            if let Some(offset) = self.window.iter().map(|sample| sample.offset).min() {
                self.last_baseline = Some(offset);
            }
            self.baseline_tick = world_tick;
        }
        self.last_baseline
    }

    fn observe_packet(
        &mut self,
        world_tick: u64,
        packet_seq: u64,
        accepted_actions: &[Action],
        newer_sequence: bool,
    ) {
        let baseline = self.baseline(world_tick);
        for action in accepted_actions {
            let Some(baseline) = baseline else {
                self.metrics.unknown_samples = self.metrics.unknown_samples.saturating_add(1);
                continue;
            };
            let action_age = world_tick.saturating_sub(action.seq);
            let lateness = action_age.saturating_sub(baseline);
            self.metrics.known_samples = self.metrics.known_samples.saturating_add(1);
            self.metrics.total_ticks = self.metrics.total_ticks.saturating_add(lateness);
            self.metrics.max_ticks = self.metrics.max_ticks.max(lateness);
            if lateness > 0 {
                self.metrics.late_actions = self.metrics.late_actions.saturating_add(1);
            }
        }

        if newer_sequence {
            self.window.push_back(PacketOffsetSample {
                received_tick: world_tick,
                offset: world_tick.saturating_sub(packet_seq),
            });
        }
    }
}

#[derive(Debug)]
struct PlayerSession {
    entity_id: EntityId,
    last_input_seq: u64,
    actions: ActionReceiver,
    idle_ticks: u32,
    lateness: ActionLateness,
    metrics: InputMetrics,
    reported_metrics: InputMetrics,
}

#[derive(Debug, Default, Resource)]
struct PendingInputs(BTreeMap<EntityId, PlayerInput>);

#[derive(Debug, Clone, Copy, PartialEq)]
struct PendingAction {
    entity_id: EntityId,
    action: Action,
    rewind_tick: u64,
}

/// Actions are applied on arrival in the next simulation step. This is temporary
/// until scheduled action application is designed.
#[derive(Debug, Default, Resource)]
struct PendingActions(Vec<PendingAction>);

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
    app.add_systems(Update, (log_transport_errors, log_input_metrics));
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
                        lateness: ActionLateness::default(),
                        metrics: InputMetrics::default(),
                        reported_metrics: InputMetrics::default(),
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
                if let Some(mut session) = lobby.players.remove(client_id) {
                    emit_session_metrics(*client_id, &mut session);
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
            session,
            &world,
            messages,
            &mut pending.0,
            &mut pending_actions.0,
        );
    }
}

fn ingest_player_inputs<M>(
    session: &mut PlayerSession,
    world: &sim::World,
    messages: impl IntoIterator<Item = M>,
    pending: &mut BTreeMap<EntityId, PlayerInput>,
    pending_actions: &mut Vec<PendingAction>,
) where
    M: AsRef<[u8]>,
{
    session.idle_ticks = session.idle_ticks.saturating_add(1);
    let mut decoded_messages = 0;
    let mut remaining_actions = MAX_ACTIONS_PER_TICK;
    for bytes in messages {
        if decoded_messages >= MAX_INPUT_MESSAGES_PER_TICK {
            session.metrics.messages_over_tick_cap =
                session.metrics.messages_over_tick_cap.saturating_add(1);
            continue;
        }
        decoded_messages += 1;
        let bytes = bytes.as_ref();
        if bytes.len() > MAX_INPUT_BYTES {
            session.metrics.oversized_messages =
                session.metrics.oversized_messages.saturating_add(1);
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
            Err(_) => {
                session.metrics.decode_failures = session.metrics.decode_failures.saturating_add(1);
            }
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
    pending_actions: &mut Vec<PendingAction>,
) {
    let ClientMessage::Input {
        seq,
        input,
        actions,
    } = message;
    if actions.len() > MAX_PENDING_ACTIONS {
        session.metrics.validation_rejections =
            session.metrics.validation_rejections.saturating_add(1);
        return;
    }
    if validate_input_packet(
        seq,
        session.last_input_seq,
        session.idle_ticks,
        world_tick,
        &actions,
    )
    .is_err()
    {
        session.metrics.validation_rejections =
            session.metrics.validation_rejections.saturating_add(1);
        return;
    }

    let newest_seq = session.last_input_seq.max(seq);
    let (accepted, expired) = session
        .actions
        .accept(&actions, newest_seq, *remaining_actions);
    session
        .lateness
        .observe_packet(world_tick, seq, &accepted, seq > session.last_input_seq);
    *remaining_actions = remaining_actions.saturating_sub(accepted.len());
    if expired > 0 {
        session.metrics.expired_actions = session
            .metrics
            .expired_actions
            .saturating_add(u64::try_from(expired).unwrap_or(u64::MAX));
    }
    let earliest_rewind_tick = world_tick.saturating_sub(MAX_REWIND_TICKS);
    for action in accepted {
        let rewind_tick = action.view_tick.max(earliest_rewind_tick);
        if rewind_tick != action.view_tick {
            session.metrics.rewind_clamps = session.metrics.rewind_clamps.saturating_add(1);
        }
        pending_actions.push(PendingAction {
            entity_id: session.entity_id,
            action,
            rewind_tick,
        });
    }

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
    actions
        .0
        .sort_by_key(|pending_action| pending_action.entity_id);
    for PendingAction {
        entity_id,
        action,
        rewind_tick,
    } in actions.0.drain(..)
    {
        debug!(
            "Action entity={} id={} slot={} apply_tick={} rewind_tick={} apply_rewind_delta={}",
            entity_id.0,
            action.id,
            action.slot,
            apply_tick,
            rewind_tick,
            apply_tick.saturating_sub(rewind_tick)
        );
    }
}

fn send_snapshots(mut server: ResMut<RenetServer>, world: Res<Simulation>, lobby: Res<Lobby>) {
    if !world.tick.is_multiple_of(SNAPSHOT_TICK_INTERVAL) {
        return;
    }

    let players: Vec<PlayerSnapshot> = world
        .players
        .iter()
        .map(|(&id, player)| PlayerSnapshot {
            id,
            position: player.position,
        })
        .collect();
    for chunk in players.chunks(MAX_SNAPSHOT_PLAYERS) {
        let snapshot = ServerMessage::Snapshot {
            server_tick: world.tick,
            players: chunk.to_vec(),
        };
        server.broadcast_message(
            ServerChannel::Snapshot,
            protocol::encode(&snapshot).unwrap(),
        );
    }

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

fn emit_session_metrics(client_id: ClientId, session: &mut PlayerSession) {
    let metrics = session.metrics;
    let lateness = session.lateness.metrics;
    info!(
        "Input metrics client={} entity={} oversized={} over_tick_cap={} decode_failures={} validation_rejections={} expired_actions={} rewind_clamps={} lateness_known={} lateness_unknown={} late_actions={} lateness_total_ticks={} lateness_max_ticks={}",
        client_id,
        session.entity_id.0,
        metrics.oversized_messages,
        metrics.messages_over_tick_cap,
        metrics.decode_failures,
        metrics.validation_rejections,
        metrics.expired_actions,
        metrics.rewind_clamps,
        lateness.known_samples,
        lateness.unknown_samples,
        lateness.late_actions,
        lateness.total_ticks,
        lateness.max_ticks,
    );
    session.reported_metrics = metrics;
    session.lateness.reported_metrics = lateness;
}

fn log_input_metrics(time: Res<Time>, mut lobby: ResMut<Lobby>, mut elapsed: Local<f32>) {
    const REPORT_INTERVAL_SECS: f32 = 5.0;

    *elapsed += time.delta_secs();
    if *elapsed < REPORT_INTERVAL_SECS {
        return;
    }
    *elapsed = 0.0;

    for (&client_id, session) in &mut lobby.players {
        if session.metrics == session.reported_metrics
            && session.lateness.metrics == session.lateness.reported_metrics
        {
            continue;
        }
        emit_session_metrics(client_id, session);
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
            lateness: ActionLateness::default(),
            metrics: InputMetrics::default(),
            reported_metrics: InputMetrics::default(),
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
    ) -> (BTreeMap<EntityId, PlayerInput>, Vec<PendingAction>) {
        let mut pending = BTreeMap::new();
        let mut pending_actions = Vec::new();
        ingest_player_inputs(session, world, messages, &mut pending, &mut pending_actions);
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
            lateness: ActionLateness::default(),
            metrics: InputMetrics::default(),
            reported_metrics: InputMetrics::default(),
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
        assert_eq!(session.metrics.validation_rejections, 1);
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
        assert_eq!(
            pending_actions,
            vec![PendingAction {
                entity_id: EntityId(1),
                action: action(2, 101),
                rewind_tick: 101 - MAX_REWIND_TICKS,
            }]
        );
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
        assert_eq!(
            session.metrics,
            InputMetrics {
                messages_over_tick_cap: 1,
                ..InputMetrics::default()
            }
        );
    }

    #[test]
    fn next_normal_message_is_accepted_after_the_message_cap() {
        let total_messages = MAX_INPUT_MESSAGES_PER_TICK + 1;
        let messages = (1..=total_messages)
            .map(|seq| encoded_input(u64::try_from(seq).unwrap(), PlayerInput::default()))
            .collect();
        let mut session = session();
        let world = test_world();
        run_ingest(&mut session, &world, messages);
        assert_eq!(
            session.last_input_seq,
            u64::try_from(MAX_INPUT_MESSAGES_PER_TICK).unwrap()
        );

        let expected = PlayerInput {
            buttons: sim::button::UP,
            yaw: 65,
        };
        let (pending, _) = run_ingest(&mut session, &world, vec![encoded_input(65, expected)]);

        assert_eq!(session.last_input_seq, 65);
        assert_eq!(pending.get(&EntityId(1)), Some(&expected));
        assert_eq!(session.metrics.messages_over_tick_cap, 1);
    }

    #[test]
    fn action_discarded_by_message_cap_arrives_through_next_ticks_resend() {
        let mut messages: Vec<Vec<u8>> = (1..=MAX_INPUT_MESSAGES_PER_TICK)
            .map(|seq| encoded_input(u64::try_from(seq).unwrap(), PlayerInput::default()))
            .collect();
        let capped_action = input(65, vec![action(1, 65)]);
        messages.push(encoded(capped_action.clone()));
        let mut session = session();
        let world = test_world();

        let (_, pending_actions) = run_ingest(&mut session, &world, messages);

        assert!(pending_actions.is_empty());
        assert_eq!(session.last_input_seq, 64);
        assert_eq!(session.metrics.messages_over_tick_cap, 1);

        let (_, pending_actions) = run_ingest(&mut session, &world, vec![encoded(capped_action)]);

        assert_eq!(session.last_input_seq, 65);
        assert_eq!(session.actions.last_id(), 1);
        assert_eq!(pending_actions.len(), 1);
        assert_eq!(pending_actions[0].action, action(1, 65));
        assert_eq!(session.metrics.messages_over_tick_cap, 1);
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
        assert_eq!(
            session.metrics,
            InputMetrics {
                oversized_messages: 1,
                ..InputMetrics::default()
            }
        );

        let expected = PlayerInput {
            buttons: sim::button::UP,
            yaw: 10,
        };
        let (pending, _) = run_ingest(&mut session, &world, vec![encoded_input(1, expected)]);
        assert_eq!(session.last_input_seq, 1);
        assert_eq!(pending.get(&EntityId(1)), Some(&expected));
    }

    #[test]
    fn decode_failures_increment_only_their_own_counter() {
        let mut session = session();
        let world = test_world();

        let (pending, pending_actions) = run_ingest(&mut session, &world, vec![vec![0x80]]);

        assert!(pending.is_empty());
        assert!(pending_actions.is_empty());
        assert_eq!(
            session.metrics,
            InputMetrics {
                decode_failures: 1,
                ..InputMetrics::default()
            }
        );
    }

    #[test]
    fn excessive_action_count_is_a_validation_rejection() {
        let mut session = session();
        let world = test_world();
        let message = input(1, vec![action(1, 1); MAX_PENDING_ACTIONS + 1]);

        let (pending, pending_actions) = run_ingest(&mut session, &world, vec![encoded(message)]);

        assert!(pending.is_empty());
        assert!(pending_actions.is_empty());
        assert_eq!(
            session.metrics,
            InputMetrics {
                validation_rejections: 1,
                ..InputMetrics::default()
            }
        );
    }

    #[test]
    fn expired_actions_increment_only_their_own_counter() {
        let mut session = session();
        let world = test_world();
        let message = input(1 + protocol::MAX_ACTION_RETRY_TICKS + 1, vec![action(1, 1)]);

        let (_, pending_actions) = run_ingest(&mut session, &world, vec![encoded(message)]);

        assert!(pending_actions.is_empty());
        assert_eq!(
            session.metrics,
            InputMetrics {
                expired_actions: 1,
                ..InputMetrics::default()
            }
        );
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
        assert_eq!(
            session.metrics,
            InputMetrics {
                validation_rejections: 4,
                ..InputMetrics::default()
            }
        );
        assert!(pending.is_empty());
        assert!(pending_actions.is_empty());

        let (_, pending_actions) = run_ingest(
            &mut session,
            &world,
            vec![encoded(input(1, vec![action(1, 1)]))],
        );
        assert_eq!(session.last_input_seq, 1);
        assert_eq!(session.actions.last_id(), 1);
        assert_eq!(
            pending_actions,
            vec![PendingAction {
                entity_id: EntityId(1),
                action: action(1, 1),
                rewind_tick: 100 - MAX_REWIND_TICKS,
            }]
        );
    }

    #[test]
    fn rewind_tick_is_bounded_and_duplicate_resends_do_not_recount_clamps() {
        let mut session = session();
        let world = test_world();
        let mut ancient = action(1, 1);
        ancient.view_tick = 0;
        let mut boundary = action(2, 2);
        boundary.view_tick = 100 - MAX_REWIND_TICKS;
        let mut in_range = action(3, 3);
        in_range.view_tick = 80;
        let packet = encoded(input(3, vec![ancient, boundary, in_range]));

        let (_, pending_actions) = run_ingest(&mut session, &world, vec![packet.clone()]);

        let rewind_ticks: Vec<u64> = pending_actions
            .iter()
            .map(|pending_action| pending_action.rewind_tick)
            .collect();
        assert_eq!(
            rewind_ticks,
            [100 - MAX_REWIND_TICKS, 100 - MAX_REWIND_TICKS, 80]
        );
        assert_eq!(
            session.metrics,
            InputMetrics {
                rewind_clamps: 1,
                ..InputMetrics::default()
            }
        );

        let (_, resent) = run_ingest(&mut session, &world, vec![packet]);
        assert!(resent.is_empty());
        assert_eq!(
            session.metrics,
            InputMetrics {
                rewind_clamps: 1,
                ..InputMetrics::default()
            }
        );
    }

    #[test]
    fn early_session_rewind_does_not_underflow() {
        let mut session = session();
        let mut world = test_world();
        world.tick = MAX_REWIND_TICKS - 1;

        let (_, pending_actions) = run_ingest(
            &mut session,
            &world,
            vec![encoded(input(1, vec![action(1, 1)]))],
        );

        assert_eq!(pending_actions[0].rewind_tick, 0);
        assert_eq!(session.metrics, InputMetrics::default());
    }

    #[test]
    fn steady_action_lateness_is_zero_after_an_unknown_first_sample() {
        let mut lateness = ActionLateness::default();

        lateness.observe_packet(100, 100, &[action(1, 100)], true);
        lateness.observe_packet(101, 101, &[action(2, 101)], true);

        assert_eq!(
            lateness.metrics,
            LatenessMetrics {
                known_samples: 1,
                unknown_samples: 1,
                ..LatenessMetrics::default()
            }
        );
    }

    #[test]
    fn delayed_packet_does_not_become_its_own_lateness_baseline() {
        let mut session = session();
        let mut world = test_world();
        world.tick = 10;
        run_ingest(
            &mut session,
            &world,
            vec![encoded_input(10, PlayerInput::default())],
        );

        world.tick = 100;
        let (_, pending_actions) = run_ingest(
            &mut session,
            &world,
            vec![encoded(input(20, vec![action(1, 20)]))],
        );

        assert_eq!(pending_actions.len(), 1);
        assert_eq!(
            session.lateness.metrics,
            LatenessMetrics {
                known_samples: 1,
                late_actions: 1,
                total_ticks: 80,
                max_ticks: 80,
                ..LatenessMetrics::default()
            }
        );

        world.tick = 101;
        run_ingest(
            &mut session,
            &world,
            vec![encoded(input(21, vec![action(2, 21)]))],
        );
        assert_eq!(session.lateness.metrics.total_ticks, 160);
        assert_eq!(session.lateness.metrics.known_samples, 2);
    }

    #[test]
    fn lateness_window_expires_but_reuses_the_last_baseline() {
        let mut lateness = ActionLateness::default();
        lateness.observe_packet(10, 10, &[], true);

        assert_eq!(
            lateness.baseline(10 + ACTION_LATENESS_WINDOW_TICKS - 1),
            Some(0)
        );
        // Once the only sample expires the window is empty, so the baseline is
        // reused rather than reporting the next action as unknown.
        assert_eq!(
            lateness.baseline(10 + ACTION_LATENESS_WINDOW_TICKS),
            Some(0)
        );
    }

    #[test]
    fn buffered_packets_after_a_long_gap_are_measured_against_the_last_baseline() {
        let mut lateness = ActionLateness::default();

        // Two steady packets establish an offset of zero as the baseline.
        lateness.observe_packet(10, 10, &[action(1, 10)], true);
        lateness.observe_packet(11, 11, &[action(2, 11)], true);

        // 640 ticks of silence expire the whole 128-tick window. The packets
        // buffered during the stall arrive together at a single tick.
        let arrival = 11 + 640;
        let buffered = [12, 13, 14, 15, 16];
        for (i, &seq) in buffered.iter().enumerate() {
            let id = u32::try_from(i).unwrap() + 3;
            lateness.observe_packet(arrival, seq, &[action(id, seq)], true);
        }

        let expected_total: u64 = buffered.iter().map(|&seq| arrival - seq).sum();
        assert_eq!(
            lateness.metrics,
            LatenessMetrics {
                known_samples: 6,
                unknown_samples: 1,
                late_actions: 5,
                total_ticks: expected_total,
                max_ticks: arrival - buffered[0],
            }
        );
    }

    #[test]
    fn persistent_offset_shift_after_a_hitch_becomes_the_new_baseline() {
        let mut lateness = ActionLateness::default();
        lateness.observe_packet(10, 10, &[action(1, 10)], true);
        lateness.observe_packet(20, 20, &[action(2, 20)], true);
        lateness.observe_packet(100, 30, &[action(3, 30)], true);
        assert_eq!(lateness.metrics.total_ticks, 70);

        lateness.observe_packet(150, 80, &[action(4, 80)], true);

        assert_eq!(
            lateness.metrics,
            LatenessMetrics {
                known_samples: 3,
                unknown_samples: 1,
                late_actions: 1,
                total_ticks: 70,
                max_ticks: 70,
            }
        );
    }
}
