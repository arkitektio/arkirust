//! The agent's side of one `/agi` session, across connections.
//!
//! Connection lifecycle:
//! 1. [`Event::Connect`]: the driver opens a socket and gets a token, then
//!    calls [`Session::connected`], which queues `REGISTER`
//! 2. `INIT` (the one that names this connection's `REGISTER`): drop what it
//!    says the server has, re-send every numbered frame not covered
//!    (earlier sessions' first; when frames were dropped from memory,
//!    [`Event::ReloadJournal`] first)
//! 3. after the *first* `INIT` only: [`Event::Activate`]. Messages about
//!    tasks (`ASSIGN`, `CANCEL`, `PAUSE`, `DECIDE`, …) wait, in order, until
//!    the driver reports [`Session::activated`]; heartbeats, acks and
//!    answers go on meanwhile
//! 4. serve: answer `HEARTBEAT`s, hand the rest on as [`Event::Message`]
//! 5. on disconnect, [`Event::Connect`] again after a backoff; numbered
//!    frames reported meanwhile are kept and re-sent. Reconnecting never
//!    activates again.
//!
//! Frames that arrive between `REGISTER` and `INIT` (or while the journal
//! is reloaded) are held and handed on after it, heartbeats excepted.
//!
//! A command (a frame with a `pos`) is handed on once per position and
//! acknowledged with a cumulative `COMMAND_ACK`: the server sends it again
//! after a dropped connection, and it is not carried out twice. A
//! `JOURNAL_NACK` (the server found a gap) has the outbox send again; what it
//! no longer holds is given up with a `JOURNAL_SKIP`.

use alloc::collections::VecDeque;
use core::time::Duration;

use serde_json::Value;

use crate::entry::JournalEntry;
use crate::outbox::Outbox;
use crate::policy::ConnectionPolicy;
use crate::prelude::*;
use crate::protocol::close_codes;
use crate::protocol::definition::AgentDeclaration;
use crate::protocol::messages::{
    parse_to_agent_frame, Diagnostic, Envelope, FromAgent, TaskStatus, ToAgent, ToAgentFrame,
    FEATURE_PROTOCOL_2,
};
use crate::rng::Rng;

/// No frame from the server for this long means the connection is dead (the server heartbeats).
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// How long to wait after a `BOUNCE` that names no duration.
const BOUNCE_DELAY: Duration = Duration::from_secs(1);

pub struct SessionConfig {
    /// One per agent run: `REGISTER` announces it, the journal numbers by it.
    pub session_id: String,
    /// Take over from another connection of the same agent.
    pub force: bool,
    pub policy: ConnectionPolicy,
    pub idle_timeout: Duration,
    /// Seeds backoff jitter and message ids: pass real randomness.
    pub seed: u64,
}

impl SessionConfig {
    pub fn new(session_id: impl Into<String>, seed: u64) -> Self {
        Self {
            session_id: session_id.into(),
            force: false,
            policy: ConnectionPolicy::default(),
            idle_timeout: IDLE_TIMEOUT,
            seed,
        }
    }
}

/// Why a session ended for good.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionError {
    /// `PROTOCOL_ERROR`: the server refused the registration.
    Refused(String),
    Kicked(Option<String>),
    /// A close code after which reconnecting is pointless.
    Closed {
        code: u16,
        reason: String,
    },
    /// Giving up after this many failed connection attempts.
    Exhausted(usize),
    /// The app could not start.
    Activation(String),
}

impl core::fmt::Display for SessionError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Refused(e) => write!(f, "the server refused the registration: {e}"),
            Self::Kicked(reason) => write!(
                f,
                "the agent was kicked: {}",
                reason.as_deref().unwrap_or("no reason given")
            ),
            Self::Closed { code, reason } => {
                write!(
                    f,
                    "the server closed the connection with code {code}: {reason}"
                )
            }
            Self::Exhausted(n) => write!(f, "giving up after {n} failed connection attempts"),
            Self::Activation(e) => write!(f, "the agent could not start: {e}"),
        }
    }
}

/// What the driver has to do.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Open a connection, then [`Session::connected`] or [`Session::connect_failed`].
    Connect,
    /// Close the connection (if one is open); the session is done with it.
    Close,
    /// `INIT` arrived.
    Registered {
        agent: String,
        diagnostics: Vec<Diagnostic>,
    },
    /// Frames were dropped from memory: read the unacknowledged entries back
    /// from the local journal and hand them to [`Session::reloaded`].
    ReloadJournal,
    /// Start the app (startup hooks, `SESSION_INIT`, …), then
    /// [`Session::activated`]. Once per session.
    Activate,
    /// A server message for the app: task messages (`ASSIGN`, `CANCEL`,
    /// `INTERRUPT`, `PAUSE`, `RESUME`, `DECIDE`, `BLOK_REFUSED`; only once
    /// activated), `COLLECT`, answers to requests, …
    Message(ToAgent),
    /// Everything of `session` up to `pos` is persisted by the server.
    Acked { session: String, pos: u64 },
    /// A command about `task` that did not parse. What it asked for cannot be known: report
    /// the task as critical, and stop it if it runs. Unless it `assigns` the task, only for a
    /// task this agent has: of any other nothing is said, readable or not.
    MalformedCommand {
        task: String,
        assigns: bool,
        error: String,
    },
    /// The session is over; nothing else will happen.
    Ended(SessionError),
}

/// Activation happens once per session; until it is done, task messages wait.
enum Activation {
    NotStarted,
    Running(Vec<ToAgentFrame>),
    Done,
}

enum Phase {
    /// No connection; the next attempt is at `at`.
    Waiting {
        at: Duration,
    },
    /// The driver is opening a connection.
    Connecting,
    /// `REGISTER` sent; frames before `INIT` are held.
    Registering {
        early: Vec<ToAgentFrame>,
    },
    /// `INIT` arrived; waiting for the journal backlog.
    Reloading {
        early: Vec<ToAgentFrame>,
    },
    Live,
    Ended,
}

/// See the module docs.
pub struct Session {
    config: SessionConfig,
    phase: Phase,
    outbox: Outbox,
    activation: Activation,
    /// Frames of the connection itself (`REGISTER`, `HEARTBEAT_ANSWER`), sent before the outbox's.
    control: VecDeque<Envelope>,
    events: VecDeque<Event>,
    /// Failed attempts since the last connection that held.
    attempt: usize,
    /// When the current attempt started.
    attempt_started: Duration,
    last_inbound: Duration,
    rng: Rng,
    /// What the current connection's `REGISTER` named itself; its `INIT` says it again.
    nonce: Option<String>,
    /// The highest command position handed on (or held for the app) by this process.
    commands_seen: u64,
    /// The largest frame the server reads, if it said.
    max_frame_bytes: Option<u64>,
}

impl Session {
    /// A session that connects right away, keeping every unacknowledged frame in memory.
    pub fn new(config: SessionConfig) -> Self {
        Self::with_outbox(config, Outbox::new())
    }

    /// With `outbox`, e.g. one that may spill to a local journal ([`Outbox::with_limit`]).
    pub fn with_outbox(config: SessionConfig, outbox: Outbox) -> Self {
        let rng = Rng::new(config.seed);
        Self {
            config,
            phase: Phase::Waiting { at: Duration::ZERO },
            outbox,
            activation: Activation::NotStarted,
            control: VecDeque::new(),
            events: VecDeque::new(),
            attempt: 0,
            attempt_started: Duration::ZERO,
            last_inbound: Duration::ZERO,
            rng,
            nonce: None,
            commands_seen: 0,
            max_frame_bytes: None,
        }
    }

    pub fn session_id(&self) -> &str {
        &self.config.session_id
    }

    pub fn outbox(&self) -> &Outbox {
        &self.outbox
    }

    /// Start over at `now` (a driver that runs again after the session ended,
    /// or after it stopped mid-connect): connect at once with a fresh retry
    /// budget. What the outbox holds and the activation are kept.
    pub fn restart(&mut self, now: Duration) {
        self.outbox.detach();
        self.control.clear();
        self.events.clear();
        self.attempt = 0;
        self.phase = Phase::Waiting { at: now };
    }

    /// Whether the session ended for good.
    pub fn is_ended(&self) -> bool {
        matches!(self.phase, Phase::Ended)
    }

    /// Whether frames reach the server now (after `INIT`, until the connection drops).
    pub fn is_live(&self) -> bool {
        matches!(self.phase, Phase::Live)
    }

    /// A fresh message id.
    pub fn mint_id(&mut self) -> String {
        self.rng.uuid().to_string()
    }

    // ---------------------------------------------------------------- inputs

    /// The connection is open: register over it.
    ///
    /// `tasks` is every task the app holds, in whatever state (waiting, under way, ended and
    /// still remembered): the server ends as lost what it had under way for this process and
    /// does not find among them. The session adds what only it knows of: the assigns it holds
    /// for an app that is still starting, and the tasks whose end waits to be acknowledged.
    /// `None` says nothing, and the server asks about each task instead.
    pub fn connected(
        &mut self,
        now: Duration,
        token: String,
        declaration: AgentDeclaration,
        tasks: Option<Vec<String>>,
    ) {
        if !matches!(self.phase, Phase::Connecting) {
            return;
        }
        let tasks = tasks.map(|mut tasks| {
            if let Activation::Running(held) = &self.activation {
                tasks.extend(held.iter().filter_map(|frame| match &frame.message {
                    ToAgent::Assign(assign) => Some(assign.task.clone()),
                    _ => None,
                }));
            }
            tasks.extend(self.outbox.ended_tasks());
            tasks.sort();
            tasks.dedup();
            tasks
        });
        let nonce = self.mint_id();
        self.nonce = Some(nonce.clone());
        let register = FromAgent::Register {
            token,
            force: self.config.force,
            session_id: Some(self.config.session_id.clone()),
            features: vec![FEATURE_PROTOCOL_2.to_owned()],
            nonce: Some(nonce),
            commands_seen: self.commands_seen,
            sessions: self.outbox.sessions_owed(),
            tasks,
            declaration,
        };
        let id = self.mint_id();
        self.control.push_back(Envelope::with_id(id, register));
        self.last_inbound = now;
        self.phase = Phase::Registering { early: vec![] };
    }

    /// Opening the connection failed.
    pub fn connect_failed(&mut self, now: Duration, reason: &str) {
        if matches!(self.phase, Phase::Connecting) {
            self.dropped(now, reason);
        }
    }

    /// A text frame from the server.
    pub fn handle_text(&mut self, now: Duration, text: &str) {
        if !self.is_connected() {
            return;
        }
        self.last_inbound = now;
        let frame = match parse_to_agent_frame(text) {
            Ok(frame) => frame,
            Err((raw, error)) => {
                // Unreadable, but it arrived: a command is acknowledged like any other, or
                // the server would send it again on every connection.
                let pos = raw
                    .as_ref()
                    .and_then(|v| v.get("pos"))
                    .and_then(Value::as_u64);
                if pos.is_some_and(|pos| pos <= self.commands_seen) {
                    return self.ack_commands();
                }
                if self.passed_over(pos) {
                    self.ack_commands();
                }
                return self.reject_frame(raw, error);
            }
        };
        let ToAgentFrame { id, pos, message } = frame;
        match message {
            ToAgent::Heartbeat {} => {
                let id = self.mint_id();
                self.control
                    .push_back(Envelope::with_id(id, FromAgent::HeartbeatAnswer {}));
            }
            ToAgent::Init {
                agent,
                diagnostics,
                nonce,
                positions,
                limits,
                ..
            } => {
                if nonce.is_some() && nonce != self.nonce {
                    tracing::info!("ignoring the INIT of a connection that is gone");
                    return;
                }
                self.max_frame_bytes = limits.as_ref().map(|limits| limits.max_frame_bytes);
                if let Some(limits) = limits {
                    self.outbox.limit_window(limits.send_window as usize);
                }
                for (session, projected) in positions {
                    if projected > 0 {
                        self.outbox.journal_ack(&session, projected);
                    }
                }
                self.events
                    .push_back(Event::Registered { agent, diagnostics });
                let early = match core::mem::replace(&mut self.phase, Phase::Live) {
                    Phase::Registering { early } => early,
                    Phase::Reloading { early, .. } => early,
                    _ => vec![],
                };
                if self.outbox.needs_reload() {
                    self.phase = Phase::Reloading { early };
                    self.events.push_back(Event::ReloadJournal);
                } else {
                    self.go_live(early);
                }
            }
            ToAgent::ProtocolError { error } => self.end(SessionError::Refused(error)),
            ToAgent::Kick { reason } => {
                self.passed_over(pos);
                self.end(SessionError::Kicked(reason))
            }
            ToAgent::Bounce { duration } => {
                tracing::info!("server bounced the agent, reconnecting");
                // An order to leave has no position. A server from before that was settled
                // gives it one: seen here, or it would bounce this agent on every connection.
                self.passed_over(pos);
                self.attempt = 0;
                let delay = duration.map(Duration::from_secs).unwrap_or(BOUNCE_DELAY);
                self.disconnect(now + delay);
            }
            message => {
                let frame = ToAgentFrame { id, pos, message };
                match &mut self.phase {
                    Phase::Registering { early } | Phase::Reloading { early, .. } => {
                        early.push(frame)
                    }
                    _ => self.dispatch(frame),
                }
            }
        }
    }

    /// The server closed the connection.
    pub fn handle_close(&mut self, now: Duration, code: u16, reason: &str) {
        if !self.is_connected() {
            return;
        }
        if code == close_codes::BEFORE_REGISTRATION {
            tracing::info!("the server wants a fresh registration, reconnecting");
            self.attempt = 0;
            return self.disconnect(now + BOUNCE_DELAY);
        }
        if !close_codes::reconnects(code) {
            return self.end(SessionError::Closed {
                code,
                reason: reason.to_owned(),
            });
        }
        self.dropped(now, &format!("closed with code {code} {reason}"));
    }

    /// The connection broke (read or write error, the stream ended).
    pub fn handle_disconnect(&mut self, now: Duration, reason: &str) {
        if self.is_connected() {
            self.dropped(now, reason);
        }
    }

    /// Time passed: reconnect when the backoff is over, drop a silent connection.
    pub fn handle_timeout(&mut self, now: Duration) {
        match self.phase {
            Phase::Waiting { at } if now >= at => {
                self.phase = Phase::Connecting;
                self.attempt_started = now;
                self.events.push_back(Event::Connect);
            }
            _ if self.is_connected() && now >= self.last_inbound + self.config.idle_timeout => {
                self.dropped(now, "no frame from the server within the idle timeout");
            }
            _ => {}
        }
    }

    /// The entries [`Event::ReloadJournal`] asked for, or `None` if they could not be read.
    pub fn reloaded(&mut self, entries: Option<Vec<JournalEntry>>) {
        if let Some(entries) = entries {
            self.outbox.reload(entries);
        }
        if matches!(self.phase, Phase::Live) {
            // Read back for a window that had run dry.
            self.outbox.refill();
        }
        if let Phase::Reloading { .. } = self.phase {
            let Phase::Reloading { early } = core::mem::replace(&mut self.phase, Phase::Live)
            else {
                unreachable!()
            };
            self.go_live(early);
        }
    }

    /// The app started (or failed to): held assignments go out, or the session ends.
    pub fn activated(&mut self, result: Result<(), String>) {
        if self.is_ended() {
            return;
        }
        match result {
            Ok(()) => {
                if let Activation::Running(held) =
                    core::mem::replace(&mut self.activation, Activation::Done)
                {
                    for frame in held {
                        self.events.push_back(Event::Message(frame.message));
                    }
                }
            }
            Err(error) => {
                self.activation = Activation::Done;
                self.end(SessionError::Activation(error));
            }
        }
    }

    /// Queue an unnumbered message (a probe's, a state revision request) for the current connection.
    pub fn send(&mut self, message: FromAgent) {
        let id = self.mint_id();
        self.outbox.push(Envelope::with_id(id, message));
    }

    /// Queue a message the journal recorded as `entry`; kept until acknowledged.
    pub fn send_entry(&mut self, message: FromAgent, entry: &JournalEntry) {
        self.outbox.push_entry(message, entry);
    }

    // --------------------------------------------------------------- outputs

    /// The next frame to send on the open connection.
    pub fn poll_transmit(&mut self) -> Option<Envelope> {
        let envelope = self.control.pop_front().or_else(|| self.outbox.poll())?;
        Some(self.within_limits(envelope))
    }

    /// A numbered frame the server would not read (it would close the connection, on every
    /// connection) goes out as the end of its task, at the same position; one without a task
    /// (a state's) as a position to pass over.
    fn within_limits(&mut self, envelope: Envelope) -> Envelope {
        let (Some(max), Some(pos)) = (self.max_frame_bytes, envelope.pos) else {
            return envelope;
        };
        let size = to_text(&envelope).len() as u64;
        if size <= max {
            return envelope;
        }
        let error = format!(
            "a report of {size} bytes is larger than the {max} bytes the server reads; \
             store large values elsewhere and return a reference to them"
        );
        tracing::error!("{}", error);
        let task = envelope.message.task().map(str::to_owned);
        let message = match (task, &envelope.journal_session) {
            (Some(task), _) => {
                self.events
                    .push_back(Event::Message(ToAgent::Interrupt { task: task.clone() }));
                FromAgent::Critical { task, error }
            }
            (None, Some(session)) => {
                return Envelope::with_id(
                    envelope.id,
                    FromAgent::JournalSkip {
                        session: session.clone(),
                        first: pos,
                        last: pos,
                    },
                );
            }
            (None, None) => return envelope,
        };
        Envelope {
            message,
            ..envelope
        }
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// When to call [`Session::handle_timeout`] next.
    pub fn poll_timeout(&self) -> Option<Duration> {
        match self.phase {
            Phase::Waiting { at } => Some(at),
            _ if self.is_connected() => Some(self.last_inbound + self.config.idle_timeout),
            _ => None,
        }
    }

    // -------------------------------------------------------------- internal

    fn is_connected(&self) -> bool {
        matches!(
            self.phase,
            Phase::Registering { .. } | Phase::Reloading { .. } | Phase::Live
        )
    }

    /// After `INIT` (and the backlog): attach, re-send, activate once, then
    /// what arrived early.
    fn go_live(&mut self, early: Vec<ToAgentFrame>) {
        self.phase = Phase::Live;
        self.outbox.attach();
        self.outbox.resend_unacked();
        if matches!(self.activation, Activation::NotStarted) {
            self.activation = Activation::Running(vec![]);
            self.events.push_back(Event::Activate);
        }
        for message in early {
            self.dispatch(message);
        }
    }

    /// A position nothing is handed on for (an order to leave an older server numbered, a
    /// command that could not be read) counts as seen, so it is not sent again. Only while
    /// live: before that, earlier commands still wait to be handed on, and must not be
    /// taken for handled. Whether it was counted.
    fn passed_over(&mut self, pos: Option<u64>) -> bool {
        match pos {
            Some(pos) if matches!(self.phase, Phase::Live) && pos > self.commands_seen => {
                self.commands_seen = pos;
                true
            }
            _ => false,
        }
    }

    /// Hand a frame on. A command is handed on once per position and acknowledged: the
    /// server sends it again when it cannot know it arrived.
    fn dispatch(&mut self, frame: ToAgentFrame) {
        if let Some(pos) = frame.pos {
            if pos <= self.commands_seen {
                tracing::debug!("command {} was handled before; acknowledging it again", pos);
                return self.ack_commands();
            }
            // Held for the app (until it is activated) counts: what is held is kept across
            // connections and handed on in order.
            self.commands_seen = pos;
            self.ack_commands();
        }
        match frame.message {
            message if is_for_tasks(&message) => {
                let frame = ToAgentFrame {
                    id: frame.id,
                    pos: frame.pos,
                    message,
                };
                match &mut self.activation {
                    Activation::Done => self.events.push_back(Event::Message(frame.message)),
                    Activation::Running(held) => held.push(frame),
                    // Cannot happen (task messages come after INIT), but never lose one.
                    Activation::NotStarted => self.activation = Activation::Running(vec![frame]),
                }
            }
            ToAgent::JournalAck {
                journal_session,
                through,
            } => {
                self.outbox.journal_ack(&journal_session, through);
                self.events.push_back(Event::Acked {
                    session: journal_session,
                    pos: through,
                });
                // The window has room that only the local journal can fill.
                if matches!(self.phase, Phase::Live) && self.outbox.starved() {
                    self.events.push_back(Event::ReloadJournal);
                }
            }
            ToAgent::JournalNack {
                journal_session,
                expected,
            } => {
                if let Some((first, last)) = self.outbox.nack(&journal_session, expected) {
                    tracing::error!(
                        "the reports {}..={} of session {} are no longer held and cannot be sent again",
                        first,
                        last,
                        journal_session
                    );
                    let id = self.mint_id();
                    // Ahead of the resend: the control frames go out first.
                    self.control.push_back(Envelope::with_id(
                        id,
                        FromAgent::JournalSkip {
                            session: journal_session,
                            first,
                            last,
                        },
                    ));
                }
                // What was asked for is in the local journal only: read it back first.
                if matches!(self.phase, Phase::Live) && self.outbox.starved() {
                    self.events.push_back(Event::ReloadJournal);
                }
            }
            // An assign still held for the app to start is known, and waiting: said here,
            // as the app (which would say "unknown", and lose the task) has not seen it.
            ToAgent::Inquire { task, request } if self.holds_assign(&task) => {
                let id = self.mint_id();
                self.control.push_back(Envelope::with_id(
                    id,
                    FromAgent::InquiryAnswer {
                        task,
                        status: TaskStatus::Waiting,
                        request,
                        step: None,
                        reported_at: None,
                        progress: None,
                        message: None,
                    },
                ));
            }
            ToAgent::Unknown => tracing::debug!("ignoring an unsupported message"),
            other => self.events.push_back(Event::Message(other)),
        }
    }

    /// Whether an `ASSIGN` for `task` waits for the app to be activated.
    fn holds_assign(&self, task: &str) -> bool {
        match &self.activation {
            Activation::Running(held) => held.iter().any(
                |frame| matches!(&frame.message, ToAgent::Assign(assign) if assign.task == task),
            ),
            _ => false,
        }
    }

    /// One cumulative `COMMAND_ACK` waiting to go out: a newer position replaces an older one.
    fn ack_commands(&mut self) {
        let through = self.commands_seen;
        for envelope in self.control.iter_mut() {
            if let FromAgent::CommandAck { through: pending } = &mut envelope.message {
                *pending = through;
                return;
            }
        }
        let id = self.mint_id();
        self.control
            .push_back(Envelope::with_id(id, FromAgent::CommandAck { through }));
    }

    /// A frame that did not parse. A command about a task is answered with the task's end, so
    /// the caller is not left waiting; anything else is logged.
    fn reject_frame(&mut self, raw: Option<Value>, error: serde_json::Error) {
        let named = |key: &str| raw.as_ref()?.get(key)?.as_str();
        match (named("type"), named("task")) {
            (
                Some(
                    kind @ ("ASSIGN" | "CANCEL" | "INTERRUPT" | "PAUSE" | "RESUME" | "DECIDE"
                    | "BLOK_REFUSED"),
                ),
                Some(task),
            ) => self.events.push_back(Event::MalformedCommand {
                task: task.to_owned(),
                assigns: kind == "ASSIGN",
                error: format!("malformed {kind}: {error}"),
            }),
            _ => tracing::warn!("could not parse a server frame: {}", error),
        }
    }

    /// Leave the connection and wait until `at`.
    fn disconnect(&mut self, at: Duration) {
        self.outbox.detach();
        self.control.clear();
        self.events.push_back(Event::Close);
        self.phase = Phase::Waiting { at };
    }

    /// The connection (or the attempt) failed: back off, or give up.
    fn dropped(&mut self, now: Duration, reason: &str) {
        tracing::warn!("agent connection lost: {}", reason);
        let policy = &self.config.policy;
        if now.saturating_sub(self.attempt_started) >= policy.reset_after {
            self.attempt = 0;
        }
        self.attempt += 1;
        if policy.max_retries.is_some_and(|max| self.attempt > max) {
            return self.end(SessionError::Exhausted(self.attempt - 1));
        }
        let sample = self.rng.jitter();
        let delay = self.config.policy.delay_for(self.attempt, sample);
        tracing::info!("reconnecting in {:?} (attempt {})", delay, self.attempt);
        self.disconnect(now + delay);
    }

    fn end(&mut self, error: SessionError) {
        if self.is_ended() {
            return;
        }
        self.outbox.detach();
        self.control.clear();
        self.events.push_back(Event::Close);
        self.events.push_back(Event::Ended(error));
        self.phase = Phase::Ended;
    }
}

/// Messages the app's tasks act on: held until activation, in order.
fn is_for_tasks(message: &ToAgent) -> bool {
    matches!(
        message,
        ToAgent::Assign(_)
            | ToAgent::Cancel { .. }
            | ToAgent::Interrupt { .. }
            | ToAgent::Pause { .. }
            | ToAgent::Resume { .. }
            | ToAgent::Decide { .. }
            | ToAgent::BlokRefused { .. }
    )
}

/// An envelope as a text frame.
pub fn to_text(envelope: &Envelope) -> String {
    serde_json::to_string(envelope).unwrap_or_default()
}
