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
    ClientChannel, ClientMessage, DEFAULT_MAX_CLIENTS, DEFAULT_SERVER_ADDR, PROTOCOL_ID,
    PlayerSnapshot, SNAPSHOT_TICK_INTERVAL, ServerChannel, ServerMessage, connection_config,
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
    last_input_tick: u64,
}

#[derive(Debug, Default, Resource)]
struct PendingInputs(BTreeMap<EntityId, PlayerInput>);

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
                        last_input_tick: 0,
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
) {
    for (&client_id, session) in &mut lobby.players {
        while let Some(bytes) = server.receive_message(client_id, ClientChannel::Input) {
            match protocol::decode::<ClientMessage>(&bytes) {
                Ok(ClientMessage::Input { tick, input }) => {
                    if tick > session.last_input_tick
                        && world.players.contains_key(&session.entity_id)
                    {
                        session.last_input_tick = tick;
                        pending.0.insert(session.entity_id, input);
                    }
                }
                Err(err) => warn!("Invalid input from player {}: {}", client_id, err),
            }
        }
    }
}

fn step_world(mut world: ResMut<Simulation>, mut pending: ResMut<PendingInputs>) {
    world.step(&pending.0);
    pending.0.clear();
}

fn send_snapshots(mut server: ResMut<RenetServer>, world: Res<Simulation>) {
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
}

fn log_transport_errors(mut errors: MessageReader<NetcodeTransportError>) {
    for error in errors.read() {
        error!("Netcode transport error: {}", error);
    }
}
