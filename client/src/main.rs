//! Input is sampled once per rendered frame in `PreUpdate`, then sent from
//! `FixedUpdate` at 128 Hz. At 60 FPS, about two messages per frame carry identical
//! movement; Renet may aggregate them into one UDP packet.

use std::{
    collections::{BTreeMap, HashMap},
    net::{SocketAddr, UdpSocket},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(debug_assertions)]
use bevy::ecs::schedule::{LogLevel, ScheduleBuildSettings};
use bevy::{
    input::{InputSystems, mouse::MouseMotion},
    prelude::*,
    window::{ExitSystems, PrimaryWindow},
};
use bevy_renet2::{
    netcode::{
        ClientAuthentication, NativeSocket, NetcodeClientPlugin, NetcodeClientTransport,
        NetcodeTransportError,
    },
    prelude::{RenetClient, RenetClientPlugin, RenetReceive, client_connected},
};
use clap::Parser;
use protocol::{
    ActionSender, ClientChannel, ClientMessage, DEFAULT_SERVER_ADDR, DODGE_ACTION_SLOT, Look,
    PROTOCOL_ID, PlayerSnapshot, SNAPSHOT_TICK_INTERVAL, ServerChannel, ServerMessage,
    connection_config,
};
use sim::{EntityId, PlayerInput, SERVER_TICK_HZ, button};

const INTERPOLATION_DELAY_TICKS: u64 = 2 * SNAPSHOT_TICK_INTERVAL;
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
    next_seq: u64,
}

const SHIFT_RUN_HOLD_THRESHOLD: Duration = Duration::from_millis(150);

#[derive(Debug, Default, Resource)]
struct ShiftControl {
    held: bool,
    held_for: Duration,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ShiftUpdate {
    dodge: bool,
    running: bool,
}

impl ShiftControl {
    fn update(
        &mut self,
        left_down: bool,
        right_down: bool,
        just_pressed: bool,
        delta: Duration,
    ) -> ShiftUpdate {
        let dodge = just_pressed && !self.held;

        if !left_down && !right_down {
            *self = Self::default();
            return ShiftUpdate {
                dodge,
                running: false,
            };
        }

        if dodge {
            self.held = true;
            self.held_for = Duration::ZERO;
        } else {
            self.held_for = self.held_for.saturating_add(delta);
        }

        ShiftUpdate {
            dodge,
            running: self.held_for > SHIFT_RUN_HOLD_THRESHOLD,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct LatchedAction {
    view_tick: u64,
    slot: u8,
    aim: Option<Look>,
}

#[derive(Debug, Default, Resource)]
struct ClientActions {
    sender: ActionSender,
    latched: Vec<LatchedAction>,
}

#[derive(Debug, Clone, Copy)]
struct ActionBinding {
    key: KeyCode,
    slot: u8,
    aimed: bool,
}

const ACTION_KEYMAP: [ActionBinding; 6] = [
    ActionBinding {
        key: KeyCode::Space,
        slot: 1,
        aimed: false,
    },
    ActionBinding {
        key: KeyCode::KeyF,
        slot: 2,
        aimed: false,
    },
    ActionBinding {
        key: KeyCode::Digit1,
        slot: 3,
        aimed: true,
    },
    ActionBinding {
        key: KeyCode::Digit2,
        slot: 4,
        aimed: true,
    },
    ActionBinding {
        key: KeyCode::Digit3,
        slot: 5,
        aimed: true,
    },
    ActionBinding {
        key: KeyCode::Tab,
        slot: 6,
        aimed: false,
    },
];

const CAMERA_DISTANCE: f32 = 24.0;
const MOUSE_LOOK_SENSITIVITY: f32 = 0.002;

#[derive(Debug, Resource)]
struct CameraState {
    yaw: f32,
    pitch: f32,
}

impl Default for CameraState {
    fn default() -> Self {
        Self {
            yaw: 0.0,
            pitch: -0.73,
        }
    }
}

impl CameraState {
    fn apply_mouse_delta(&mut self, delta: Vec2) {
        self.yaw = (self.yaw - delta.x * MOUSE_LOOK_SENSITIVITY).rem_euclid(std::f32::consts::TAU);
        self.pitch = (self.pitch - delta.y * MOUSE_LOOK_SENSITIVITY)
            .clamp(-std::f32::consts::FRAC_PI_2, std::f32::consts::FRAC_PI_2);
    }

    fn look(&self) -> Look {
        Look {
            yaw: quantize_yaw(self.yaw),
            pitch: quantize_pitch(self.pitch),
        }
    }

    fn rotation(&self) -> Quat {
        Quat::from_euler(EulerRot::YXZ, self.yaw, self.pitch, 0.0)
    }
}

fn camera_transform(target: Vec3, state: &CameraState) -> Transform {
    let rotation = state.rotation();
    Transform::from_translation(target + rotation * Vec3::Z * CAMERA_DISTANCE)
        .with_rotation(rotation)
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
    app.init_resource::<ShiftControl>();
    app.init_resource::<CameraState>();
    app.init_resource::<ClientActions>();

    app.add_systems(Startup, setup_scene);
    app.add_systems(
        PreUpdate,
        (
            receive_server_messages.after(RenetReceive),
            update_mouse_look.after(InputSystems),
            gather_input.after(InputSystems),
        )
            .chain()
            .run_if(client_connected),
    );
    app.add_systems(FixedUpdate, send_input.run_if(client_connected));
    app.add_systems(
        Update,
        (
            interpolate_players,
            follow_local_player.after(interpolate_players),
            update_network_title.run_if(client_connected),
            log_transport_errors,
        ),
    );

    app.ignore_ambiguity(Last, NetcodeClientPlugin::disconnect_on_exit, ExitSystems); // need to actually order these instead of ignoring
    #[cfg(debug_assertions)]
    app.configure_schedules(ScheduleBuildSettings {
        ambiguity_detection: LogLevel::Error,
        ..default()
    });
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
        camera_transform(Vec3::ZERO, &CameraState::default()),
    ));
}

fn update_mouse_look(mut mouse_motion: MessageReader<MouseMotion>, mut state: ResMut<CameraState>) {
    let delta = mouse_motion
        .read()
        .fold(Vec2::ZERO, |total, motion| total + motion.delta);
    state.apply_mouse_delta(delta);
}

fn follow_local_player(
    state: Res<CameraState>,
    buffer: Res<SnapshotBuffer>,
    player_map: Res<PlayerMap>,
    players: Query<&Transform, With<PlayerView>>,
    mut cameras: Query<&mut Transform, (With<Camera3d>, Without<PlayerView>)>,
) {
    let Some(local_id) = buffer.local_id else {
        return;
    };
    let Some(&player_entity) = player_map.0.get(&local_id) else {
        return;
    };
    let Ok(player) = players.get(player_entity) else {
        return;
    };
    let Ok(mut camera) = cameras.single_mut() else {
        return;
    };

    *camera = camera_transform(player.translation, &state);
}

fn quantize_yaw(rad: f32) -> u16 {
    ((rad.rem_euclid(std::f32::consts::TAU) / std::f32::consts::TAU * 65536.0).round() as u32)
        as u16
}

fn quantize_pitch(pitch: f32) -> i16 {
    (pitch.to_degrees().clamp(-90.0, 90.0) / 90.0 * 32767.0).round() as i16
}

fn gather_input(
    time: Res<Time>,
    keys: Res<ButtonInput<KeyCode>>,
    camera: Res<CameraState>,
    buffer: Res<SnapshotBuffer>,
    mut input: ResMut<LocalInput>,
    mut shift: ResMut<ShiftControl>,
    mut actions: ResMut<ClientActions>,
) {
    let shift = shift.update(
        keys.pressed(KeyCode::ShiftLeft),
        keys.pressed(KeyCode::ShiftRight),
        keys.just_pressed(KeyCode::ShiftLeft) || keys.just_pressed(KeyCode::ShiftRight),
        time.delta(),
    );
    apply_frame_input(
        &keys,
        buffer.render_tick.unwrap_or(0.0) as u64,
        camera.look(),
        shift,
        &mut input,
        &mut actions,
    );
}

fn apply_frame_input(
    keys: &ButtonInput<KeyCode>,
    view_tick: u64,
    look: Look,
    shift: ShiftUpdate,
    input: &mut LocalInput,
    actions: &mut ClientActions,
) {
    let mut buttons = 0;
    if keys.pressed(KeyCode::KeyW) || keys.pressed(KeyCode::ArrowUp) {
        buttons |= button::UP;
    }
    if keys.pressed(KeyCode::KeyS) || keys.pressed(KeyCode::ArrowDown) {
        buttons |= button::DOWN;
    }
    if keys.pressed(KeyCode::KeyA) || keys.pressed(KeyCode::ArrowLeft) {
        buttons |= button::LEFT;
    }
    if keys.pressed(KeyCode::KeyD) || keys.pressed(KeyCode::ArrowRight) {
        buttons |= button::RIGHT;
    }
    if shift.running {
        buttons |= button::RUN;
    }

    input.state = PlayerInput {
        buttons,
        yaw: look.yaw,
    };

    if shift.dodge {
        actions.latched.push(LatchedAction {
            view_tick,
            slot: DODGE_ACTION_SLOT,
            aim: None,
        });
    }
    for binding in &ACTION_KEYMAP {
        if keys.just_pressed(binding.key) {
            actions.latched.push(LatchedAction {
                view_tick,
                slot: binding.slot,
                aim: binding.aimed.then_some(look),
            });
        }
    }
}

fn send_input(
    mut input: ResMut<LocalInput>,
    mut actions: ResMut<ClientActions>,
    mut client: ResMut<RenetClient>,
) {
    input.next_seq += 1;
    let seq = input.next_seq;
    let ClientActions {
        sender, latched, ..
    } = &mut *actions;
    for action in latched.drain(..) {
        if !sender.push(seq, action.view_tick, action.slot, action.aim) {
            warn!(
                "Action input dropped: retry queue full or ID space exhausted (slot={})",
                action.slot
            );
        }
    }

    let message = ClientMessage::Input {
        seq,
        input: input.state,
        actions: sender.pending().iter().copied().collect(),
    };
    client.send_message(ClientChannel::Input, protocol::encode(&message).unwrap());
}

fn receive_server_messages(
    mut commands: Commands,
    mut client: ResMut<RenetClient>,
    mut player_map: ResMut<PlayerMap>,
    mut buffer: ResMut<SnapshotBuffer>,
    mut actions: ResMut<ClientActions>,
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
        match protocol::decode::<ServerMessage>(&bytes) {
            Ok(ServerMessage::Snapshot {
                server_tick,
                players,
            }) => merge_snapshot(&mut buffer, server_tick, players),
            Ok(ServerMessage::InputAck { last_action_id, .. }) => {
                actions.sender.ack(last_action_id);
            }
            Ok(_) => {}
            Err(err) => warn!("Invalid server snapshot or input ack: {}", err),
        }
    }
}

fn merge_snapshot(buffer: &mut SnapshotBuffer, server_tick: u64, players: Vec<PlayerSnapshot>) {
    buffer
        .snapshots
        .entry(server_tick)
        .or_default()
        .extend(players);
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

        if let Some(position) = interpolate_position(&buffer.snapshots, render_tick, view.id) {
            transform.translation = position;
        }
    }
}

fn interpolate_position(
    snapshots: &BTreeMap<u64, Vec<PlayerSnapshot>>,
    render_tick: f64,
    id: EntityId,
) -> Option<Vec3> {
    // A lost chunk means a player can be missing from some ticks. Search
    // backward and forward from the render tick for the nearest tick on each
    // side that still contains the player, stopping at the first match.
    let floor = render_tick as u64;
    let before = snapshots
        .range(..=floor)
        .rev()
        .find_map(|(&tick, tick_snapshots)| {
            tick_snapshots
                .iter()
                .find(|p| p.id == id)
                .map(|p| (tick, Vec3::from_array(p.position)))
        });
    let after = snapshots
        .range(floor.saturating_add(1)..)
        .find_map(|(&tick, tick_snapshots)| {
            tick_snapshots
                .iter()
                .find(|p| p.id == id)
                .map(|p| (tick, Vec3::from_array(p.position)))
        });

    match (before, after) {
        (Some((tick_a, a)), Some((tick_b, b))) => {
            let alpha = ((render_tick - tick_a as f64) / (tick_b - tick_a) as f64) as f32;
            Some(a.lerp(b, alpha))
        }
        (Some((_, a)), None) => Some(a),
        (None, Some((_, b))) => Some(b),
        (None, None) => None,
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

    fn snapshot(id: u64) -> PlayerSnapshot {
        PlayerSnapshot {
            id: EntityId(id),
            position: [id as f32, 0.5, 0.0],
        }
    }

    #[test]
    fn yaw_quantization_wraps_at_zero_and_a_full_turn() {
        assert_eq!(quantize_yaw(0.0), 0);
        assert_eq!(quantize_yaw(std::f32::consts::TAU), 0);
        assert_eq!(quantize_yaw(std::f32::consts::FRAC_PI_2), 16_384);
    }

    #[test]
    fn pitch_quantization_clamps_to_straight_up_and_down() {
        assert_eq!(quantize_pitch(std::f32::consts::FRAC_PI_2), 32_767);
        assert_eq!(quantize_pitch(-std::f32::consts::FRAC_PI_2), -32_767);
        assert_eq!(quantize_pitch(std::f32::consts::PI), 32_767);
        assert_eq!(quantize_pitch(-std::f32::consts::PI), -32_767);
    }

    #[test]
    fn mouse_motion_updates_camera_state_and_clamps_pitch() {
        let mut camera = CameraState::default();
        camera.apply_mouse_delta(Vec2::new(25.0, -10.0));

        let expected_yaw = (-25.0 * MOUSE_LOOK_SENSITIVITY).rem_euclid(std::f32::consts::TAU);
        assert!((camera.yaw - expected_yaw).abs() <= f32::EPSILON);
        assert!((camera.pitch - -0.71).abs() <= f32::EPSILON);
        assert_eq!(camera.look().yaw, quantize_yaw(expected_yaw));

        camera.apply_mouse_delta(Vec2::new(0.0, -10_000.0));
        assert_eq!(camera.pitch, std::f32::consts::FRAC_PI_2);
        camera.apply_mouse_delta(Vec2::new(0.0, 10_000.0));
        assert_eq!(camera.pitch, -std::f32::consts::FRAC_PI_2);
    }

    #[test]
    fn camera_follows_and_looks_at_the_local_player() {
        let mut app = App::new();
        app.init_resource::<CameraState>();
        app.init_resource::<SnapshotBuffer>();
        app.init_resource::<PlayerMap>();
        app.add_systems(Update, follow_local_player);

        let local_id = EntityId(7);
        app.world_mut().resource_mut::<SnapshotBuffer>().local_id = Some(local_id);
        let target = Vec3::new(12.0, 0.5, -8.0);
        let local_player = app
            .world_mut()
            .spawn((
                PlayerView { id: local_id },
                Transform::from_translation(target),
            ))
            .id();
        app.world_mut()
            .resource_mut::<PlayerMap>()
            .0
            .insert(local_id, local_player);
        app.world_mut().spawn((
            PlayerView { id: EntityId(8) },
            Transform::from_xyz(-30.0, 0.5, 20.0),
        ));
        let camera = app
            .world_mut()
            .spawn((Camera3d::default(), Transform::default()))
            .id();
        app.world_mut()
            .resource_mut::<CameraState>()
            .apply_mouse_delta(Vec2::new(75.0, -20.0));

        app.update();

        let transform = app.world().get::<Transform>(camera).unwrap();
        let forward = transform.rotation * -Vec3::Z;
        let to_target = (target - transform.translation).normalize();
        assert!(forward.distance(to_target) <= 1e-5);
        assert!((transform.translation.distance(target) - CAMERA_DISTANCE).abs() <= 1e-5);
    }

    #[test]
    fn aimed_action_uses_the_same_frames_camera_look_as_movement() {
        let mut camera = CameraState::default();
        camera.apply_mouse_delta(Vec2::new(123.0, -45.0));
        let look = camera.look();
        let mut keys = ButtonInput::default();
        keys.press(KeyCode::KeyW);
        keys.press(KeyCode::Digit1);
        let mut input = LocalInput::default();
        let mut actions = ClientActions::default();

        apply_frame_input(
            &keys,
            77,
            look,
            ShiftUpdate::default(),
            &mut input,
            &mut actions,
        );

        assert_eq!(input.state.yaw, look.yaw);
        assert_eq!(input.state.buttons, button::UP);
        assert_eq!(actions.latched.len(), 1);
        assert_eq!(actions.latched[0].view_tick, 77);
        assert_eq!(actions.latched[0].slot, 3);
        assert_eq!(actions.latched[0].aim, Some(look));
    }

    #[test]
    fn shift_tap_emits_one_dodge_without_run() {
        let mut shift = ShiftControl::default();

        assert_eq!(
            shift.update(true, false, true, Duration::ZERO),
            ShiftUpdate {
                dodge: true,
                running: false,
            }
        );
        assert_eq!(
            shift.update(false, false, false, Duration::from_millis(16)),
            ShiftUpdate::default()
        );
    }

    #[test]
    fn shift_press_and_release_within_one_frame_still_emits_a_dodge() {
        let mut shift = ShiftControl::default();

        // `pressed` is false because the key was already released, but the
        // just-pressed transition is still visible and must trigger a dodge.
        assert_eq!(
            shift.update(false, false, true, Duration::ZERO),
            ShiftUpdate {
                dodge: true,
                running: false,
            }
        );
        assert!(!shift.held);
        assert_eq!(shift.held_for, Duration::ZERO);
    }

    #[test]
    fn shift_run_starts_only_beyond_the_hold_threshold() {
        let mut shift = ShiftControl::default();
        assert!(shift.update(true, false, true, Duration::ZERO).dodge);

        let at_threshold = shift.update(true, false, false, SHIFT_RUN_HOLD_THRESHOLD);
        assert!(!at_threshold.running);
        assert!(!at_threshold.dodge);

        let beyond_threshold = shift.update(true, false, false, Duration::from_nanos(1));
        assert!(beyond_threshold.running);
        assert!(!beyond_threshold.dodge);
    }

    #[test]
    fn second_shift_press_does_not_emit_another_dodge() {
        let mut shift = ShiftControl::default();
        assert!(shift.update(true, false, true, Duration::ZERO).dodge);

        let update = shift.update(true, true, true, Duration::ZERO);

        assert_eq!(update, ShiftUpdate::default());
    }

    #[test]
    fn releasing_either_shift_preserves_the_other_key_hold() {
        let mut shift = ShiftControl::default();
        assert!(shift.update(true, true, true, Duration::ZERO).dodge);

        assert_eq!(
            shift.update(true, false, false, Duration::ZERO),
            ShiftUpdate::default()
        );
        assert!(shift.held);
        assert_eq!(
            shift.update(false, true, true, Duration::ZERO),
            ShiftUpdate::default()
        );
        assert!(shift.held);
    }

    #[test]
    fn final_shift_release_resets_the_logical_control() {
        let mut shift = ShiftControl::default();
        shift.update(true, true, true, Duration::ZERO);
        shift.update(false, true, false, SHIFT_RUN_HOLD_THRESHOLD);
        shift.update(false, true, false, Duration::from_nanos(1));
        assert!(shift.update(false, true, false, Duration::ZERO).running);

        assert_eq!(
            shift.update(false, false, false, Duration::ZERO),
            ShiftUpdate::default()
        );
        assert!(!shift.held);
        assert_eq!(shift.held_for, Duration::ZERO);
        assert!(shift.update(false, true, true, Duration::ZERO).dodge);
    }

    #[test]
    fn out_of_order_snapshot_chunks_merge_into_the_full_world() {
        let players: Vec<PlayerSnapshot> = (0..100).map(snapshot).collect();
        let mut buffer = SnapshotBuffer::default();

        merge_snapshot(&mut buffer, 120, players[50..].to_vec());
        merge_snapshot(&mut buffer, 120, players[..50].to_vec());

        let merged = &buffer.snapshots[&120];
        assert_eq!(merged.len(), 100);
        let mut ids: Vec<u64> = merged.iter().map(|player| player.id.0).collect();
        ids.sort_unstable();
        assert_eq!(ids, (0..100).collect::<Vec<_>>());
    }

    #[test]
    fn a_missing_chunk_produces_a_partial_tick_without_erasing_prior_ticks() {
        let players: Vec<PlayerSnapshot> = (0..100).map(snapshot).collect();
        let mut buffer = SnapshotBuffer::default();
        merge_snapshot(&mut buffer, 116, players.clone());

        merge_snapshot(&mut buffer, 120, players[50..].to_vec());

        assert_eq!(buffer.snapshots[&116].len(), 100);
        assert_eq!(buffer.snapshots[&120].len(), 50);
        assert!(
            buffer.snapshots[&120]
                .iter()
                .all(|player| player.id.0 >= 50)
        );
    }

    #[test]
    fn interpolation_bridges_a_missing_tick_instead_of_snapping() {
        let mut snapshots: BTreeMap<u64, Vec<PlayerSnapshot>> = BTreeMap::new();
        snapshots.insert(
            0,
            vec![PlayerSnapshot {
                id: EntityId(1),
                position: [0.0, 0.5, 0.0],
            }],
        );
        // Tick 4 is missing player 1 (its chunk was lost) but holds player 2.
        snapshots.insert(
            4,
            vec![PlayerSnapshot {
                id: EntityId(2),
                position: [100.0, 0.5, 100.0],
            }],
        );
        snapshots.insert(
            8,
            vec![PlayerSnapshot {
                id: EntityId(1),
                position: [8.0, 0.5, 0.0],
            }],
        );

        // Player 1 interpolates across the missing tick instead of pausing.
        let position = interpolate_position(&snapshots, 4.0, EntityId(1)).unwrap();
        assert!((position.x - 4.0).abs() <= f32::EPSILON);
        assert!((position.y - 0.5).abs() <= f32::EPSILON);
        assert!((position.z - 0.0).abs() <= f32::EPSILON);

        // Player 2 is only present at tick 4, so it snaps to that position.
        let other = interpolate_position(&snapshots, 4.0, EntityId(2)).unwrap();
        assert!((other.x - 100.0).abs() <= f32::EPSILON);
        assert!((other.y - 0.5).abs() <= f32::EPSILON);
        assert!((other.z - 100.0).abs() <= f32::EPSILON);

        // A player absent from every tick is not drawn.
        assert!(interpolate_position(&snapshots, 4.0, EntityId(3)).is_none());
    }
}
