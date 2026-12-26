//! Both Shift keys form one logical control. Its initial press emits one dodge in
//! `DODGE_ACTION_SLOT`; pressing the other Shift key while held does not emit another.
//! RUN starts only after the client's hold threshold and ends on the final release.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use sim::SERVER_TICK_HZ;

pub const DODGE_ACTION_SLOT: u8 = 0;
pub const ACTION_SLOT_COUNT: u8 = 7;
pub const MAX_SEQ_LEAD: u32 = 30 * SERVER_TICK_HZ;
pub const MAX_PENDING_ACTIONS: usize = 32;
pub const MAX_ACTIONS_PER_TICK: usize = 8;
pub const MAX_ACTION_RETRY_TICKS: u64 = 32;
pub const MAX_REWIND_TICKS: u64 = 64;
pub const STALE_INPUT_TICKS: u32 = 32;
pub const MAX_INPUT_MESSAGES_PER_TICK: usize = 64;
/// Renet2's unreliable transport limit. A maximal input is 1074 B: an 18 B
/// envelope plus 32 actions at 33 B each. Tests retain 1106 B as a conservative bound.
pub const MAX_INPUT_BYTES: usize = 1200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputRejection {
    SeqTooFarAhead,
    ActionSeqFromFuture,
    InvalidActionSlot,
    ActionViewTickFromFuture,
}

pub fn validate_input_packet(
    seq: u64,
    last_input_seq: u64,
    idle_ticks: u32,
    world_tick: u64,
    actions: &[Action],
) -> Result<(), InputRejection> {
    let max_seq = last_input_seq
        .saturating_add(u64::from(idle_ticks))
        .saturating_add(u64::from(MAX_SEQ_LEAD));
    if seq > max_seq {
        return Err(InputRejection::SeqTooFarAhead);
    }
    if actions.iter().any(|action| action.seq > seq) {
        return Err(InputRejection::ActionSeqFromFuture);
    }
    if actions
        .iter()
        .any(|action| action.slot >= ACTION_SLOT_COUNT)
    {
        return Err(InputRejection::InvalidActionSlot);
    }
    if actions.iter().any(|action| action.view_tick > world_tick) {
        return Err(InputRejection::ActionViewTickFromFuture);
    }
    Ok(())
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Look {
    pub yaw: u16,
    pub pitch: i16,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    pub id: u32,
    pub seq: u64,
    /// Rendered (interpolated) tick at press time, or 0 before the first snapshot.
    /// This is intent-capture context, not an RTT measurement.
    pub view_tick: u64,
    pub slot: u8,
    pub aim: Option<Look>,
}

#[derive(Debug, Clone)]
pub struct ActionSender {
    next_id: u32,
    pending: VecDeque<Action>,
}

impl Default for ActionSender {
    fn default() -> Self {
        Self {
            next_id: 1,
            pending: VecDeque::new(),
        }
    }
}

impl ActionSender {
    pub fn push(&mut self, seq: u64, view_tick: u64, slot: u8, aim: Option<Look>) -> bool {
        if self.pending.len() >= MAX_PENDING_ACTIONS || self.next_id == u32::MAX {
            return false;
        }

        let id = self.next_id;
        self.next_id += 1;
        self.pending.push_back(Action {
            id,
            seq,
            view_tick,
            slot,
            aim,
        });
        true
    }

    pub fn ack(&mut self, last_action_id: u32) {
        while self
            .pending
            .front()
            .is_some_and(|action| action.id <= last_action_id)
        {
            self.pending.pop_front();
        }
    }

    pub fn pending(&self) -> &VecDeque<Action> {
        &self.pending
    }
}

/// Receives one server session's contiguous action stream.
///
/// A new server session requires a new `ActionSender`. The client has no reconnect
/// path today; adding one must reset both `ClientActions` and `LocalInput`.
#[derive(Debug, Default, Clone)]
pub struct ActionReceiver {
    last_id: u32,
}

impl ActionReceiver {
    pub fn accept(
        &mut self,
        actions: &[Action],
        newest_seq: u64,
        max_actions: usize,
    ) -> (Vec<Action>, usize) {
        let mut accepted = Vec::new();
        let mut expired = 0;
        for action in actions {
            if action.id <= self.last_id {
                continue;
            }
            if Some(action.id) != self.last_id.checked_add(1) {
                break;
            }
            if accepted.len() >= max_actions {
                break;
            }
            self.last_id = action.id;
            let age = newest_seq.saturating_sub(action.seq);
            if age <= MAX_ACTION_RETRY_TICKS {
                accepted.push(*action);
            } else {
                expired += 1;
            }
        }
        (accepted, expired)
    }

    pub const fn last_id(&self) -> u32 {
        self.last_id
    }
}

#[cfg(test)]
mod tests {
    use sim::PlayerInput;

    use super::*;
    use crate::{ClientMessage, decode, encode};

    fn action(id: u32, seq: u64) -> Action {
        Action {
            id,
            seq,
            view_tick: 0,
            slot: 3,
            aim: Some(Look {
                yaw: 16384,
                pitch: -12000,
            }),
        }
    }

    fn input(sender: &ActionSender, seq: u64) -> ClientMessage {
        ClientMessage::Input {
            seq,
            input: PlayerInput::default(),
            actions: sender.pending().iter().copied().collect(),
        }
    }

    #[test]
    fn packet_validation_rejects_excessive_sequence_lead() {
        assert_eq!(
            validate_input_packet(u64::MAX, 0, 0, 0, &[]),
            Err(InputRejection::SeqTooFarAhead)
        );
    }

    #[test]
    fn packet_validation_rejects_actions_from_the_future() {
        let mut future_seq = action(1, 1);
        future_seq.seq = u64::MAX;
        assert_eq!(
            validate_input_packet(1, 0, 0, 0, &[future_seq]),
            Err(InputRejection::ActionSeqFromFuture)
        );

        let mut future_view = action(1, 1);
        future_view.view_tick = 2;
        assert_eq!(
            validate_input_packet(1, 0, 0, 1, &[future_view]),
            Err(InputRejection::ActionViewTickFromFuture)
        );
    }

    #[test]
    fn packet_validation_rejects_unknown_action_slots() {
        let mut invalid_slot = action(1, 1);
        invalid_slot.slot = ACTION_SLOT_COUNT;
        assert_eq!(
            validate_input_packet(1, 0, 0, 0, &[invalid_slot]),
            Err(InputRejection::InvalidActionSlot)
        );
    }

    #[test]
    fn packet_validation_accepts_a_ten_second_receive_gap() {
        let last_input_seq = 1_000;
        let idle_ticks = 10 * SERVER_TICK_HZ;
        let seq = last_input_seq + u64::from(idle_ticks);

        assert_eq!(
            validate_input_packet(seq, last_input_seq, idle_ticks, seq, &[]),
            Ok(())
        );
    }

    #[test]
    fn loss_bursts_shorter_than_retry_window_deliver_once_in_order() {
        let mut sender = ActionSender::default();
        let mut receiver = ActionReceiver::default();
        let mut newest_seq = 0;
        let mut delivered = Vec::new();

        for seq in 1..=20 {
            if matches!(seq, 1 | 8 | 15) {
                assert!(sender.push(seq, 100, u8::try_from(seq).unwrap(), None));
            }
            if (1..=4).contains(&seq) || (9..=12).contains(&seq) {
                continue;
            }

            let bytes = encode(&input(&sender, seq)).unwrap();
            let ClientMessage::Input { actions, .. } = decode(&bytes).unwrap();
            newest_seq = newest_seq.max(seq);
            let (accepted, expired) = receiver.accept(&actions, newest_seq, MAX_ACTIONS_PER_TICK);
            assert_eq!(expired, 0);
            delivered.extend(accepted);
            if seq % 5 == 0 {
                sender.ack(receiver.last_id());
            }
        }

        let ids: Vec<u32> = delivered.iter().map(|action| action.id).collect();
        assert_eq!(ids, [1, 2, 3]);
        assert_eq!(receiver.last_id(), 3);
    }

    #[test]
    fn first_action_after_idle_is_accepted() {
        let mut receiver = ActionReceiver::default();
        let (accepted, expired) =
            receiver.accept(&[action(1, 10_001)], 10_001, MAX_ACTIONS_PER_TICK);

        assert_eq!(accepted, [action(1, 10_001)]);
        assert_eq!(expired, 0);
        assert_eq!(receiver.last_id(), 1);
    }

    #[test]
    fn duplicated_and_reordered_messages_never_deliver_twice() {
        let mut receiver = ActionReceiver::default();
        let first = vec![action(1, 1)];
        let second = vec![action(1, 1), action(2, 2)];

        let (accepted, expired) = receiver.accept(&second, 2, MAX_ACTIONS_PER_TICK);
        assert_eq!(accepted, second);
        assert_eq!(expired, 0);
        assert!(
            receiver
                .accept(&first, 2, MAX_ACTIONS_PER_TICK)
                .0
                .is_empty()
        );
        assert!(
            receiver
                .accept(&second, 2, MAX_ACTIONS_PER_TICK)
                .0
                .is_empty()
        );
        assert_eq!(receiver.last_id(), 2);
    }

    #[test]
    fn retry_boundary_and_expired_head_advance_the_ack() {
        let mut boundary_receiver = ActionReceiver::default();
        let (accepted, expired) =
            boundary_receiver.accept(&[action(1, 1)], 33, MAX_ACTIONS_PER_TICK);
        assert_eq!(accepted, [action(1, 1)]);
        assert_eq!(expired, 0);

        let mut receiver = ActionReceiver::default();
        let (accepted, expired) =
            receiver.accept(&[action(1, 1), action(2, 34)], 34, MAX_ACTIONS_PER_TICK);
        assert_eq!(accepted, [action(2, 34)]);
        assert_eq!(expired, 1);
        assert_eq!(receiver.last_id(), 2);
        assert!(
            receiver
                .accept(&[action(2, 34)], 34, MAX_ACTIONS_PER_TICK)
                .0
                .is_empty()
        );
    }

    #[test]
    fn a_gap_waits_for_the_missing_action() {
        let mut receiver = ActionReceiver::default();
        let gapped = vec![action(1, 1), action(3, 3), action(4, 4)];
        assert_eq!(
            receiver.accept(&gapped, 4, MAX_ACTIONS_PER_TICK).0,
            [action(1, 1)]
        );
        assert_eq!(receiver.last_id(), 1);

        let resent = vec![action(2, 2), action(3, 3), action(4, 4)];
        assert_eq!(receiver.accept(&resent, 4, MAX_ACTIONS_PER_TICK).0, resent);
        assert_eq!(receiver.last_id(), 4);
    }

    #[test]
    fn action_cap_spans_calls_and_overflow_arrives_later_exactly_once() {
        let mut receiver = ActionReceiver::default();
        let actions: Vec<Action> = (1..=12).map(|id| action(id, u64::from(id))).collect();
        let mut budget = MAX_ACTIONS_PER_TICK;

        let (first, expired) = receiver.accept(&actions, 12, budget);
        assert_eq!(expired, 0);
        budget -= first.len();
        assert_eq!(first, actions[..MAX_ACTIONS_PER_TICK]);
        assert_eq!(receiver.last_id(), 8);

        let (capped, expired) = receiver.accept(&actions, 12, budget);
        assert_eq!(expired, 0);
        assert!(capped.is_empty());
        assert_eq!(receiver.last_id(), 8);

        let (later, expired) = receiver.accept(&actions, 12, MAX_ACTIONS_PER_TICK);
        assert_eq!(expired, 0);
        assert_eq!(later, actions[MAX_ACTIONS_PER_TICK..]);
        assert_eq!(receiver.last_id(), 12);
        assert!(
            receiver
                .accept(&actions, 12, MAX_ACTIONS_PER_TICK)
                .0
                .is_empty()
        );
    }

    #[test]
    fn full_queue_rejects_without_consuming_an_id() {
        let mut sender = ActionSender::default();
        for seq in 1..=32_u64 {
            assert!(sender.push(seq, 0, 0, None));
        }
        assert!(!sender.push(33, 0, 0, None));

        sender.ack(1);
        assert!(sender.push(34, 0, 0, None));
        let ids: Vec<u32> = sender.pending().iter().map(|action| action.id).collect();
        assert_eq!(ids, (2..=33).collect::<Vec<_>>());

        sender.next_id = u32::MAX;
        sender.ack(u32::MAX);
        assert!(!sender.push(35, 0, 0, None));
        assert_eq!(sender.next_id, u32::MAX);
        assert!(sender.pending().is_empty());
    }

    #[test]
    fn a_lost_ack_is_repaired_by_the_next_ack() {
        let mut sender = ActionSender::default();
        let mut receiver = ActionReceiver::default();
        assert!(sender.push(1, 0, 0, None));
        assert!(sender.push(2, 0, 1, None));
        assert_eq!(
            receiver
                .accept(&[action(1, 1), action(2, 2)], 2, MAX_ACTIONS_PER_TICK)
                .0
                .len(),
            2
        );

        assert!(sender.push(3, 0, 2, None));
        let ClientMessage::Input { actions, .. } = input(&sender, 3);
        let third = actions[2];
        assert_eq!(
            receiver.accept(&actions, 3, MAX_ACTIONS_PER_TICK).0,
            [third]
        );
        sender.ack(receiver.last_id());
        assert!(sender.pending().is_empty());

        sender.ack(1);
        assert!(sender.pending().is_empty());
    }
}
