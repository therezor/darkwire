//! The per-session replay ring: what a reconnecting tab still needs, and when
//! the buffer has to admit it cannot say.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "a fixture that cannot load is a failing test either way"
)]

use darkwire_protocol::ws::{
    AssistantDelta, AssistantDeltaTag, PongTag, Sequenced, ServerMessage, SessionReset,
    SessionResetTag, SocketView,
};
use darkwire_server::replay::{MAX_REPLAY_BYTES, ReplayBuffer};
use darkwire_server::view::{admits, admitted, classify};

fn delta(seq: u64, text: &str) -> ServerMessage {
    ServerMessage::AssistantDelta(Sequenced {
        seq,
        event: AssistantDelta {
            tag: AssistantDeltaTag,
            turn_id: "turn-1".to_owned(),
            text: text.to_owned(),
        },
    })
}

fn seqs(messages: &[ServerMessage]) -> Vec<u64> {
    messages.iter().filter_map(ServerMessage::seq).collect()
}

#[test]
fn retains_up_to_its_capacity_dropping_the_oldest() {
    let mut buffer = ReplayBuffer::new(3, MAX_REPLAY_BYTES);
    for seq in 1..=5 {
        buffer.push(delta(seq, "x"), 1);
    }

    assert_eq!(buffer.size(), 3);
    assert_eq!(buffer.capacity(), 3);
    assert_eq!(seqs(&buffer.after(0).messages), [3, 4, 5]);
}

#[test]
fn replays_exactly_the_tail_after_a_mid_stream_seq() {
    let mut buffer = ReplayBuffer::new(16, MAX_REPLAY_BYTES);
    for seq in 1..=6 {
        buffer.push(delta(seq, &format!("chunk-{seq}")), 1);
    }

    let slice = buffer.after(3);
    assert!(slice.complete);
    assert_eq!(
        slice.messages,
        [
            delta(4, "chunk-4"),
            delta(5, "chunk-5"),
            delta(6, "chunk-6")
        ]
    );
}

#[test]
fn reports_a_gap_rather_than_a_tail_that_starts_late() {
    let mut buffer = ReplayBuffer::new(2, MAX_REPLAY_BYTES);
    for seq in 1..=5 {
        buffer.push(delta(seq, "x"), 1);
    }

    // The client wants everything after 1; the buffer starts at 4.
    let slice = buffer.after(1);
    assert!(!slice.complete);
    assert_eq!(seqs(&slice.messages), [4, 5]);
}

#[test]
fn treats_a_client_that_has_seen_everything_as_complete_and_empty() {
    let mut buffer = ReplayBuffer::new(8, MAX_REPLAY_BYTES);
    buffer.push(delta(1, "x"), 1);
    buffer.push(delta(2, "x"), 1);

    let slice = buffer.after(2);
    assert!(slice.messages.is_empty());
    assert!(slice.complete);
}

#[test]
fn treats_a_client_ahead_of_the_buffer_as_a_gap() {
    // A restart: the counter began again, and this client's history predates it.
    let mut buffer = ReplayBuffer::new(8, MAX_REPLAY_BYTES);
    buffer.push(delta(1, "x"), 1);

    let slice = buffer.after(57);
    assert!(slice.messages.is_empty());
    assert!(!slice.complete);
}

#[test]
fn keeps_counting_with_a_capacity_of_zero_and_never_claims_coverage() {
    let mut buffer = ReplayBuffer::new(0, MAX_REPLAY_BYTES);
    buffer.push(delta(1, "x"), 1);
    buffer.push(delta(2, "x"), 1);

    assert_eq!(buffer.size(), 0);
    assert_eq!(buffer.last_seq(), 2);
    assert!(!buffer.after(1).complete);
    assert!(buffer.after(2).complete);
}

#[test]
fn forgets_its_entries_on_clear_but_not_where_the_sequence_is() {
    let mut buffer = ReplayBuffer::new(4, MAX_REPLAY_BYTES);
    buffer.push(delta(1, "x"), 1);
    buffer.push(delta(2, "x"), 1);
    buffer.clear();

    assert_eq!(buffer.size(), 0);
    assert_eq!(buffer.last_seq(), 2);
    assert!(!buffer.after(1).complete);
}

#[test]
fn ignores_a_connection_level_event_that_carries_no_seq() {
    // `connected`, `pong` and `error` are not part of any session's replayable
    // history, so retaining one would invent a position it never held.
    let mut buffer = ReplayBuffer::new(4, MAX_REPLAY_BYTES);
    buffer.push(delta(1, "x"), 1);
    buffer.push(
        ServerMessage::Pong(darkwire_protocol::ws::PongEvent {
            tag: PongTag,
            server_time_ms: 1_700_000_000_000,
        }),
        1,
    );

    assert_eq!(buffer.size(), 1);
    assert_eq!(buffer.last_seq(), 1);
}

#[test]
fn drops_the_oldest_frames_past_its_byte_budget() {
    let mut buffer = ReplayBuffer::new(16, 100);
    for seq in 1..=4 {
        buffer.push(delta(seq, "x"), 40);
    }

    assert_eq!(seqs(&buffer.after(0).messages), [3, 4]);
    assert_eq!(buffer.retained_bytes(), 80);
}

#[test]
fn covers_answers_what_after_would_without_copying() {
    let mut buffer = ReplayBuffer::new(2, MAX_REPLAY_BYTES);
    for seq in 1..=4 {
        buffer.push(delta(seq, "x"), 1);
    }

    for last_seq in 0..=6 {
        assert_eq!(
            buffer.covers(last_seq),
            buffer.after(last_seq).complete,
            "last_seq {last_seq}"
        );
    }
}

fn reset(seq: u64) -> ServerMessage {
    ServerMessage::SessionReset(Sequenced {
        seq,
        event: SessionReset {
            tag: SessionResetTag,
            session_key: "web:1".to_owned(),
        },
    })
}

fn background() -> SocketView {
    SocketView {
        background: true,
        ..SocketView::default()
    }
}

#[test]
fn a_socket_sent_only_state_is_covered_after_deltas_roll_the_ring() {
    let mut buffer = ReplayBuffer::new(4, MAX_REPLAY_BYTES);
    buffer.push(reset(1), 10);
    for seq in 2..=10 {
        buffer.push(delta(seq, "x"), 10);
    }
    // Every frame after 1 that a background socket is sent is still held:
    // there are none, and the deltas that went are not its to miss.
    assert!(buffer.covers_for(1, admitted(&background())));
    assert!(!buffer.covers(1));
}

#[test]
fn a_socket_sent_only_state_still_sees_a_state_frame_go() {
    let mut buffer = ReplayBuffer::new(2, MAX_REPLAY_BYTES);
    buffer.push(reset(1), 10);
    buffer.push(reset(2), 10);
    buffer.push(delta(3, "x"), 10);
    assert!(!buffer.covers_for(0, admitted(&background())));
    assert!(buffer.covers_for(1, admitted(&background())));
}

#[test]
fn a_clear_is_a_gap_for_every_view() {
    let mut buffer = ReplayBuffer::new(8, MAX_REPLAY_BYTES);
    buffer.push(reset(1), 10);
    buffer.push(delta(2, "x"), 10);
    buffer.clear();
    assert!(!buffer.covers_for(1, admitted(&background())));
    assert!(buffer.covers_for(2, admitted(&background())));
}

#[test]
fn replays_only_the_frames_a_view_lets_through() {
    let mut buffer = ReplayBuffer::new(8, MAX_REPLAY_BYTES);
    buffer.push(delta(1, "a"), 10);
    buffer.push(reset(2), 10);
    buffer.push(delta(3, "b"), 10);
    let view = background();
    let frames = buffer.after_matching(0, |frame| admits(&view, classify(frame)));
    assert_eq!(seqs(&frames), [2]);
}
