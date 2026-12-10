//! Socket-owned ordered sessions and the mutually authenticated handshake.
//!
//! The handshake signs both ends' heads with their Ed25519 node identities.
//! Each end's challenge is a fresh X25519 public key; the shared secret and a
//! hash of the full transcript derive one HMAC-SHA256 key per direction, and
//! every later head on the socket carries a MAC under its sender's key.

use crate::*;
use aws_lc_rs::{agreement, hkdf, hmac};
use http1::connection::{ConnectionLease, HttpIo};
use racer_io::Scope;
use zeroize::Zeroizing;

const SESSION_TARGET: &str = "/racer/peer/v1/session";
const SESSION_DOMAIN: &[u8] = b"racer-peer-v6/session\0";

/// Application hooks needed by the generic handshake driver.
pub trait Context: http1::connection::Context {
    /// Borrow the socket-owned session slot.
    fn session(state: &Self::State) -> Option<&Session>;

    /// Borrow the socket-owned session slot for one-time installation.
    fn session_mut(state: &mut Self::State) -> &mut Option<Session>;

    /// Preserve parent cancellation and shorten its deadline to at most five seconds.
    fn handshake_scope(parent: &Self::Scope) -> std::result::Result<Self::Scope, Self::Error>;
}

/// Never cloned, reset, or detached from its socket; idle pooling moves this value.
///
/// ```compile_fail
/// fn duplicate(session: &peer_wire::Session) -> peer_wire::Session {
///     session.clone()
/// }
/// ```
pub struct Session {
    state: SessionState,
}

/// Session state is only exposed by the optional adapter test helpers.
pub struct SessionState {
    /// Local identity and clock.
    pub signatures: Rc<Signatures>,

    /// Authenticated immediate peer.
    pub peer: Peer,

    /// Handshake transcript hash, read by test helpers.
    #[cfg_attr(not(any(test, feature = "test-util")), allow(dead_code))]
    pub id: [u8; 32],

    /// HMAC key for heads this end sends.
    send: hmac::Key,

    /// HMAC key for heads this end receives.
    receive: hmac::Key,

    /// Last emitted sequence.
    pub tx: u64,

    /// Last admitted sequence.
    pub rx: u64,

    /// MAC of the last head this end sent; the peer's next head must cover it.
    pub sent: [u8; 32],

    /// MAC of the last head this end admitted; this end's next head covers it.
    pub received: [u8; 32],

    /// Monotonic expiry.
    pub expires: std::time::Instant,

    /// The peer's last handshake signature, verified again when trust rotates.
    proof: Proof,

    /// Trust roots the peer's identity was last verified under.
    roots: std::cell::RefCell<Arc<Vec<Vec<u8>>>>,
}

/// A verified handshake signature retained for trust rotation.
pub(crate) struct Proof {
    pub(crate) signer: NodeId,
    pub(crate) chain: Arc<Chain>,
    pub(crate) base: Vec<u8>,
    pub(crate) signature: Vec<u8>,
}

impl Proof {
    fn from_head(head: &MessageHead) -> Result<Self> {
        Ok(Self {
            signer: node_field(head, "racer-signer")?,
            chain: Chain::decode(&decode_binary(
                field(head, "racer-certificates")?.as_bytes(),
            )?)?,
            base: signature_base(head)?,
            signature: signature(head)?,
        })
    }
}

#[cfg(any(test, feature = "test-util"))]
impl std::ops::Deref for Session {
    type Target = SessionState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

#[cfg(any(test, feature = "test-util"))]
impl std::ops::DerefMut for Session {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

/// Directional HMAC-SHA256 keys of one session: client to server, then
/// server to client. Zeroized on drop.
type Keys = Zeroizing<([u8; 32], [u8; 32])>;

impl Session {
    fn new(
        signatures: Rc<Signatures>,
        peer: Peer,
        proof: Proof,
        id: [u8; 32],
        keys: &Keys,
        client: bool,
    ) -> Result<Self> {
        let roots = signatures.trust_roots()?;
        let (send, receive) = if client {
            (&keys.0, &keys.1)
        } else {
            (&keys.1, &keys.0)
        };
        Ok(Self {
            state: SessionState {
                peer,
                id,
                send: hmac::Key::new(hmac::HMAC_SHA256, send),
                receive: hmac::Key::new(hmac::HMAC_SHA256, receive),
                tx: 0,
                rx: 0,
                sent: [0; 32],
                received: [0; 32],
                expires: signatures.ctx().clock.now() + Duration::from_secs(3600),
                proof,
                roots: std::cell::RefCell::new(roots),
                signatures,
            },
        })
    }

    /// Return the authenticated immediate peer.
    pub fn peer(&self) -> &NodeId {
        self.state.peer.node()
    }

    /// Fail closed on expiry, so pooled reuse reconnects instead, and when
    /// the peer's identity no longer verifies under rotated trust roots.
    fn check(&self) -> Result<()> {
        let state = &self.state;
        if state.signatures.ctx().clock.now() >= state.expires {
            return Err(Error::DeadlineExceeded);
        }
        let roots = state
            .signatures
            .trust_roots()
            .map_err(|_| Error::Unauthorized)?;
        if !Arc::ptr_eq(&roots, &state.roots.borrow()) {
            state
                .signatures
                .reverify(&state.proof)
                .map_err(|_| Error::Unauthorized)?;
            *state.roots.borrow_mut() = roots;
        }
        Ok(())
    }

    /// Authenticate the next outgoing head, advancing only after success.
    ///
    /// The MAC covers the head's start line and every field in order, this
    /// head's sequence number, and the MAC of the last head admitted from the
    /// peer, so a response is bound to the request it answers. Like the
    /// sequence number, a send that fails after this point leaves the
    /// connection unusable, never reused.
    pub fn authenticate(&mut self, mut head: MessageHead) -> Result<MessageHead> {
        self.check()?;
        if head.headers.iter().any(|h| is_auth_field(&h.name)) {
            return Err(Error::Unauthorized);
        }
        let next = self.state.tx.checked_add(1).ok_or(Error::Replay)?;
        push(&mut head, "racer-sequence", next);
        let tag = mac_input(next, &self.state.received, &head)
            .map(|input| hmac::sign(&self.state.send, &input))?;
        let tag: [u8; 32] = tag.as_ref().try_into().map_err(|_| Error::Unauthorized)?;
        push_binary(&mut head, "racer-mac", &tag);
        self.state.tx = next;
        self.state.sent = tag;
        Ok(head)
    }

    /// Authenticate and admit exactly the next head before exposing its fields.
    pub fn admit(&mut self, mut head: MessageHead) -> Result<MessageHead> {
        self.check()?;
        let tag = decode_binary(head.unique("racer-mac")?.ok_or(Error::Unauthorized)?)?;
        head.headers
            .retain(|h| !h.name.eq_ignore_ascii_case("racer-mac"));
        let tag: [u8; 32] = tag.try_into().map_err(|_| Error::Unauthorized)?;
        let sequence = number(&head, "racer-sequence")?;
        hmac::verify(
            &self.state.receive,
            &mac_input(sequence, &self.state.sent, &head)?,
            &tag,
        )
        .map_err(|_| Error::Unauthorized)?;
        let next = self.state.rx.checked_add(1).ok_or(Error::Replay)?;
        if sequence != next {
            return Err(Error::Replay);
        }
        head.headers.retain(|h| !is_auth_field(&h.name));
        self.state.rx = next;
        self.state.received = tag;
        Ok(head)
    }
}

impl Carrier for Session {
    fn attribute(&self, signer: &NodeId) -> Option<Peer> {
        (signer == self.state.peer.node()).then(|| self.state.peer.clone())
    }
}

const MAC_DOMAIN: &[u8] = b"racer-peer-v6/head\0";

/// Unambiguous MAC input: domain, sequence, the peer MAC this head answers,
/// the start line, then every field in order with length-prefixed name and
/// value. Names keep their case; any change to the head changes the input.
fn mac_input(sequence: u64, bound: &[u8; 32], head: &MessageHead) -> Result<Vec<u8>> {
    fn put(out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
        let len = u32::try_from(bytes.len()).map_err(|_| Error::HeaderTooLarge)?;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(bytes);
        Ok(())
    }
    let mut out = Vec::with_capacity(
        96 + head
            .headers
            .iter()
            .map(|h| h.name.len() + h.value.len() + 8)
            .sum::<usize>(),
    );
    out.extend_from_slice(MAC_DOMAIN);
    out.extend_from_slice(&sequence.to_be_bytes());
    out.extend_from_slice(bound);
    match &head.start {
        StartLine::Request { method, target } => {
            out.push(0);
            put(&mut out, method.as_bytes())?;
            put(&mut out, target.as_bytes())?;
        }
        StartLine::Response { status } => {
            out.push(1);
            out.extend_from_slice(&status.to_be_bytes());
        }
    }
    for h in &head.headers {
        put(&mut out, h.name.as_bytes())?;
        put(&mut out, &h.value)?;
    }
    Ok(out)
}

/// Install once on a live exclusive lease, marking the handshake as unfinished I/O.
pub fn install_session<C: Context>(
    connection: &mut ConnectionLease<C>,
    session: Session,
) -> std::result::Result<(), C::Error>
where
    C::Error: From<Error>,
{
    if C::session(connection.state()).is_some() || connection.closing() {
        return Err(Error::Unauthorized.into());
    }
    *C::session_mut(connection.state_mut()) = Some(session);
    connection.begin_io();
    Ok(())
}

/// Authenticate a new outbound connection or validate its existing pooled session.
pub async fn connect<C: Context>(
    io: &HttpIo<C>,
    mut connection: ConnectionLease<C>,
    signatures: Rc<Signatures>,
    peer: &NodeId,
    parent: &C::Scope,
) -> std::result::Result<ConnectionLease<C>, C::Error>
where
    C::Error: From<Error>,
{
    parent.check()?;
    if let Some(session) = C::session(connection.state()) {
        if let Err(error) = session.check() {
            connection.poison();
            return Err(error.into());
        }
        if session.peer() != peer {
            connection.poison();
            return Err(Error::Unauthorized.into());
        }
        return Ok(connection);
    }
    let scope = C::handshake_scope(parent)?;
    let io = &io.capped(65536);
    let (private, a) = ephemeral(&signatures.ctx().rng)?;
    let response = io
        .exchange_head(
            connection,
            session_head(&signatures, peer, "hello", &a, &[0; 32], false)?,
            &scope,
        )
        .await?;
    // A listener with no peer ingress slot answers the overload head instead of a challenge
    // and closes the connection: fail `Overloaded` so the sender asks elsewhere.
    if crate::is_overloaded(&response.value) {
        let mut connection = response.connection;
        connection.poison();
        return Err(Error::Runtime(racer_io::Error::Overloaded).into());
    }
    let (_, echoed, b) =
        verify_session(&signatures, &response.value, Some(peer), "challenge", true)?;
    drop(response.value);
    if echoed != a || b == [0; 32] {
        return Err(Error::Unauthorized.into());
    }
    connection = response.connection;
    connection.next_round()?;
    let finish = session_head(&signatures, peer, "finish", &a, &b, false)?;
    let response = io.exchange_head(connection, finish, &scope).await?;
    let (remote, echoed, server) =
        verify_session(&signatures, &response.value, Some(peer), "ready", true)?;
    let proof = Proof::from_head(&response.value)?;
    drop(response.value);
    if echoed != a || server != b {
        return Err(Error::Unauthorized.into());
    }
    scope.check()?;
    let id = transcript(signatures.node(), peer, &a, &b);
    let keys = keys(&*agree(&private, &b)?, &id)?;
    connection = response.connection;
    connection.next_round()?;
    install_session(
        &mut connection,
        Session::new(signatures.clone(), remote, proof, id, &keys, true)?,
    )?;
    Ok(connection)
}

/// Authenticate an inbound connection before installing its replay state.
pub async fn accept<C: Context>(
    io: &HttpIo<C>,
    mut connection: ConnectionLease<C>,
    signatures: Rc<Signatures>,
    parent: &C::Scope,
) -> std::result::Result<ConnectionLease<C>, C::Error>
where
    C::Error: From<Error>,
{
    parent.check()?;
    if let Some(session) = C::session(connection.state()) {
        if let Err(error) = session.check() {
            connection.poison();
            return Err(error.into());
        }
        return Ok(connection);
    }
    let scope = C::handshake_scope(parent)?;
    let io = &io.capped(65536);
    let incoming = io.receive_head(connection, &scope).await?;
    scope.check()?;
    let (peer, a, zero) = verify_session(&signatures, &incoming.value, None, "hello", false)?;
    drop(incoming.value);
    if a == [0; 32] || zero != [0; 32] {
        return Err(Error::Unauthorized.into());
    }
    scope.check()?;
    let (private, b) = ephemeral(&signatures.ctx().rng)?;
    connection = io
        .send_head(
            incoming.connection,
            session_head(&signatures, peer.node(), "challenge", &a, &b, true)?,
            &scope,
        )
        .await?
        .connection;
    connection.next_round()?;
    let incoming = io.receive_head(connection, &scope).await?;
    scope.check()?;
    let (_, echoed, remote) = verify_session(
        &signatures,
        &incoming.value,
        Some(peer.node()),
        "finish",
        false,
    )?;
    let proof = Proof::from_head(&incoming.value)?;
    drop(incoming.value);
    if echoed != a || remote != b {
        return Err(Error::Unauthorized.into());
    }
    scope.check()?;
    let id = transcript(peer.node(), signatures.node(), &a, &b);
    let keys = keys(&*agree(&private, &a)?, &id)?;
    let ready = session_head(&signatures, peer.node(), "ready", &a, &b, true)?;
    connection = io
        .send_head(incoming.connection, ready, &scope)
        .await?
        .connection;
    scope.check()?;
    connection.next_round()?;
    install_session(
        &mut connection,
        Session::new(signatures, peer, proof, id, &keys, false)?,
    )?;
    Ok(connection)
}

fn session_array<const N: usize>(head: &MessageHead, name: &str) -> Result<[u8; N]> {
    decode_binary(field(head, name)?.as_bytes())?
        .try_into()
        .map_err(|_| Error::Unauthorized)
}

fn signature(head: &MessageHead) -> Result<Vec<u8>> {
    let value = field(head, "signature")?;
    let value = value
        .strip_prefix("racer=:")
        .and_then(|v| v.strip_suffix(':'))
        .ok_or(Error::Unauthorized)?;
    decode_binary(value.as_bytes())
}

fn random(rng: &racer_io::Rng) -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    rng.fill(&mut bytes).map_err(|_| Error::Unavailable)?;
    Ok(bytes)
}

/// A fresh X25519 key from the worker's entropy, and its public key, which is
/// also this end's handshake challenge.
fn ephemeral(rng: &racer_io::Rng) -> Result<(agreement::PrivateKey, [u8; 32])> {
    let seed = Zeroizing::new(random(rng)?);
    let private = agreement::PrivateKey::from_private_key(&agreement::X25519, &*seed)
        .map_err(|_| Error::Unavailable)?;
    let public = private
        .compute_public_key()
        .map_err(|_| Error::Unavailable)?
        .as_ref()
        .try_into()
        .map_err(|_| Error::Unavailable)?;
    Ok((private, public))
}

/// X25519 with the peer's challenge. A low-order peer key fails here. The
/// shared secret is zeroized on drop.
fn agree(private: &agreement::PrivateKey, peer: &[u8; 32]) -> Result<Zeroizing<[u8; 32]>> {
    agreement::agree(
        private,
        agreement::UnparsedPublicKey::new(&agreement::X25519, peer),
        Error::Unauthorized,
        |secret| {
            let secret =
                Zeroizing::new(<[u8; 32]>::try_from(secret).map_err(|_| Error::Unauthorized)?);
            if *secret == [0; 32] {
                return Err(Error::Unauthorized);
            }
            Ok(secret)
        },
    )
}

/// Hash of everything both ends signed: protocol label and version, both
/// identities, and both challenges, which are the ephemeral public keys.
fn transcript(client: &NodeId, server: &NodeId, a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(SESSION_DOMAIN);
    h.update(VERSION.as_bytes());
    h.update(b"\0");
    for node in [client, server] {
        h.update((node.0.len() as u32).to_be_bytes());
        h.update(node.0.as_bytes());
    }
    h.update(a);
    h.update(b);
    h.finalize().into()
}

struct KeyLength;

impl hkdf::KeyType for KeyLength {
    fn len(&self) -> usize {
        32
    }
}

/// HKDF-SHA256 over the shared secret, salted with the transcript hash.
fn keys(secret: &[u8; 32], transcript: &[u8; 32]) -> Result<Keys> {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, transcript).extract(secret);
    let mut keys = Zeroizing::new(([0; 32], [0; 32]));
    let (client, server) = &mut *keys;
    for (label, key) in [
        (&b"racer-peer-v6 client to server"[..], client),
        (&b"racer-peer-v6 server to client"[..], server),
    ] {
        prk.expand(&[label], KeyLength)
            .and_then(|okm| okm.fill(key))
            .map_err(|_| Error::Unauthorized)?;
    }
    Ok(keys)
}

fn session_head(
    signatures: &Signatures,
    peer: &NodeId,
    phase: &str,
    a: &[u8; 32],
    b: &[u8; 32],
    response: bool,
) -> Result<MessageHead> {
    let mut h = MessageHead {
        start: if response {
            StartLine::Response { status: 200 }
        } else {
            StartLine::Request {
                method: "POST".into(),
                target: SESSION_TARGET.into(),
            }
        },
        headers: vec![],
    };
    if !response {
        push(&mut h, "host", "");
    }
    push(&mut h, "content-length", 0);
    push(&mut h, "racer-receiver", &peer.0);
    push(&mut h, "racer-handshake", phase);
    push_binary(&mut h, "racer-client-challenge", a);
    push_binary(&mut h, "racer-server-challenge", b);
    signatures.sign_handshake(h)
}

/// Verified handshake peer and its client and server challenges.
type Handshake = (Peer, [u8; 32], [u8; 32]);

fn verify_session(
    signatures: &Signatures,
    h: &MessageHead,
    peer: Option<&NodeId>,
    phase: &str,
    response: bool,
) -> Result<Handshake> {
    let chain = Chain::decode(&decode_binary(field(h, "racer-certificates")?.as_bytes())?)?;
    let verified = signatures.verify_handshake(h, &signature(h)?, &chain)?;
    if receiver(h)? != *signatures.node() {
        return Err(Error::Unauthorized);
    }
    let start = if response {
        matches!(h.start, StartLine::Response { status: 200 })
    } else {
        matches!(&h.start, StartLine::Request { method, target } if method == "POST" && target == SESSION_TARGET)
    };
    if !start
        || h.content_length()? != Some(0)
        || field(h, "racer-handshake")? != phase
        || peer.is_some_and(|p| p != verified.node())
    {
        return Err(Error::Unauthorized);
    }
    for field in &h.headers {
        let name = field.name.to_ascii_lowercase();
        if !is_auth_field(&name)
            && !matches!(
                name.as_str(),
                "host"
                    | "content-length"
                    | "racer-handshake"
                    | "racer-client-challenge"
                    | "racer-server-challenge"
            )
        {
            return Err(Error::Unauthorized);
        }
    }
    Ok((
        Peer::new(verified.node().clone()),
        session_array(h, "racer-client-challenge")?,
        session_array(h, "racer-server-challenge")?,
    ))
}

#[cfg(any(test, feature = "test-util"))]
pub mod test_util {
    use super::*;

    /// Create deterministic socket state for adapter fault-injection tests.
    /// Both ends given the same `id` derive the same keys; direction 0 is the
    /// client.
    pub fn session(
        signatures: Rc<Signatures>,
        peer: &Signatures,
        id: [u8; 32],
        direction: u8,
    ) -> Session {
        let keys = super::keys(&id, &id).unwrap();
        Session::new(
            signatures.clone(),
            Peer::new(peer.node().clone()),
            proof(peer, signatures.node()),
            id,
            &keys,
            direction == 0,
        )
        .unwrap()
    }

    /// A handshake signature by `signer` addressed to `receiver`.
    pub(crate) fn proof(signer: &Signatures, receiver: &NodeId) -> Proof {
        let head =
            super::session_head(signer, receiver, "ready", &[1; 32], &[2; 32], true).unwrap();
        Proof::from_head(&head).unwrap()
    }

    /// Generate one challenge from operating-system entropy.
    pub fn random() -> Result<[u8; 32]> {
        super::random(&racer_io::Rng::os())
    }

    /// Reconstruct the challenge transcript for regression assertions.
    pub fn transcript(client: &NodeId, server: &NodeId, a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
        super::transcript(client, server, a, b)
    }

    /// Construct one signed handshake fixture.
    pub fn session_head(
        signatures: &Signatures,
        peer: &NodeId,
        phase: &str,
        a: &[u8; 32],
        b: &[u8; 32],
        response: bool,
    ) -> Result<MessageHead> {
        super::session_head(signatures, peer, phase, a, b, response)
    }

    /// Verify one signed handshake fixture.
    pub fn verify_session(
        signatures: &Signatures,
        head: MessageHead,
        peer: Option<&NodeId>,
        phase: &str,
        response: bool,
    ) -> Result<(NodeId, [u8; 32], [u8; 32])> {
        super::verify_session(signatures, &head, peer, phase, response)
            .map(|(n, a, b)| (n.node().clone(), a, b))
    }
}

#[cfg(test)]
mod handshake_tests;

#[cfg(test)]
mod tests;
