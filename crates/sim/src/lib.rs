use std::collections::BTreeMap;

pub const SERVER_TICK_HZ: u32 = 128;
pub const PLAYER_MOVE_SPEED: f32 = 6.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Ord, PartialOrd)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct EntityId(pub u64);

#[derive(Debug, Clone)]
pub struct PlayerState {
    pub position: [f32; 3],
    pub input: PlayerInput,
}

impl Default for PlayerState {
    fn default() -> Self {
        Self {
            position: [0.0, 0.5, 0.0],
            input: PlayerInput::default(),
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct World {
    pub players: BTreeMap<EntityId, PlayerState>,
    pub tick: u64,
}

impl World {
    pub fn spawn(&mut self, id: EntityId) {
        self.players.insert(id, PlayerState::default());
    }

    pub fn remove(&mut self, id: EntityId) -> Option<PlayerState> {
        self.players.remove(&id)
    }

    /// Advances the world by one tick. A post-step tick of `N` represents the
    /// state at the end of tick `N`.
    pub fn step(&mut self, inputs: &BTreeMap<EntityId, PlayerInput>) {
        self.tick += 1;
        let dt = 1.0 / SERVER_TICK_HZ as f32;
        for (id, player) in &mut self.players {
            player.input = inputs.get(id).copied().unwrap_or(player.input);
            step_player_position(&mut player.position, player.input, dt);
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PlayerInput {
    pub buttons: u16,
    pub yaw: u16,
}

pub mod button {
    pub const UP: u16 = 1 << 0;
    pub const DOWN: u16 = 1 << 1;
    pub const LEFT: u16 = 1 << 2;
    pub const RIGHT: u16 = 1 << 3;
    pub const RUN: u16 = 1 << 4;
}

impl PlayerInput {
    pub fn move_axis(self) -> [f32; 2] {
        let x = (i8::from(self.buttons & button::RIGHT != 0)
            - i8::from(self.buttons & button::LEFT != 0)) as f32;
        let z = (i8::from(self.buttons & button::DOWN != 0)
            - i8::from(self.buttons & button::UP != 0)) as f32;
        let len_sq = x * x + z * z;
        if len_sq > 1.0 {
            let inv_len = len_sq.sqrt().recip();
            [x * inv_len, z * inv_len]
        } else {
            [x, z]
        }
    }
}

fn sin_cos(angle: f32) -> (f32, f32) {
    angle.sin_cos()
}

pub fn step_player_position(position: &mut [f32; 3], input: PlayerInput, dt: f32) {
    let [x, z] = input.move_axis();
    let speed = PLAYER_MOVE_SPEED
        * if input.buttons & button::RUN != 0 {
            2.0
        } else {
            1.0
        };
    let angle = f32::from(input.yaw) / 65536.0 * std::f32::consts::TAU;
    let (sin, cos) = sin_cos(angle);
    let world_x = x * cos + z * sin;
    let world_z = -x * sin + z * cos;
    position[0] += world_x * speed * dt;
    position[2] += world_z * speed * dt;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagonal_input_is_normalized() {
        let input = PlayerInput {
            buttons: button::UP | button::RIGHT,
            yaw: 0,
        };

        let [x, z] = input.move_axis();

        assert_eq!(x, -z);
        assert!((x * x + z * z - 1.0).abs() <= f32::EPSILON);
    }

    #[test]
    fn camera_yaw_rotates_movement() {
        let input = PlayerInput {
            buttons: button::UP,
            yaw: 0,
        };
        let mut position = [0.0, 0.5, 0.0];
        step_player_position(&mut position, input, 1.0);
        assert_eq!(position, [0.0, 0.5, -PLAYER_MOVE_SPEED]);

        let input = PlayerInput {
            yaw: 16384,
            ..input
        };
        let mut position = [0.0, 0.5, 0.0];
        step_player_position(&mut position, input, 1.0);
        assert!(position[0] < 0.0);
        assert!((position[0] + PLAYER_MOVE_SPEED).abs() <= 1e-4);
        assert!(position[2].abs() <= 1e-4);
        assert_eq!(position[1], 0.5);
    }

    #[test]
    fn replay_from_saved_state_converges_to_authoritative() {
        let id = EntityId(7);
        let mut server = World::default();
        server.spawn(id);
        let mut inputs_at = Vec::new();

        for tick in 1..=60 {
            let inputs = inputs_for_tick(id, tick);
            inputs_at.push(inputs.clone());
            server.step(&inputs);
        }

        let snapshot_tick = server.tick;
        let snapshot_position = server.players[&id].position;

        for tick in 61..=120 {
            let inputs = inputs_for_tick(id, tick);
            inputs_at.push(inputs.clone());
            server.step(&inputs);
        }

        let mut client = World::default();
        client.spawn(id);
        client.tick = snapshot_tick;
        client.players.get_mut(&id).unwrap().position = snapshot_position;

        for tick in 61..=120 {
            client.step(&inputs_at[tick as usize - 1]);
        }

        assert_eq!(client.tick, server.tick);
        assert_eq!(
            client.players[&id].position.map(f32::to_bits),
            server.players[&id].position.map(f32::to_bits)
        );
    }

    #[test]
    fn step_advances_once_and_retains_absent_input() {
        let id = EntityId(7);
        let input = PlayerInput {
            buttons: button::UP | button::RIGHT,
            yaw: 16384,
        };
        let mut world = World::default();
        world.spawn(id);
        world.step(&BTreeMap::from([(id, input)]));
        let previous_position = world.players[&id].position;

        world.step(&BTreeMap::new());

        let player = &world.players[&id];
        assert_eq!(world.tick, 2);
        assert_eq!(player.input, input);
        assert_ne!(player.position, previous_position);
    }

    fn inputs_for_tick(id: EntityId, tick: u64) -> BTreeMap<EntityId, PlayerInput> {
        let (buttons, yaw) = match tick % 4 {
            0 => (button::RIGHT, 0),
            1 => (button::UP | button::RIGHT, 16384),
            2 => (button::DOWN | button::LEFT, 32768),
            _ => (0, 49152),
        };
        BTreeMap::from([(id, PlayerInput { buttons, yaw })])
    }
}
