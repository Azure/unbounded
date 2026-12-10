//! Racer's client object protocol, shared by the dataplane and the racer-object
//! sidecar: object identities and metadata, the client request parser and
//! response heads, origin heads, and the strict HTTP/1.1 head codec.
//!
//! This crate performs no I/O and depends on no Racer I/O crate.
//!
//! - [`object`]: object identities, metadata, ranges, and client/origin heads.
//! - [`http`]: strict HTTP/1.1 head codec, MIME values, and byte ranges.

#[warn(missing_docs)]
pub mod http;
pub mod object;

/// Kubernetes ClusterCache UID, not its reusable resource name.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CacheId(pub String);

/// Canonical lowercase hexadecimal.
pub mod hex {
    /// Decodes exactly `N` bytes of canonical lowercase ASCII hex.
    pub fn decode<const N: usize>(value: &[u8]) -> Option<[u8; N]> {
        if N.checked_mul(2) != Some(value.len()) {
            return None;
        }
        let nibble = |byte| match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        };
        let mut bytes = [0; N];
        for (output, pair) in bytes.iter_mut().zip(value.chunks_exact(2)) {
            *output = nibble(pair[0])? << 4 | nibble(pair[1])?;
        }
        Some(bytes)
    }

    /// Encodes bytes as canonical lowercase ASCII hex without a prefix.
    pub fn encode(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut value = String::with_capacity(bytes.len() * 2);
        for &byte in bytes {
            value.push(char::from(HEX[usize::from(byte >> 4)]));
            value.push(char::from(HEX[usize::from(byte & 15)]));
        }
        value
    }
}
