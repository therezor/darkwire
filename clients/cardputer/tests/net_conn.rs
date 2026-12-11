use darkwire_cardputer::net::conn::{
    Action, CLOSE_SIGNED_OUT, Conn, Cursor, DELAYS_MS, HANDSHAKE_MS, MAX_OUTBOX, MAX_SENDS,
    PING_MS, Phase,
};
use darkwire_protocol::ws::ServerMessage;
use serde_json::{Value, json};

fn msg(v: Value) -> ServerMessage {
    serde_json::from_value(v).unwrap()
}

fn connected(session: &str, epoch: &str) -> ServerMessage {
    msg(json!({
        "type": "connected", "protocolVersion": 2, "sessionKey": session,
        "serverTimeMs": 1, "lastSeq": 9, "epoch": epoch,
    }))
}

fn delta(seq: u64) -> ServerMessage {
    msg(json!({"type": "assistant.delta", "seq": seq, "turnId": "t", "text": "x"}))
}

/// The frames among `actions`, parsed.
fn sent(actions: &[Action]) -> Vec<Value> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Send(s) => Some(serde_json::from_str(s).unwrap()),
            _ => None,
        })
        .collect()
}

fn open(conn: &mut Conn, session: &str, epoch: &str) -> Vec<Value> {
    assert_eq!(conn.start(0), vec![Action::Dial]);
    conn.dialing(false);
    sent(&conn.frame(&connected(session, epoch)))
}

#[test]
fn the_greeting_resumes_the_session_it_landed_on() {
    let mut conn = Conn::new();
    let frames = open(&mut conn, "s1", "e1");
    assert_eq!(
        frames,
        vec![json!({"type": "session.resume", "sessionKey": "s1", "lastSeq": 0})]
    );
    assert_eq!((conn.phase(), conn.session()), (Phase::Open, Some("s1")));
}

#[test]
fn the_cursor_moves_on_frames_but_not_on_replay_or_status() {
    let mut conn = Conn::new();
    open(&mut conn, "s1", "e1");
    conn.frame(&msg(json!({"type": "session.replay", "seq": 50, "sessionKey": "s1", "complete": false, "epoch": "e1"})));
    conn.frame(&msg(
        json!({"type": "session.status", "seq": 50, "sessionKey": "s1", "busy": false}),
    ));
    assert_eq!(
        conn.cursor(),
        &Cursor {
            last_seq: 0,
            epoch: Some("e1".into())
        }
    );
    conn.frame(&delta(12));
    conn.frame(&delta(11));
    assert_eq!(conn.cursor().last_seq, 12);
    conn.frame(&msg(json!({
        "type": "socket.synced", "seq": 40, "sessionKey": "s1", "epoch": "e2",
        "view": {"clipChars": 0, "coalesceMs": 0, "reasoning": true, "subagents": "full", "background": false, "elideTools": false},
    })));
    assert_eq!(
        conn.cursor(),
        &Cursor {
            last_seq: 40,
            epoch: Some("e2".into())
        }
    );
}

#[test]
fn a_reconnect_resumes_from_the_cursor_and_a_new_epoch_starts_over() {
    let mut conn = Conn::new();
    open(&mut conn, "s1", "e1");
    conn.frame(&msg(json!({"type": "session.replay", "seq": 1, "sessionKey": "s1", "complete": true, "epoch": "e1"})));
    conn.frame(&delta(7));
    conn.lost(None, 100);
    assert_eq!(conn.tick(100 + DELAYS_MS[0]), vec![Action::Dial]);
    conn.dialing(false);
    assert_eq!(
        sent(&conn.frame(&connected("s1", "e1")))[0],
        json!({"type": "session.resume", "sessionKey": "s1", "lastSeq": 7, "epoch": "e1"})
    );

    conn.lost(None, 200);
    conn.tick(200 + DELAYS_MS[0]);
    conn.dialing(false);
    assert_eq!(
        sent(&conn.frame(&connected("s1", "e9")))[0],
        json!({"type": "session.resume", "sessionKey": "s1", "lastSeq": 0})
    );
}

#[test]
fn the_waits_grow_and_the_first_frame_resets_them() {
    let mut conn = Conn::new();
    conn.start(0);
    let mut now = 0;
    for delay in DELAYS_MS.iter().chain([DELAYS_MS.last().unwrap()]) {
        conn.lost(None, now);
        assert_eq!(conn.phase(), Phase::Waiting(now + delay));
        assert_eq!(conn.deadline(), Some(now + delay));
        assert_eq!(conn.tick(now + delay - 1), vec![]);
        now += delay;
        assert_eq!(conn.tick(now), vec![Action::Dial]);
        conn.dialing(false);
    }
    conn.frame(&connected("s1", "e1"));
    conn.lost(None, now);
    assert_eq!(conn.phase(), Phase::Waiting(now + DELAYS_MS[0]));
}

#[test]
fn a_dial_never_greeted_is_hung_up() {
    let mut conn = Conn::new();
    conn.start(5);
    assert_eq!(conn.deadline(), Some(5 + HANDSHAKE_MS));
    assert_eq!(conn.tick(5 + HANDSHAKE_MS), vec![Action::Hangup]);
}

#[test]
fn a_sign_out_close_stops_dialing() {
    let mut conn = Conn::new();
    open(&mut conn, "s1", "e1");
    assert_eq!(
        conn.lost(Some(CLOSE_SIGNED_OUT), 9),
        vec![Action::SignedOut]
    );
    assert_eq!((conn.phase(), conn.deadline()), (Phase::Idle, None));
    conn.stop();
    assert_eq!(conn.lost(None, 10), vec![]);
}

#[test]
fn moving_to_another_session_resumes_it_from_nothing() {
    let mut conn = Conn::new();
    open(&mut conn, "s1", "e1");
    conn.frame(&delta(30));
    assert_eq!(
        sent(&conn.attach("s2")),
        vec![json!({"type": "session.resume", "sessionKey": "s2", "lastSeq": 0})]
    );
    assert_eq!(conn.attach("s2"), vec![]);
    assert_eq!(
        sent(&conn.rewind()),
        vec![json!({"type": "session.resume", "sessionKey": "s2", "lastSeq": 0})]
    );
}

#[test]
fn frames_sent_while_down_wait_behind_the_resume() {
    let mut conn = Conn::new();
    conn.attach("s1");
    for i in 0..=MAX_OUTBOX {
        assert_eq!(
            conn.send(json!({"type": "turn.stop", "n": i}).to_string()),
            vec![]
        );
    }
    let frames = open(&mut conn, "s1", "e1");
    assert_eq!(frames.len(), 1 + MAX_OUTBOX);
    assert_eq!(frames[0]["type"], "session.resume");
    assert_eq!(frames[1]["n"], 1, "the oldest went");
    assert_eq!(sent(&conn.send("{\"type\":\"ping\"}".into())).len(), 1);
}

#[test]
fn a_message_is_sent_again_until_acked_then_given_up() {
    let mut conn = Conn::new();
    open(&mut conn, "s1", "e1");
    let frame = json!({"type": "user.message", "clientMessageId": "m1"}).to_string();
    assert_eq!(sent(&conn.send_message("m1", frame)).len(), 1);
    for _ in 1..MAX_SENDS {
        conn.lost(None, 0);
        conn.tick(u64::MAX);
        conn.dialing(false);
        let frames = sent(&conn.frame(&connected("s1", "e1")));
        assert_eq!(frames[1]["clientMessageId"], "m1");
    }
    conn.lost(None, 0);
    conn.tick(u64::MAX);
    conn.dialing(false);
    assert_eq!(sent(&conn.frame(&connected("s1", "e1"))).len(), 1);
    assert!(!conn.unacked("m1"));
}

#[test]
fn an_ack_an_error_or_a_steer_ends_the_resending() {
    for answer in [
        json!({"type": "message.ack", "seq": 3, "sessionKey": "s1", "messageId": "x", "clientMessageId": "m"}),
        json!({"type": "error", "code": "bad_request", "message": "no", "clientMessageId": "m"}),
        json!({"type": "steer", "seq": 3, "sessionKey": "s1", "turnId": "t", "content": "c", "clientMessageId": "m"}),
    ] {
        let mut conn = Conn::new();
        open(&mut conn, "s1", "e1");
        conn.send_message("m", "{}".into());
        assert!(conn.unacked("m"));
        conn.frame(&msg(answer.clone()));
        assert!(!conn.unacked("m"), "{answer}");
    }
}

#[test]
fn a_message_written_while_down_goes_out_once_on_the_greeting() {
    let mut conn = Conn::new();
    conn.attach("s1");
    conn.send_message("m", "{\"n\":1}".into());
    let frames = open(&mut conn, "s1", "e1");
    assert_eq!(frames.len(), 2);
}

#[test]
fn an_open_link_over_the_network_pings_on_a_steady_beat() {
    let mut conn = Conn::new();
    assert_eq!(conn.start(0), vec![Action::Dial]);
    conn.dialing(true);
    conn.frame(&connected("s1", "e1"));
    assert_eq!(conn.deadline(), Some(PING_MS));
    assert!(conn.tick(PING_MS - 1).is_empty());
    assert_eq!(sent(&conn.tick(PING_MS)), vec![json!({"type": "ping"})]);
    assert_eq!(conn.deadline(), Some(2 * PING_MS));
    let pong = msg(json!({"type": "pong", "serverTimeMs": 5}));
    assert!(conn.frame(&pong).is_empty(), "the answer asks nothing");
    assert_eq!(conn.deadline(), Some(2 * PING_MS));
}

#[test]
fn the_devices_own_socket_is_never_pinged() {
    let mut conn = Conn::new();
    open(&mut conn, "s1", "e1");
    assert_eq!(conn.deadline(), None);
    assert!(conn.tick(10 * PING_MS).is_empty());
}
