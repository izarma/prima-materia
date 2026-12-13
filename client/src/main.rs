use std::{
    collections::{BTreeMap, HashMap},
    net::{SocketAddr, UdpSocket},
    time::{SystemTime, UNIX_EPOCH},
};

use bevy::{input::InputSystems, prelude::*, window::PrimaryWindow};
use bevy_renet2::{
    netcode::{
        ClientAuthentication, NativeSocket, NetcodeClientPlugin, NetcodeClientTransport,
        NetcodeTransportError,
    },
    prelude::{RenetClient, RenetClientPlugin, RenetReceive, client_connected},
};
use clap::Parser;
use protocol::{
    ClientChannel, ClientMessage, DEFAULT_SERVER_ADDR, PROTOCOL_ID, PlayerSnapshot, ServerChannel,
    ServerMessage, connection_config,
};
use sim::{EntityId, PlayerInput, SERVER_TICK_HZ};

const INTERPOLATION_DELAY_TICKS: u64 = (SERVER_TICK_HZ as u64) / 10;
const MAX_SNAPSHOT_BUFFER_TICKS: u64 = SERVER_TICK_HZ as u64;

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
    id: EntityId,
}

#[derive(Debug, Default, Resource)]
struct PlayerMap(HashMap<EntityId, Entity>);

#[derive(Debug, Default, Resource)]
struct LocalInput {
    state: PlayerInput,
    next_tick: u64,
}

#[derive(Debug, Default, Resource)]
struct SnapshotBuffer {
    local_id: Option<EntityId>,
    snapshots: BTreeMap<u64, Vec<PlayerSnapshot>>,
    render_tick: Option<f64>,
}

fn main() -> Result<(), ClientError> {
    let cli = Cli::parse();
    let (client, transport) = create_client_transport(cli.server, cli.id)?;

    let mut app = App::new();
    app.add_plugins(DefaultPlugins);
    app.add_plugins((RenetClientPlugin, NetcodeClientPlugin));

    app.insert_resource(client);
    app.insert_resource(transport);
    app.insert_resource(Time::<Fixed>::from_hz(f64::from(SERVER_TICK_HZ)));
    app.init_resource::<SnapshotBuffer>();
    app.init_resource::<PlayerMap>();
    app.init_resource::<LocalInput>();

    app.add_systems(Startup, setup_scene);
    app.add_systems(
        PreUpdate,
        (
            gather_input.after(InputSystems),
            receive_server_messages.after(RenetReceive),
        )
            .run_if(client_connected),
    );
    app.add_systems(FixedUpdate, send_input.run_if(client_connected));
    app.add_systems(
        Update,
        (
            interpolate_players,
            update_network_title.run_if(client_connected),
            log_transport_errors,
        ),
    );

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
    let client_id = client_id.unwrap_or_else(random_client_id);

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

fn random_client_id() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_default();
    let pid = u64::from(std::process::id());
    let mut x = nanos ^ pid.rotate_left(32);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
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
    input.state = PlayerInput {
        up: keys.pressed(KeyCode::KeyW) || keys.pressed(KeyCode::ArrowUp),
        down: keys.pressed(KeyCode::KeyS) || keys.pressed(KeyCode::ArrowDown),
        left: keys.pressed(KeyCode::KeyA) || keys.pressed(KeyCode::ArrowLeft),
        right: keys.pressed(KeyCode::KeyD) || keys.pressed(KeyCode::ArrowRight),
    };
}

fn send_input(mut input: ResMut<LocalInput>, mut client: ResMut<RenetClient>) {
    input.next_tick += 1;
    let message = ClientMessage::Input {
        tick: input.next_tick,
        input: input.state,
    };
    client.send_message(ClientChannel::Input, protocol::encode(&message).unwrap());
}

fn receive_server_messages(
    mut commands: Commands,
    mut client: ResMut<RenetClient>,
    mut player_map: ResMut<PlayerMap>,
    mut buffer: ResMut<SnapshotBuffer>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    while let Some(bytes) = client.receive_message(ServerChannel::Events) {
        match protocol::decode::<ServerMessage>(&bytes) {
            Ok(ServerMessage::LocalPlayerAssigned { id }) => {
                buffer.local_id = Some(id);
            }
            Ok(ServerMessage::PlayerJoined(snapshot)) => {
                spawn_player_view(
                    &mut commands,
                    &mut player_map,
                    &mut meshes,
                    &mut materials,
                    snapshot,
                    buffer.local_id,
                );
            }
            Ok(ServerMessage::PlayerLeft { id }) => {
                if let Some(entity) = player_map.0.remove(&id) {
                    info!("Player {} left", id.0);
                    commands.entity(entity).despawn();
                }
            }
            Ok(_) => {}
            Err(err) => warn!("Invalid server event: {}", err),
        }
    }

    while let Some(bytes) = client.receive_message(ServerChannel::Snapshot) {
        let Ok(ServerMessage::Snapshot {
            server_tick,
            players,
            ..
        }) = protocol::decode::<ServerMessage>(&bytes)
        else {
            continue;
        };
        buffer.snapshots.insert(server_tick, players);
        if let Some((&newest_tick, _)) = buffer.snapshots.last_key_value() {
            while let Some((&oldest_tick, _)) = buffer.snapshots.first_key_value() {
                if buffer.snapshots.len() > 1
                    && newest_tick.saturating_sub(oldest_tick) > MAX_SNAPSHOT_BUFFER_TICKS
                {
                    buffer.snapshots.pop_first();
                } else {
                    break;
                }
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
    local_id: Option<EntityId>,
) {
    if player_map.0.contains_key(&snapshot.id) {
        return;
    }

    let position = Vec3::from_array(snapshot.position);
    let color = if Some(snapshot.id) == local_id {
        Color::srgb(0.4, 0.9, 0.45)
    } else if snapshot.id.0 % 2 == 0 {
        Color::srgb(0.8, 0.65, 0.4)
    } else {
        Color::srgb(0.4, 0.65, 0.9)
    };
    let entity = commands
        .spawn((
            Mesh3d(meshes.add(Capsule3d::new(0.5, 1.0))),
            MeshMaterial3d(materials.add(color)),
            Transform::from_translation(position),
            PlayerView { id: snapshot.id },
        ))
        .id();
    info!("Player {} joined", snapshot.id.0);
    player_map.0.insert(snapshot.id, entity);
}

fn advance_render_tick(
    render_tick: &mut f64,
    target_tick: f64,
    latest_tick: u64,
    delta_secs: f32,
) -> f64 {
    let dt = f64::from(delta_secs);
    *render_tick += dt * f64::from(SERVER_TICK_HZ);
    let error = target_tick - *render_tick;
    if error.abs() > f64::from(SERVER_TICK_HZ) {
        *render_tick = target_tick;
    } else {
        *render_tick += error * (dt * 5.0).min(1.0);
    }
    *render_tick = (*render_tick).min(latest_tick as f64);
    *render_tick
}

fn interpolate_players(
    time: Res<Time>,
    mut buffer: ResMut<SnapshotBuffer>,
    mut players: Query<(&PlayerView, &mut Transform)>,
) {
    let Some((&latest_tick, _)) = buffer.snapshots.last_key_value() else {
        return;
    };

    let target_tick = latest_tick.saturating_sub(INTERPOLATION_DELAY_TICKS) as f64;
    let render_tick = match &mut buffer.render_tick {
        Some(render_tick) => {
            advance_render_tick(render_tick, target_tick, latest_tick, time.delta_secs())
        }
        None => {
            buffer.render_tick = Some(target_tick);
            target_tick
        }
    };

    let before = buffer.snapshots.range(..=render_tick as u64).next_back();
    let after = buffer.snapshots.range((render_tick as u64 + 1)..).next();

    for (view, mut transform) in &mut players {
        if Some(view.id) == buffer.local_id {
            if let Some((_, snapshots)) = buffer.snapshots.last_key_value()
                && let Some(snapshot) = snapshots.iter().find(|p| p.id == view.id)
            {
                let target = Vec3::from_array(snapshot.position);
                let alpha = (12.0 * time.delta_secs()).min(1.0);
                transform.translation = transform.translation.lerp(target, alpha);
            }
            continue;
        }

        let position = match (before, after) {
            (Some((&tick_a, snapshots_a)), Some((&tick_b, snapshots_b))) => {
                let a = snapshots_a.iter().find(|p| p.id == view.id);
                let b = snapshots_b.iter().find(|p| p.id == view.id);
                match (a, b) {
                    (Some(a), Some(b)) => {
                        let alpha =
                            ((render_tick - tick_a as f64) / (tick_b - tick_a) as f64) as f32;
                        Vec3::from_array(a.position).lerp(Vec3::from_array(b.position), alpha)
                    }
                    (Some(a), None) => Vec3::from_array(a.position),
                    (None, Some(b)) => Vec3::from_array(b.position),
                    (None, None) => continue,
                }
            }
            (Some((_, snapshots)), None) | (None, Some((_, snapshots))) => {
                if let Some(snapshot) = snapshots.iter().find(|p| p.id == view.id) {
                    Vec3::from_array(snapshot.position)
                } else {
                    continue;
                }
            }
            (None, None) => continue,
        };

        transform.translation = position;
    }
}

fn update_network_title(
    time: Res<Time>,
    client: Res<RenetClient>,
    mut accumulator: Local<f32>,
    mut windows: Query<&mut Window, With<PrimaryWindow>>,
) {
    *accumulator -= time.delta_secs();
    if *accumulator > 0.0 {
        return;
    }
    *accumulator = 0.25;

    let Ok(mut window) = windows.single_mut() else {
        return;
    };
    let info = client.network_info();
    window.title = format!(
        "Prima Materia | RTT {:.1} ms | loss {:.2}% | in {:.0} B/s | out {:.0} B/s",
        info.rtt * 1000.0,
        info.packet_loss * 100.0,
        info.bytes_received_per_second,
        info.bytes_sent_per_second,
    );
}

fn log_transport_errors(mut errors: MessageReader<NetcodeTransportError>) {
    for error in errors.read() {
        error!("Netcode transport error: {}", error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_tick_recovers_after_snapshot_hitch() {
        let mut render_tick = 54.0;

        for _ in 0..30 {
            advance_render_tick(&mut render_tick, 54.0, 60, 1.0 / 60.0);
        }

        let mut rendered = render_tick;
        let mut latest_tick = 60;
        for frame in 0..120 {
            if frame % 3 == 0 {
                latest_tick += 3;
            }
            let target_tick = (latest_tick - 6) as f64;
            rendered = advance_render_tick(&mut render_tick, target_tick, latest_tick, 1.0 / 60.0);
        }

        let target_tick = (latest_tick - 6) as f64;
        assert!(rendered <= latest_tick as f64);
        assert!(render_tick <= latest_tick as f64);
        assert!((target_tick - rendered).abs() < 2.0);
    }
}
