//! The session with frames as strings and time as numbers: no socket.

use core::time::Duration;
use std::vec::Vec;

use serde_json::{json, Value};

use crate::prelude::*;
use crate::protocol::definition::AgentDeclaration;
use crate::protocol::messages::{FromAgent, ToAgent};
use crate::rng::Rng;
use crate::session::{Event, Session, SessionConfig, SessionError, IDLE_TIMEOUT};
use crate::testing::{Echo, FakeServer, Numberer, ServerOutput};
use crate::{to_text, ConnectionPolicy, Outbox};

fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

fn declaration() -> AgentDeclaration {
    serde_json::from_value(json!({"name": "test"})).unwrap()
}

fn config() -> SessionConfig {
    SessionConfig {
        policy: ConnectionPolicy {
            jitter: 0.0,
            ..Default::default()
        },
        ..SessionConfig::new("s", 7)
    }
}

fn events(session: &mut Session) -> Vec<Event> {
    core::iter::from_fn(|| session.poll_event()).collect()
}

fn sent(session: &mut Session) -> Vec<Value> {
    core::iter::from_fn(|| session.poll_transmit())
        .map(|e| serde_json::from_str(&to_text(&e)).unwrap())
        .collect()
}

fn types(frames: &[Value]) -> Vec<&str> {
    frames.iter().map(|f| f["type"].as_str().unwrap()).collect()
}

/// Connected and registered (REGISTER taken), at `now`; earlier events are dropped.
fn registering(session: &mut Session, now: Duration) {
    events(session);
    session.handle_timeout(now);
    assert_eq!(events(session), [Event::Connect]);
    session.connected(now, "token".into(), declaration(), None);
    assert_eq!(types(&sent(session)), ["REGISTER"]);
}

fn init(session: &mut Session, now: Duration) {
    session.handle_text(
        now,
        r#"{"type":"INIT","id":"i","agent":"a","diagnostics":[]}"#,
    );
}

fn live(session: &mut Session, now: Duration) {
    registering(session, now);
    init(session, now);
    let events = events(session);
    assert!(events.contains(&Event::Activate) || !events.is_empty());
}

fn assign(task: &str) -> String {
    json!({
        "type": "ASSIGN", "id": "x", "interface": "echo", "task": task, "args": {},
        "user": "u", "org": "o", "action": "a", "implementation": "i", "token": "t",
    })
    .to_string()
}

fn log(task: &str) -> FromAgent {
    FromAgent::Log {
        task: task.into(),
        message: "m".into(),
        level: Default::default(),
    }
}

#[test]
fn registers_with_the_session_and_declaration() {
    let mut session = Session::new(SessionConfig {
        force: true,
        ..config()
    });
    assert_eq!(
        session.poll_timeout(),
        Some(Duration::ZERO),
        "connects at once"
    );
    session.handle_timeout(Duration::ZERO);
    assert_eq!(events(&mut session), [Event::Connect]);
    session.connected(Duration::ZERO, "tok".into(), declaration(), None);
    let register = &sent(&mut session)[0];
    assert_eq!(
        (
            &register["type"],
            &register["token"],
            &register["force"],
            &register["session_id"],
            &register["name"]
        ),
        (
            &json!("REGISTER"),
            &json!("tok"),
            &json!(true),
            &json!("s"),
            &json!("test")
        )
    );
    assert_eq!(register["id"].as_str().unwrap().len(), 36, "a uuid");
}

#[test]
fn frames_before_init_wait_for_it_heartbeats_excepted() {
    let mut session = Session::new(config());
    registering(&mut session, secs(0));
    session.handle_text(secs(1), r#"{"type":"COLLECT","id":"c","drawers":["x"]}"#);
    session.handle_text(secs(1), r#"{"type":"HEARTBEAT","id":"h"}"#);
    assert_eq!(types(&sent(&mut session)), ["HEARTBEAT_ANSWER"]);
    assert_eq!(events(&mut session), []);

    init(&mut session, secs(2));
    let events = events(&mut session);
    assert!(matches!(events[0], Event::Registered { ref agent, .. } if agent == "a"));
    assert_eq!(events[1], Event::Activate);
    assert_eq!(
        events[2],
        Event::Message(ToAgent::Collect {
            drawers: vec!["x".into()]
        })
    );
}

#[test]
fn task_messages_wait_for_activation_in_order() {
    let mut session = Session::new(config());
    live(&mut session, secs(0));
    session.handle_text(secs(1), &assign("t1"));
    session.handle_text(secs(1), r#"{"type":"CANCEL","id":"c","task":"t1"}"#);
    session.handle_text(secs(1), r#"{"type":"COLLECT","id":"d","drawers":["x"]}"#);
    assert_eq!(
        events(&mut session),
        [Event::Message(ToAgent::Collect {
            drawers: vec!["x".into()]
        })],
        "the collect goes on, the task messages are held"
    );
    session.activated(Ok(()));
    let released = events(&mut session);
    assert!(
        matches!(
            &released[..],
            [Event::Message(ToAgent::Assign(a)), Event::Message(ToAgent::Cancel { task })]
                if a.task == "t1" && task == "t1"
        ),
        "the cancel cannot overtake its assignment: {released:?}"
    );
    session.handle_text(secs(2), &assign("t2"));
    assert!(matches!(
        &events(&mut session)[..],
        [Event::Message(ToAgent::Assign(a))] if a.task == "t2"
    ));
}

#[test]
fn a_close_before_registration_is_a_bounce() {
    let mut session = Session::new(config());
    registering(&mut session, secs(0));
    session.handle_disconnect(secs(1), "gone");
    registering(&mut session, secs(2));
    session.handle_close(secs(3), 3004, "too early");
    assert_eq!(events(&mut session), [Event::Close]);
    assert_eq!(session.poll_timeout(), Some(secs(4)));
    registering(&mut session, secs(4));
    session.handle_disconnect(secs(5), "gone");
    assert_eq!(
        session.poll_timeout(),
        Some(secs(6)),
        "the budget was reset"
    );
}

#[test]
fn activation_runs_once_across_reconnects() {
    let mut session = Session::new(config());
    live(&mut session, secs(0));
    session.activated(Ok(()));
    session.handle_disconnect(secs(1), "gone");
    let delay = session.poll_timeout().unwrap();
    registering(&mut session, delay);
    init(&mut session, delay);
    assert!(!events(&mut session).contains(&Event::Activate));
}

#[test]
fn an_activation_failure_ends_the_session_even_while_disconnected() {
    let mut session = Session::new(config());
    live(&mut session, secs(0));
    session.handle_disconnect(secs(1), "gone");
    events(&mut session);
    session.activated(Err("startup hook failed".into()));
    assert_eq!(
        events(&mut session),
        [
            Event::Close,
            Event::Ended(SessionError::Activation("startup hook failed".into()))
        ]
    );
    assert!(session.is_ended());
    assert_eq!(session.poll_timeout(), None);
}

#[test]
fn a_restarted_session_connects_again_and_keeps_its_frames() {
    let mut session = Session::new(config());
    let mut journal = Numberer::new("s");
    live(&mut session, secs(0));
    session.activated(Ok(()));
    let message = log("t");
    let entry = journal.entry(&message);
    session.send_entry(message, &entry);
    session.handle_text(secs(1), r#"{"type":"KICK","id":"k"}"#);
    assert!(session.is_ended());

    session.restart(secs(0));
    registering(&mut session, secs(0));
    init(&mut session, secs(0));
    assert!(
        !events(&mut session).contains(&Event::Activate),
        "activated once"
    );
    assert_eq!(
        types(&sent(&mut session)),
        ["LOG"],
        "the unacknowledged frame again"
    );
}

#[test]
fn unacknowledged_frames_are_resent_in_order_after_a_reconnect() {
    let mut session = Session::new(config());
    let mut journal = Numberer::new("s");
    live(&mut session, secs(0));
    for _ in 0..3 {
        let message = log("t");
        let entry = journal.entry(&message);
        session.send_entry(message, &entry);
    }
    assert_eq!(sent(&mut session).len(), 3);
    session.handle_text(
        secs(1),
        r#"{"type":"JOURNAL_ACK","id":"a","journal_session":"s","through":1}"#,
    );
    assert_eq!(
        events(&mut session),
        [Event::Acked {
            session: "s".into(),
            pos: 1
        }]
    );

    session.handle_close(secs(2), 1006, "abnormal");
    assert_eq!(events(&mut session), [Event::Close]);
    // Reported while disconnected: kept for the next connection.
    let message = log("t");
    let entry = journal.entry(&message);
    session.send_entry(message, &entry);
    assert!(sent(&mut session).is_empty());

    let at = session.poll_timeout().unwrap();
    registering(&mut session, at);
    assert!(
        sent(&mut session).is_empty(),
        "nothing between REGISTER and INIT"
    );
    init(&mut session, at);
    let resent: Vec<u64> = sent(&mut session)
        .iter()
        .map(|f| f["pos"].as_u64().unwrap())
        .collect();
    assert_eq!(resent, [2, 3, 4]);
}

#[test]
fn a_spilled_outbox_is_reloaded_before_resending_heartbeats_go_on() {
    let mut session = Session::with_outbox(config(), Outbox::with_limit(2, true));
    let mut journal = Numberer::new("s");
    let mut written = vec![];
    for _ in 0..3 {
        let message = log("t");
        let entry = journal.entry(&message);
        session.send_entry(message, &entry);
        written.push(entry);
    }
    registering(&mut session, secs(0));
    session.handle_text(secs(0), &assign("t9"));
    init(&mut session, secs(0));
    assert!(events(&mut session).contains(&Event::ReloadJournal));
    session.handle_text(secs(1), r#"{"type":"HEARTBEAT","id":"h"}"#);
    assert_eq!(types(&sent(&mut session)), ["HEARTBEAT_ANSWER"]);
    assert!(!session.is_live());

    session.reloaded(Some(written));
    let positions: Vec<u64> = sent(&mut session)
        .iter()
        .map(|f| f["pos"].as_u64().unwrap())
        .collect();
    assert_eq!(
        positions,
        [1, 2],
        "up to the limit, the rest stays in the journal"
    );
    assert_eq!(events(&mut session), [Event::Activate]);
    session.activated(Ok(()));
    assert!(matches!(
        &events(&mut session)[..],
        [Event::Message(ToAgent::Assign(a))] if a.task == "t9"
    ));
}

#[test]
fn fatal_close_codes_kicks_and_refusals_end_the_session() {
    for (frame, close, expected) in [
        (
            None,
            Some((4003, "blocked")),
            SessionError::Closed {
                code: 4003,
                reason: "blocked".into(),
            },
        ),
        (
            Some(r#"{"type":"KICK","id":"k","reason":"bye"}"#),
            None,
            SessionError::Kicked(Some("bye".into())),
        ),
        (
            Some(r#"{"type":"PROTOCOL_ERROR","id":"p","error":"bad"}"#),
            None,
            SessionError::Refused("bad".into()),
        ),
    ] {
        let mut session = Session::new(config());
        registering(&mut session, secs(0));
        if let Some(frame) = frame {
            session.handle_text(secs(1), frame);
        }
        if let Some((code, reason)) = close {
            session.handle_close(secs(1), code, reason);
        }
        assert_eq!(events(&mut session), [Event::Close, Event::Ended(expected)]);
    }
}

#[test]
fn backoff_doubles_and_gives_up() {
    let mut session = Session::new(SessionConfig {
        policy: ConnectionPolicy {
            max_retries: Some(3),
            jitter: 0.0,
            ..Default::default()
        },
        ..config()
    });
    let mut now = secs(0);
    let mut waits = vec![];
    loop {
        session.handle_timeout(now);
        assert_eq!(events(&mut session), [Event::Connect]);
        session.connect_failed(now, "refused");
        if session.is_ended() {
            assert_eq!(
                events(&mut session),
                [Event::Close, Event::Ended(SessionError::Exhausted(3))]
            );
            break;
        }
        assert_eq!(events(&mut session), [Event::Close]);
        let next = session.poll_timeout().unwrap();
        waits.push((next - now).as_secs());
        now = next;
    }
    assert_eq!(waits, [1, 2, 4]);
}

#[test]
fn a_connection_that_held_resets_the_budget_and_bounce_its_own_delay() {
    let mut session = Session::new(config());
    registering(&mut session, secs(0));
    session.handle_disconnect(secs(1), "gone");
    assert_eq!(session.poll_timeout(), Some(secs(2)), "attempt 1: 1 s");
    registering(&mut session, secs(2));
    session.handle_disconnect(secs(3), "gone");
    assert_eq!(session.poll_timeout(), Some(secs(5)), "attempt 2: 2 s");
    registering(&mut session, secs(5));
    session.handle_disconnect(secs(100), "gone");
    assert_eq!(
        session.poll_timeout(),
        Some(secs(101)),
        "held 95 s: back to 1 s"
    );

    registering(&mut session, secs(101));
    session.handle_text(secs(102), r#"{"type":"BOUNCE","id":"b","duration":7}"#);
    assert_eq!(events(&mut session), [Event::Close]);
    assert_eq!(session.poll_timeout(), Some(secs(109)));
}

#[test]
fn a_numbered_bounce_is_seen_and_not_obeyed_on_every_connection() {
    // A server from before bounces were unnumbered sends one at a position. Nothing is
    // handed on for it, so it has to count as seen here: the next REGISTER says so, and
    // the server does not send it again.
    let mut session = Session::new(config());
    live(&mut session, secs(0));
    session.activated(Ok(()));
    sent(&mut session);
    session.handle_text(secs(1), r#"{"type":"BOUNCE","id":"b","pos":7}"#);
    let again = session.poll_timeout().unwrap();
    events(&mut session);
    session.handle_timeout(again);
    session.connected(again, "token".into(), declaration(), None);
    let register = sent(&mut session)
        .into_iter()
        .find(|frame| frame["type"] == "REGISTER")
        .expect("it registers again");
    assert_eq!(register["commands_seen"], 7);
}

#[test]
fn only_frames_from_the_server_keep_a_connection_alive() {
    let mut session = Session::new(config());
    live(&mut session, secs(0));
    session.activated(Ok(()));
    let mut journal = Numberer::new("s");
    // A chatty agent, a silent server.
    for t in 1..=IDLE_TIMEOUT.as_secs() {
        let message = log("t");
        let entry = journal.entry(&message);
        session.send_entry(message, &entry);
        sent(&mut session);
        session.handle_timeout(secs(t));
    }
    assert!(events(&mut session).contains(&Event::Close));
    assert!(!session.is_live());

    let mut session = Session::new(config());
    live(&mut session, secs(0));
    session.handle_text(secs(100), r#"{"type":"HEARTBEAT","id":"h"}"#);
    session.handle_timeout(secs(130));
    assert!(session.is_live());
    assert_eq!(session.poll_timeout(), Some(secs(100) + IDLE_TIMEOUT));
}

#[test]
fn a_malformed_command_is_reported_once_other_garbage_ignored() {
    let mut session = Session::new(config());
    live(&mut session, secs(0));
    for _ in 0..2 {
        // The second time as a server sends it again that missed the acknowledgement.
        session.handle_text(secs(1), r#"{"type":"ASSIGN","id":"x","pos":1,"task":"t7"}"#);
    }
    session.handle_text(
        secs(1),
        r#"{"type":"RESUME","id":"y","pos":2,"task":"t8","step":"no"}"#,
    );
    session.handle_text(secs(1), "not json");
    assert!(matches!(
        &events(&mut session)[..],
        [Event::MalformedCommand { task: a, .. }, Event::MalformedCommand { task: b, .. }]
            if a == "t7" && b == "t8"
    ));
    assert_eq!(sent(&mut session).last().unwrap()["through"], 2);
}

#[test]
fn a_report_the_server_would_not_read_ends_its_task_at_the_same_position() {
    let mut session = Session::new(config());
    registering(&mut session, secs(0));
    session.handle_text(
        secs(0),
        &json!({"type": "INIT", "id": "i", "agent": "a", "limits":
            {"max_frame_bytes": 400, "send_window": 8, "heartbeat_interval": 10.0}})
        .to_string(),
    );
    events(&mut session);
    sent(&mut session);
    let mut journal = Numberer::new("s");
    let message = FromAgent::Log {
        task: "t".into(),
        message: "x".repeat(500),
        level: Default::default(),
    };
    let entry = journal.entry(&message);
    session.send_entry(message, &entry);
    let frames = sent(&mut session);
    assert_eq!(types(&frames), ["CRITICAL"]);
    assert_eq!(frames[0]["pos"], entry.pos);
    assert!(matches!(
        &events(&mut session)[..],
        [Event::Message(ToAgent::Interrupt { task })] if task == "t"
    ));
}

#[test]
fn an_assign_held_for_activation_is_waiting_not_unknown() {
    // The app has not seen it yet and would say it does not know it, which ends the task as
    // lost: the session answers for what it holds.
    let mut session = Session::new(config());
    registering(&mut session, secs(0));
    init(&mut session, secs(0));
    events(&mut session);
    sent(&mut session);
    session.handle_text(
        secs(0),
        r#"{"type":"ASSIGN","id":"a","pos":1,"interface":"i","task":"7","user":"u","org":"o","action":"x","implementation":"m"}"#,
    );
    session.handle_text(
        secs(0),
        r#"{"type":"INQUIRE","id":"q","task":"7","request":"q-1"}"#,
    );
    let answers: Vec<_> = sent(&mut session)
        .into_iter()
        .filter(|frame| frame["type"] == "INQUIRY_ANSWER")
        .collect();
    assert_eq!(answers.len(), 1);
    assert_eq!(
        (&answers[0]["status"], &answers[0]["request"]),
        (&serde_json::json!("WAITING"), &serde_json::json!("q-1"))
    );
}

/// A server that loses connections and acknowledgements at random, for many seeds: it still
/// projects every report once, in order.
#[test]
fn every_report_is_projected_once_whatever_is_lost() {
    for seed in 0..200 {
        let mut dice = Rng::new(seed);
        let mut roll = |sides: f64| ((dice.jitter() + 1.0) / 2.0 * sides) as u64;
        let mut session = Session::with_outbox(config(), Outbox::new().with_window(4));
        let mut journal = Numberer::new("s");
        let mut now = Duration::ZERO;
        let mut projected: Vec<u64> = vec![];
        let mut reported = 0;
        for step in 0.. {
            assert!(step < 10_000, "seed {seed} never settles");
            if !session.is_live() {
                now = session.poll_timeout().unwrap_or(now).max(now);
                session.handle_timeout(now);
                session.connected(now, "t".into(), declaration(), None);
                sent(&mut session);
                let init = json!({"type": "INIT", "id": "i", "agent": "a",
                    "positions": {"s": projected.len()}});
                session.handle_text(now, &init.to_string());
            }
            if reported < 40 {
                reported += 1;
                let message = log("t");
                let entry = journal.entry(&message);
                session.send_entry(message, &entry);
            } else if projected.len() == 40 {
                break;
            }
            for frame in sent(&mut session) {
                let Some(pos) = frame["pos"].as_u64() else {
                    continue;
                };
                // Now and then a frame is lost on a connection that lives on.
                if roll(10.0) == 0 {
                    continue;
                }
                let expected = projected.len() as u64 + 1;
                let answer = if pos > expected {
                    json!({"type": "JOURNAL_NACK", "id": "n", "journal_session": "s", "expected": expected})
                } else {
                    if pos == expected {
                        projected.push(pos);
                    }
                    json!({"type": "JOURNAL_ACK", "id": "k", "journal_session": "s", "through": projected.len()})
                };
                if roll(4.0) != 0 {
                    session.handle_text(now, &answer.to_string());
                }
            }
            if roll(5.0) == 0 {
                session.handle_disconnect(now, "lost");
            }
            events(&mut session);
        }
        assert_eq!(projected, (1..=40).collect::<Vec<_>>(), "seed {seed}");
    }
}

/// The shared scenario, driven synchronously: the reference the async
/// controls (tokio, wasm, embassy) are held to.
#[test]
fn the_scripted_scenario() {
    let mut session = Session::new(SessionConfig {
        policy: ConnectionPolicy {
            initial: Duration::from_millis(10),
            ..Default::default()
        },
        ..SessionConfig::new("s", 1)
    });
    let mut server = FakeServer::scripted();
    let mut app = Echo::new("s");
    let mut now = Duration::ZERO;
    let mut open = false;
    for _ in 0..1000 {
        if server.done() {
            break;
        }
        session.handle_timeout(now);
        while let Some(event) = session.poll_event() {
            match event {
                Event::Connect => {
                    server.connected();
                    open = true;
                    session.connected(now, "token".into(), declaration(), None);
                }
                Event::Close => open = false,
                Event::Ended(e) => panic!("ended: {e}"),
                other => app.handle(&mut session, &other),
            }
        }
        while let Some(envelope) = session.poll_transmit() {
            if open {
                server.receive(&to_text(&envelope));
            }
        }
        while let Some(output) = server.poll() {
            match output {
                ServerOutput::Frame(text) if open => session.handle_text(now, &text),
                ServerOutput::Frame(_) => {}
                ServerOutput::Drop => {
                    open = false;
                    session.handle_disconnect(now, "dropped");
                }
            }
        }
        now += Duration::from_millis(5);
    }
    server.check();
}
