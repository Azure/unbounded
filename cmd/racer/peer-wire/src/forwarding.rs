//! Canonical route state of a direct exchange.

use crate::*;

/// Validated route fields, independent of application topology and request types.
#[derive(PartialEq, Eq)]
pub struct RouteState {
    membership: u64,

    request: String,

    attempt: String,

    destination: NodeId,

    /// Remaining authenticated origin-attempt ceiling.
    pub attempts: u32,

    /// Original absolute authority deadline in milliseconds.
    pub deadline: u64,
}

impl RouteState {
    /// Parse canonical fields and reject invalid identifiers.
    pub fn from_head(head: &MessageHead) -> Result<Self> {
        let state = Self {
            membership: number(head, "racer-route-membership")?,
            request: field(head, "racer-route-request")?,
            attempt: field(head, "racer-route-attempt")?,
            destination: node_field(head, "racer-route-destination")?,
            attempts: number(head, "racer-route-attempts")?
                .try_into()
                .map_err(|_| Error::Unauthorized)?,
            deadline: number(head, "racer-route-deadline")?,
        };
        if state.membership == 0
            || decode_binary(state.request.as_bytes())?.len() != 16
            || decode_binary(state.attempt.as_bytes())?.len() != 16
        {
            return Err(Error::Unauthorized);
        }
        Ok(state)
    }

    /// The node the exchange is addressed to.
    pub fn destination(&self) -> &NodeId {
        &self.destination
    }
}
