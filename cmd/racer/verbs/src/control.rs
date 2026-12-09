//! Fixed-size in-band control message codec (v1, 64 bytes, network order).
//!
//! The only in-band messages are `Hello` and `Close`: RDMA writes carry
//! their destination in the signed HTTP grant, so there is no grant,
//! release, or credit traffic on the link.
//! Decoding is strict: any malformed message is an error, and the caller
//! breaks the link.
//!
//! Layout:
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 1 | version = 1 |
//! | 1 | 1 | kind: 4 Close, 5 Hello |
//! | 2 | 2 | reserved, zero |
//! | 4 | 4 | reserved, zero |
//! | 8 | 8 | link id |
//! | 16 | 48 | reserved, zero |

/// Size of every control message on the wire.
pub const CONTROL_LEN: usize = 64;
/// The only supported wire version.
pub const CONTROL_VERSION: u8 = 1;

const KIND_CLOSE: u8 = 4;
const KIND_HELLO: u8 = 5;

/// Message body by kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlKind {
    /// Orderly link close.
    Close,

    /// Initiator's first message, which makes the responder ready.
    Hello,
}

/// A decoded control message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlMessage {
    /// Link id agreed in the handshake.
    pub link_id: u64,
    pub kind: ControlKind,
}

/// Why a control message was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlError {
    Length(usize),
    Version(u8),
    Kind(u8),
    /// Byte offset of the first nonzero reserved byte.
    Reserved(usize),
    LinkId(u64),
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Length(n) => write!(f, "control message length {n}, want {CONTROL_LEN}"),
            Self::Version(v) => write!(f, "control message version {v} unsupported"),
            Self::Kind(k) => write!(f, "control message kind {k} unknown"),
            Self::Reserved(o) => write!(f, "control message reserved byte {o} nonzero"),
            Self::LinkId(id) => write!(f, "control message link id {id:#x} mismatch"),
        }
    }
}

impl std::error::Error for ControlError {}

impl ControlMessage {
    /// Encode to the fixed wire layout. Does not validate; callers construct
    /// valid messages, and `decode` on the peer enforces the rules.
    pub fn encode(&self) -> [u8; CONTROL_LEN] {
        let mut b = [0u8; CONTROL_LEN];
        b[0] = CONTROL_VERSION;
        b[1] = match self.kind {
            ControlKind::Close => KIND_CLOSE,
            ControlKind::Hello => KIND_HELLO,
        };
        b[8..16].copy_from_slice(&self.link_id.to_be_bytes());
        b
    }

    /// Decode and validate. `bytes` is the received payload (its length is the
    /// completion's `byte_len`).
    pub fn decode(bytes: &[u8], link_id: u64) -> Result<Self, ControlError> {
        let b: &[u8; CONTROL_LEN] = bytes
            .try_into()
            .map_err(|_| ControlError::Length(bytes.len()))?;

        if b[0] != CONTROL_VERSION {
            return Err(ControlError::Version(b[0]));
        }

        let kind = match b[1] {
            KIND_CLOSE => ControlKind::Close,
            KIND_HELLO => ControlKind::Hello,
            kind => return Err(ControlError::Kind(kind)),
        };

        for range in [2..4, 4..8, 16..64] {
            if let Some(i) = range.clone().find(|&i| b[i] != 0) {
                return Err(ControlError::Reserved(i));
            }
        }

        let got_link = u64_at(b, 8);
        if got_link != link_id {
            return Err(ControlError::LinkId(got_link));
        }

        Ok(Self { link_id, kind })
    }
}

fn u64_at(b: &[u8; CONTROL_LEN], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_be_bytes(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: u64 = 0x0102_0304_0506_0708;

    fn close() -> ControlMessage {
        ControlMessage {
            link_id: LINK,
            kind: ControlKind::Close,
        }
    }

    #[test]
    fn round_trip_close() {
        let m = close();
        assert_eq!(ControlMessage::decode(&m.encode(), LINK), Ok(m));
    }

    #[test]
    fn exact_layout() {
        let b = close().encode();
        let mut want = [0u8; 64];
        want[0] = 1;
        want[1] = 4;
        want[8..16].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(b, want);
        assert!(b[16..].iter().all(|&x| x == 0));
    }

    #[test]
    fn rejects_wrong_length() {
        let b = close().encode();
        for n in [0, 1, 63, 65, 128] {
            let mut v = b.to_vec();
            v.resize(n, 0);
            assert_eq!(
                ControlMessage::decode(&v, LINK),
                Err(ControlError::Length(n))
            );
        }
    }

    #[test]
    fn rejects_version_and_kind() {
        for v in [0u8, 2, 255] {
            let mut b = close().encode();
            b[0] = v;
            assert_eq!(
                ControlMessage::decode(&b, LINK),
                Err(ControlError::Version(v))
            );
        }

        for k in [0u8, 1, 2, 3, 6, 255] {
            let mut b = close().encode();
            b[1] = k;
            assert_eq!(ControlMessage::decode(&b, LINK), Err(ControlError::Kind(k)));
        }
    }

    #[test]
    fn rejects_every_reserved_byte() {
        for i in (2..8).chain(16..64) {
            let mut b = close().encode();
            b[i] = 0x80;
            assert_eq!(
                ControlMessage::decode(&b, LINK),
                Err(ControlError::Reserved(i))
            );
        }
    }

    #[test]
    fn rejects_link_id() {
        assert_eq!(
            ControlMessage::decode(&close().encode(), LINK ^ 1),
            Err(ControlError::LinkId(LINK))
        );
    }

    /// Random inputs are accepted only as the exact close for this link.
    #[test]
    fn random_inputs_never_accept_bad_messages() {
        let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };

        for i in 0..200_000 {
            let mut b = [0u8; 64];
            for chunk in b.chunks_mut(8) {
                chunk.copy_from_slice(&next().to_le_bytes());
            }

            // Bias half the inputs toward a valid header so field checks run.
            if i % 2 == 0 {
                b[0] = 1;
                b[1] = 4;
                b[2..8].fill(0);
                b[16..64].fill(0);
                b[8..16].copy_from_slice(&LINK.to_be_bytes());
            }

            if let Ok(m) = ControlMessage::decode(&b, LINK) {
                assert_eq!(m.link_id, LINK);
                assert_eq!(m.kind, ControlKind::Close);
                assert_eq!(m.encode(), b);
            }
        }
    }
}
