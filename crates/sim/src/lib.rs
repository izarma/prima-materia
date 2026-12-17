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

// Maybe better to do send this over the network via bitmasks
#[derive(Debug, Default, Clone, Copy)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PlayerInput {
    pub up: bool,
    pub down: bool,
    pub left: bool,
    pub right: bool,
    pub run: bool,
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
    let speed = PLAYER_MOVE_SPEED * if input.run { 2.0 } else { 1.0 };
    position[0] += x * speed * dt;
    position[2] += z * speed * dt;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagonal_input_is_normalized() {
        let input = PlayerInput {
            up: true,
            right: true,
            ..PlayerInput::default()
        };

        let [x, z] = input.move_axis();

        assert_eq!(x, -z);
        assert!((x * x + z * z - 1.0).abs() <= f32::EPSILON);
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
            up: true,
            right: true,
            ..PlayerInput::default()
        };
        let mut world = World::default();
        world.spawn(id);
        world.step(&BTreeMap::from([(id, input)]));
        let previous_position = world.players[&id].position;

        world.step(&BTreeMap::new());

        let player = &world.players[&id];
        assert_eq!(world.tick, 2);
        assert_eq!(player.input.move_axis(), input.move_axis());
        assert_ne!(player.position, previous_position);
    }

    fn inputs_for_tick(id: EntityId, tick: u64) -> BTreeMap<EntityId, PlayerInput> {
        let input = match tick % 4 {
            0 => PlayerInput {
                right: true,
                ..PlayerInput::default()
            },
            1 => PlayerInput {
                up: true,
                right: true,
                ..PlayerInput::default()
            },
            2 => PlayerInput {
                down: true,
                left: true,
                ..PlayerInput::default()
            },
            _ => PlayerInput::default(),
        };
        BTreeMap::from([(id, input)])
    }
}
