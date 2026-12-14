//! Certificate chains carried by the session handshake, and attribution of
//! proofs to the session that carried them.

use crate::*;
use racer_wire::codec::{Endian, Reader};

/// Maximum encoded chain: length-prefixed DER certificates, leaf first.
///
/// Racer node chains are an Ed25519 leaf and at most a few intermediates, about
/// one KiB per certificate. This bound keeps eight such certificates with wide
/// margin.
pub const MAX_CHAIN_BYTES: usize = 16 * 1024;

/// Maximum certificates in one chain.
pub const MAX_CHAIN_CERTS: usize = 8;

/// Largest certificate that fits in a chain alone, after its 4-byte length.
pub const MAX_CERT_BYTES: usize = MAX_CHAIN_BYTES - 4;

const DOMAIN: &[u8] = b"racer-peer-v2/certificate-chain\0";

/// One exact certificate chain and its fingerprint.
pub struct Chain {
    fingerprint: [u8; 32],

    certificates: Vec<Vec<u8>>,

    encoded: Vec<u8>,
}

impl Chain {
    /// Encode and fingerprint an accepted chain, leaf first.
    pub fn new(certificates: &[Vec<u8>]) -> Result<Arc<Self>> {
        if certificates.is_empty() || certificates.len() > MAX_CHAIN_CERTS {
            return Err(Error::Unauthorized);
        }
        let mut encoded = Vec::new();
        for cert in certificates {
            if cert.is_empty() || cert.len() > MAX_CERT_BYTES {
                return Err(Error::Unauthorized);
            }
            encoded.extend_from_slice(&(cert.len() as u32).to_be_bytes());
            encoded.extend_from_slice(cert);
        }
        if encoded.len() > MAX_CHAIN_BYTES {
            return Err(Error::Unauthorized);
        }
        Ok(Self::from_parts(certificates.to_vec(), encoded))
    }

    /// Decode one exact length-prefixed chain.
    pub fn decode(encoded: &[u8]) -> Result<Arc<Self>> {
        if encoded.len() > MAX_CHAIN_BYTES {
            return Err(Error::Unauthorized);
        }
        let mut reader = Reader::new(encoded, Endian::Big);
        let mut certificates = Vec::new();
        while !reader.remaining().is_empty() {
            if certificates.len() == MAX_CHAIN_CERTS {
                return Err(Error::Unauthorized);
            }
            let cert = reader
                .length_prefixed(MAX_CERT_BYTES)
                .map_err(|_| Error::Unauthorized)?;
            if cert.is_empty() {
                return Err(Error::Unauthorized);
            }
            certificates.push(cert.to_vec());
        }
        if certificates.is_empty() {
            return Err(Error::Unauthorized);
        }
        Ok(Self::from_parts(certificates, encoded.to_vec()))
    }

    fn from_parts(certificates: Vec<Vec<u8>>, encoded: Vec<u8>) -> Arc<Self> {
        let mut hash = Sha256::new();
        hash.update(DOMAIN);
        hash.update(&encoded);
        Arc::new(Self {
            fingerprint: hash.finalize().into(),
            certificates,
            encoded,
        })
    }

    /// The signed handshake reference to this chain.
    pub fn fingerprint(&self) -> &[u8; 32] {
        &self.fingerprint
    }

    /// The certificates, leaf first.
    pub fn certificates(&self) -> &[Vec<u8>] {
        &self.certificates
    }

    /// The exact length-prefixed encoding.
    pub fn encoded(&self) -> &[u8] {
        &self.encoded
    }
}

/// The authenticated session that carried a decoded proof.
pub trait Carrier {
    /// Return the carrier's authenticated peer when it is `signer`.
    fn attribute(&self, signer: &NodeId) -> Option<Peer>;
}

/// Read the signed chain fingerprint of a handshake head.
pub fn fingerprint(head: &MessageHead) -> Result<[u8; 32]> {
    decode_binary(field(head, "racer-certificate")?.as_bytes())?
        .try_into()
        .map_err(|_| Error::Unauthorized)
}

/// Attribute a decoded proof to its carrier's peer. A proof whose signer is
/// not that peer is rejected.
pub fn resolve(authenticated: &mut AuthenticatedHead, carrier: &dyn Carrier) -> Result<()> {
    authenticated.peer = Some(
        carrier
            .attribute(&node_field(&authenticated.head, "racer-signer")?)
            .ok_or(Error::Unauthorized)?,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed(parts: &[&[u8]]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for part in parts {
            bytes.extend_from_slice(&(part.len() as u32).to_be_bytes());
            bytes.extend_from_slice(part);
        }
        bytes
    }

    #[test]
    fn chain_limits_agree_between_new_and_decode() {
        let largest = vec![1; MAX_CERT_BYTES];
        let chain = Chain::new(std::slice::from_ref(&largest)).unwrap();
        assert_eq!(chain.encoded().len(), MAX_CHAIN_BYTES);
        assert_eq!(
            Chain::decode(chain.encoded()).unwrap().certificates(),
            [largest]
        );
        assert!(Chain::new(&[vec![1; MAX_CERT_BYTES + 1]]).is_err());
        let many = vec![vec![1]; MAX_CHAIN_CERTS];
        assert!(Chain::decode(Chain::new(&many).unwrap().encoded()).is_ok());
        let too_many = vec![vec![1]; MAX_CHAIN_CERTS + 1];
        assert!(Chain::new(&too_many).is_err());
        let parts: Vec<&[u8]> = too_many.iter().map(Vec::as_slice).collect();
        assert!(Chain::decode(&framed(&parts)).is_err());
    }

    #[test]
    fn chain_decode_rejects_bad_framing() {
        let good = framed(&[b"ab", b"c"]);
        assert_eq!(Chain::decode(&good).unwrap().certificates().len(), 2);
        for end in (1..good.len()).filter(|&end| end != 6) {
            assert_eq!(
                Chain::decode(&good[..end]).err(),
                Some(Error::Unauthorized),
                "{end}"
            );
        }
        assert!(Chain::decode(&[]).is_err());
        assert!(Chain::decode(&framed(&[b""])).is_err());
    }
}

/// Fixtures that decode envelopes without a carrying session.
#[cfg(any(test, feature = "test-util"))]
pub mod test_util {
    use super::*;

    /// Attribute every proof to its named signer, standing in for a session.
    pub struct AnyPeer;

    impl Carrier for AnyPeer {
        fn attribute(&self, signer: &NodeId) -> Option<Peer> {
            Some(Peer::new(signer.clone()))
        }
    }
}
