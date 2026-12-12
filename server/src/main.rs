use std::{
    collections::HashMap,
    net::{SocketAddr, UdpSocket},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bevy::{app::ScheduleRunnerPlugin, log::LogPlugin, prelude::*};
use bevy_renet2::{
    netcode::{
        NativeSocket, NetcodeServerPlugin, NetcodeServerTransport, NetcodeTransportError,
        ServerAuthentication, ServerSetupConfig,
    },
    prelude::{ClientId, RenetServer, RenetServerPlugin, ServerEvent},
};
use clap::Parser;
use prima_materia_shared::{
    ClientChannel, DEFAULT_MAX_CLIENTS, DEFAULT_SERVER_ADDR, PROTOCOL_ID, PlayerInput,
    PlayerSnapshot, SERVER_TICK_HZ, SNAPSHOT_HZ, ServerChannel, ServerMessage, connection_config,
    step_player_position,
};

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

#[derive(Debug, Component)]
struct NetworkPlayer {
    id: ClientId,
    position: [f32; 3],
    input: PlayerInput,
}

#[derive(Debug, Default, Resource)]
struct Lobby {
    players: HashMap<ClientId, Entity>,
    server_tick: u64,
    snapshot_accumulator: f32,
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

    app.add_systems(
        Update,
        (
            handle_client_events,
            receive_player_inputs,
            broadcast_snapshots,
            log_transport_errors,
        ),
    );
    app.add_systems(FixedUpdate, simulate_players);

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
    mut commands: Commands,
    mut server: ResMut<RenetServer>,
    mut events: MessageReader<ServerEvent>,
    mut lobby: ResMut<Lobby>,
    players: Query<&NetworkPlayer>,
) {
    for event in events.read() {
        match event {
            ServerEvent::ClientConnected { client_id } => {
                info!("Player {} connected", client_id);
                let position = [0.0, 0.5, 0.0];
                let entity = commands
                    .spawn(NetworkPlayer {
                        id: *client_id,
                        position,
                        input: PlayerInput::default(),
                    })
                    .id();

                for other in players.iter() {
                    let msg = ServerMessage::PlayerJoined(PlayerSnapshot {
                        id: other.id,
                        position: other.position,
                    });
                    server.send_message(
                        *client_id,
                        ServerChannel::Events,
                        bincode::serialize(&msg).unwrap(),
                    );
                }

                lobby.players.insert(*client_id, entity);
                server.broadcast_message(
                    ServerChannel::Events,
                    bincode::serialize(&ServerMessage::PlayerJoined(PlayerSnapshot {
                        id: *client_id,
                        position,
                    }))
                    .unwrap(),
                );
            }
            ServerEvent::ClientDisconnected { client_id, reason } => {
                info!("Player {} disconnected: {}", client_id, reason);
                if let Some(entity) = lobby.players.remove(client_id) {
                    commands.entity(entity).despawn();
                }
                server.broadcast_message(
                    ServerChannel::Events,
                    bincode::serialize(&ServerMessage::PlayerLeft { id: *client_id }).unwrap(),
                );
            }
        }
    }
}

fn receive_player_inputs(
    mut server: ResMut<RenetServer>,
    lobby: Res<Lobby>,
    mut players: Query<&mut NetworkPlayer>,
) {
    for (&client_id, &entity) in &lobby.players {
        while let Some(bytes) = server.receive_message(client_id, ClientChannel::Input) {
            match bincode::deserialize::<prima_materia_shared::ClientMessage>(&bytes) {
                Ok(prima_materia_shared::ClientMessage::Input(input)) => {
                    if let Ok(mut player) = players.get_mut(entity) {
                        player.input = input;
                    }
                }
                Err(err) => warn!("Invalid input from player {}: {}", client_id, err),
            }
        }
    }
}

fn simulate_players(
    time: Res<Time<Fixed>>,
    mut lobby: ResMut<Lobby>,
    mut players: Query<&mut NetworkPlayer>,
) {
    lobby.server_tick += 1;
    let dt = time.delta_secs();
    for mut player in &mut players {
        let input = player.input;
        step_player_position(&mut player.position, input, dt);
    }
}

fn broadcast_snapshots(
    time: Res<Time>,
    mut server: ResMut<RenetServer>,
    mut lobby: ResMut<Lobby>,
    players: Query<&NetworkPlayer>,
) {
    lobby.snapshot_accumulator += time.delta_secs();
    let interval = 1.0 / SNAPSHOT_HZ as f32;
    if lobby.snapshot_accumulator < interval {
        return;
    }
    lobby.snapshot_accumulator %= interval;

    let snapshot = ServerMessage::Snapshot {
        server_tick: lobby.server_tick,
        players: players
            .iter()
            .map(|player| PlayerSnapshot {
                id: player.id,
                position: player.position,
            })
            .collect(),
    };
    server.broadcast_message(
        ServerChannel::Snapshot,
        bincode::serialize(&snapshot).unwrap(),
    );
}

fn log_transport_errors(mut errors: MessageReader<NetcodeTransportError>) {
    for error in errors.read() {
        error!("Netcode transport error: {}", error);
    }
}
