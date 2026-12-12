use std::{
    collections::HashMap,
    net::{SocketAddr, UdpSocket},
    time::{SystemTime, UNIX_EPOCH},
};

use bevy::prelude::*;
use bevy_renet2::{
    netcode::{
        ClientAuthentication, NativeSocket, NetcodeClientPlugin, NetcodeClientTransport,
        NetcodeTransportError,
    },
    prelude::{ClientId, RenetClient, RenetClientPlugin, client_connected},
};
use clap::Parser;
use prima_materia_shared::{
    ClientChannel, ClientMessage, DEFAULT_SERVER_ADDR, PROTOCOL_ID, PlayerInput, PlayerSnapshot,
    ServerChannel, ServerMessage, connection_config,
};

#[derive(Debug, Parser)]
#[command(about = "Prima Materia game client")]
struct Cli {
    #[arg(long, default_value = DEFAULT_SERVER_ADDR)]
    server: SocketAddr,
    #[arg(long)]
    id: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
enum ClientError {
    #[error("failed to bind client UDP socket: {0}")]
    Bind(#[from] std::io::Error),
    #[error("failed to initialize netcode client transport: {0}")]
    Transport(#[from] bevy_renet2::netcode::NetcodeError),
}

#[derive(Debug, Component)]
struct PlayerView {
    target_position: Vec3,
}

#[derive(Debug, Default, Resource)]
struct PlayerMap(HashMap<ClientId, Entity>);

#[derive(Debug, Default, Resource)]
struct LocalInput(PlayerInput);

fn main() -> Result<(), ClientError> {
    let cli = Cli::parse();
    let (client, transport) = create_client_transport(cli.server, cli.id)?;

    let mut app = App::new();
    app.add_plugins(DefaultPlugins);
    app.add_plugins((RenetClientPlugin, NetcodeClientPlugin));

    app.insert_resource(client);
    app.insert_resource(transport);
    app.init_resource::<PlayerMap>();
    app.init_resource::<LocalInput>();

    app.add_systems(Startup, setup_scene);
    app.add_systems(Update, gather_input);
    app.add_systems(
        Update,
        (send_input, receive_server_messages).run_if(client_connected),
    );
    app.add_systems(Update, (interpolate_players, log_transport_errors));

    app.run();
    Ok(())
}

fn create_client_transport(
    server_addr: SocketAddr,
    client_id: Option<u64>,
) -> Result<(RenetClient, NetcodeClientTransport), ClientError> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    let current_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before UNIX epoch");
    let client_id = client_id.unwrap_or(current_time.as_millis() as u64);

    let authentication = ClientAuthentication::Unsecure {
        client_id,
        protocol_id: PROTOCOL_ID,
        socket_id: 0,
        server_addr,
        user_data: None,
    };

    let transport =
        NetcodeClientTransport::new(current_time, authentication, NativeSocket::new(socket)?)?;
    let client = RenetClient::new(connection_config(), transport.is_reliable());
    Ok((client, transport))
}

fn setup_scene(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    commands.spawn((
        Mesh3d(meshes.add(Plane3d::default().mesh().size(40.0, 40.0))),
        MeshMaterial3d(materials.add(Color::srgb(0.25, 0.4, 0.3))),
    ));
    commands.spawn((
        DirectionalLight {
            illuminance: 10_000.0,
            shadow_maps_enabled: true,
            ..default()
        },
        Transform::from_rotation(Quat::from_euler(EulerRot::XYZ, -0.8, 0.5, 0.0)),
    ));
    commands.spawn((
        Camera3d::default(),
        Transform::from_xyz(0.0, 16.0, 18.0).looking_at(Vec3::ZERO, Vec3::Y),
    ));
}

fn gather_input(keys: Res<ButtonInput<KeyCode>>, mut input: ResMut<LocalInput>) {
    input.0 = PlayerInput {
        up: keys.pressed(KeyCode::KeyW) || keys.pressed(KeyCode::ArrowUp),
        down: keys.pressed(KeyCode::KeyS) || keys.pressed(KeyCode::ArrowDown),
        left: keys.pressed(KeyCode::KeyA) || keys.pressed(KeyCode::ArrowLeft),
        right: keys.pressed(KeyCode::KeyD) || keys.pressed(KeyCode::ArrowRight),
    };
}

fn send_input(input: Res<LocalInput>, mut client: ResMut<RenetClient>) {
    if !input.is_changed() {
        return;
    }
    let message = ClientMessage::Input(input.0);
    client.send_message(
        ClientChannel::Input,
        bincode::serialize(&message).unwrap(),
    );
}

fn receive_server_messages(
    mut commands: Commands,
    mut client: ResMut<RenetClient>,
    mut player_map: ResMut<PlayerMap>,
    mut player_views: Query<&mut PlayerView>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    while let Some(bytes) = client.receive_message(ServerChannel::Events) {
        match bincode::deserialize::<ServerMessage>(&bytes) {
            Ok(ServerMessage::PlayerJoined(snapshot)) => {
                spawn_player_view(&mut commands, &mut player_map, &mut meshes, &mut materials, snapshot);
            }
            Ok(ServerMessage::PlayerLeft { id }) => {
                if let Some(entity) = player_map.0.remove(&id) {
                    info!("Player {} left", id);
                    commands.entity(entity).despawn();
                }
            }
            Ok(_) => {}
            Err(err) => warn!("Invalid server event: {}", err),
        }
    }

    while let Some(bytes) = client.receive_message(ServerChannel::Snapshot) {
        let Ok(ServerMessage::Snapshot { players, .. }) = bincode::deserialize::<ServerMessage>(&bytes) else {
            continue;
        };
        for snapshot in players {
            if let Some(&entity) = player_map.0.get(&snapshot.id)
                && let Ok(mut view) = player_views.get_mut(entity)
            {
                view.target_position = Vec3::from_array(snapshot.position);
            }
        }
    }
}

fn spawn_player_view(
    commands: &mut Commands,
    player_map: &mut PlayerMap,
    meshes: &mut Assets<Mesh>,
    materials: &mut Assets<StandardMaterial>,
    snapshot: PlayerSnapshot,
) {
    let position = Vec3::from_array(snapshot.position);
    let color = if snapshot.id % 2 == 0 {
        Color::srgb(0.8, 0.65, 0.4)
    } else {
        Color::srgb(0.4, 0.65, 0.9)
    };
    let entity = commands
        .spawn((
            Mesh3d(meshes.add(Capsule3d::new(0.5, 1.0))),
            MeshMaterial3d(materials.add(color)),
            Transform::from_translation(position),
            PlayerView {
                target_position: position,
            },
        ))
        .id();
    info!("Player {} joined", snapshot.id);
    player_map.0.insert(snapshot.id, entity);
}

fn interpolate_players(time: Res<Time>, mut players: Query<(&PlayerView, &mut Transform)>) {
    let alpha = (12.0 * time.delta_secs()).min(1.0);
    for (view, mut transform) in &mut players {
        transform.translation = transform.translation.lerp(view.target_position, alpha);
    }
}

fn log_transport_errors(mut errors: MessageReader<NetcodeTransportError>) {
    for error in errors.read() {
        error!("Netcode transport error: {}", error);
    }
}
