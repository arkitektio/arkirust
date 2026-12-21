//! The websocket close codes of the agent protocol, and what an agent does after each. The one
//! table for every client: `tests/fixtures/close_codes.json` is it for those not in Rust.

/// The server is restarting (RFC 6455's "service restart").
pub const SERVER_RESTARTING: u16 = 1012;
/// The agent was not heard from in time.
pub const HEARTBEAT_NOT_RESPONDED: u16 = 3001;
/// A frame was not JSON.
pub const INVALID_JSON: u16 = 3002;
/// A frame did not match the schema: the two are written against different protocols.
pub const SCHEMA_MISMATCH: u16 = 3003;
/// A frame came before `REGISTER` was through.
pub const BEFORE_REGISTRATION: u16 = 3004;
/// Trouble on the server's side (its database, its redis, a full queue).
pub const TRANSPORT_FAILED: u16 = 3005;
pub const BLOCKED: u16 = 4003;
/// Another connection is live and `force` was not set.
pub const ALREADY_CONNECTED: u16 = 4004;
/// A newer connection took over.
pub const REPLACED: u16 = 4005;
/// What `REGISTER` declared was refused; a `PROTOCOL_ERROR` before the close says why.
pub const REGISTRATION_REJECTED: u16 = 4006;

/// Every code, and whether the agent connects again after it.
pub const CLOSE_CODES: [(u16, bool); 10] = [
    (SERVER_RESTARTING, true),
    (HEARTBEAT_NOT_RESPONDED, true),
    (INVALID_JSON, false),
    (SCHEMA_MISMATCH, false),
    (BEFORE_REGISTRATION, true),
    (TRANSPORT_FAILED, true),
    (BLOCKED, false),
    (ALREADY_CONNECTED, false),
    (REPLACED, false),
    (REGISTRATION_REJECTED, false),
];

/// Whether an agent closed with `code` connects again. A code that is not in the table (a
/// proxy's, the network's) says nothing about the agent: it does.
pub fn reconnects(code: u16) -> bool {
    CLOSE_CODES
        .iter()
        .find(|(known, _)| *known == code)
        .is_none_or(|(_, again)| *again)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{collections::BTreeMap, string::String};

    #[test]
    fn the_shared_table_is_this_one() {
        let shared: BTreeMap<String, bool> =
            serde_json::from_str(include_str!("../tests/fixtures/close_codes.json")).unwrap();
        assert_eq!(shared.len(), CLOSE_CODES.len());
        for (code, again) in shared {
            assert_eq!(reconnects(code.parse().unwrap()), again, "{code}");
        }
        assert!(reconnects(1006));
    }
}
