//! Certificates: the cluster CA issuer, node certificates, client
//! certificate checks, and serving identities.
//!
//! Node certificates match the old controller: an Ed25519 leaf with only
//! digitalSignature, only clientAuth, and one SAN
//! `spiffe://<cluster>/node/<node uid>`, issued for the CSR key and chained to
//! the cluster CA. Serving certificates are ECDSA P-256 serverAuth leaves for
//! the Pod IP, also chained to the cluster CA. The CA key comes from the
//! committed state record.

use racer_wire::control as wire;
use rcgen::{
    CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, SanType,
    SerialNumber, SubjectPublicKeyInfo,
};
use rustls::{
    DigitallySignedStruct, DistinguishedName, SignatureScheme,
    client::danger::HandshakeSignatureValid,
    pki_types::{CertificateDer, PrivateKeyDer, UnixTime},
    server::danger::{ClientCertVerified, ClientCertVerifier},
};
use std::{
    net::IpAddr,
    sync::{Arc, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use x509_parser::prelude::FromDer;

/// Backdate certificates for clock skew.
pub const SKEW: Duration = Duration::from_secs(60);

/// Default serving certificate lifetime.
pub const SERVING_LIFETIME: Duration = Duration::from_secs(7 * 24 * 3600);

/// Certificate failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PkiError {
    InvalidRequest,
    Unauthenticated,
    Forbidden,
    Unavailable,
}

fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn serial() -> Result<SerialNumber, PkiError> {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).map_err(|_| PkiError::Unavailable)?;
    b[0] &= 0x7f;
    b[0] |= 0x01;
    Ok(SerialNumber::from_slice(&b))
}

/// Issuer for the cluster CA held in the committed state record.
pub struct ClusterIssuer {
    key: KeyPair,
    /// Issuer form of the CA for rcgen. Only its name and key are used.
    cert: rcgen::Certificate,
    der: Vec<u8>,
    not_after: SystemTime,
}

impl ClusterIssuer {
    /// Load the CA certificate and its PKCS#8 Ed25519 key.
    pub fn new(ca: &crate::rules::keyring::ClusterCa) -> Result<Self, PkiError> {
        let der = ca.certificate_der().map_err(|_| PkiError::Unavailable)?;
        let pkcs8 = ca.key_der().map_err(|_| PkiError::Unavailable)?;
        let key = KeyPair::from_pkcs8_der_and_sign_algo(
            &rustls::pki_types::PrivatePkcs8KeyDer::from(pkcs8.as_slice()),
            &rcgen::PKCS_ED25519,
        )
        .map_err(|_| PkiError::Unavailable)?;
        let params = CertificateParams::from_ca_cert_der(&CertificateDer::from(der.as_slice()))
            .map_err(|_| PkiError::Unavailable)?;
        let not_after = SystemTime::from(params.not_after);
        let cert = params
            .self_signed(&key)
            .map_err(|_| PkiError::Unavailable)?;
        Ok(Self {
            key,
            cert,
            der,
            not_after,
        })
    }

    /// DER of the CA certificate, as committed.
    pub fn der(&self) -> &[u8] {
        &self.der
    }

    /// Only issue while every new certificate gets its full lifetime.
    pub fn can_issue(&self, now: SystemTime) -> bool {
        self.not_after >= now + wire::CERTIFICATE_LIFETIME + SKEW
    }

    /// Issue a node certificate for the key in `csr_der`. CSR names are ignored.
    pub fn issue(
        &self,
        cluster: &str,
        node: &str,
        csr_der: &[u8],
        now: SystemTime,
    ) -> Result<Vec<Vec<u8>>, PkiError> {
        if !wire::valid_uuid(cluster) || !wire::valid_uuid(node) {
            return Err(PkiError::Forbidden);
        }
        if !self.can_issue(now) {
            return Err(PkiError::Unavailable);
        }
        let spki = csr_public_key(csr_der)?;
        let public = SubjectPublicKeyInfo::from_der(&spki).map_err(|_| PkiError::InvalidRequest)?;
        let mut p =
            CertificateParams::new(Vec::<String>::new()).map_err(|_| PkiError::Unavailable)?;
        p.serial_number = Some(serial()?);
        p.not_before = (now - SKEW).into();
        p.not_after = (now + wire::CERTIFICATE_LIFETIME)
            .min(self.not_after)
            .into();
        p.is_ca = IsCa::ExplicitNoCa;
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let uri = format!("spiffe://{cluster}/node/{node}");
        p.subject_alt_names = vec![SanType::URI(
            uri.try_into().map_err(|_| PkiError::InvalidRequest)?,
        )];
        p.use_authority_key_identifier_extension = true;
        let leaf = p
            .signed_by(&public, &self.cert, &self.key)
            .map_err(|_| PkiError::Unavailable)?;
        Ok(vec![leaf.der().to_vec(), self.der().to_vec()])
    }

    /// Issue a serving identity: a new ECDSA P-256 key and a serverAuth
    /// leaf for `ips`, valid for `lifetime` but not past the CA.
    pub fn serving(
        &self,
        ips: &[IpAddr],
        now: SystemTime,
        lifetime: Duration,
    ) -> Result<ServingIdentity, PkiError> {
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
            .map_err(|_| PkiError::Unavailable)?;
        let not_after =
            UNIX_EPOCH + Duration::from_secs(unix((now + lifetime).min(self.not_after)));
        let mut p =
            CertificateParams::new(Vec::<String>::new()).map_err(|_| PkiError::InvalidRequest)?;
        p.subject_alt_names
            .extend(ips.iter().map(|ip| SanType::IpAddress(*ip)));
        p.distinguished_name
            .push(DnType::CommonName, "racer-control");
        p.is_ca = IsCa::ExplicitNoCa;
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        p.serial_number = Some(serial()?);
        p.not_before = (now - SKEW).into();
        p.not_after = not_after.into();
        p.use_authority_key_identifier_extension = true;
        let leaf = p
            .signed_by(&key, &self.cert, &self.key)
            .map_err(|_| PkiError::Unavailable)?;
        Ok(ServingIdentity {
            ca_der: self.der.clone(),
            leaf_der: leaf.der().to_vec(),
            key_der: zeroize::Zeroizing::new(key.serialize_der()),
            not_after,
        })
    }
}

/// Verify CSR proof of possession and return its Ed25519 SubjectPublicKeyInfo DER.
pub fn csr_public_key(csr_der: &[u8]) -> Result<Vec<u8>, PkiError> {
    let (rest, csr) =
        x509_parser::certification_request::X509CertificationRequest::from_der(csr_der)
            .map_err(|_| PkiError::InvalidRequest)?;
    if !rest.is_empty() || csr.verify_signature().is_err() {
        return Err(PkiError::InvalidRequest);
    }
    let spki = &csr.certification_request_info.subject_pki;
    if spki.algorithm.algorithm.to_id_string() != "1.3.101.112"
        || spki.algorithm.parameters.is_some()
        || spki.subject_public_key.data.len() != 32
    {
        return Err(PkiError::InvalidRequest);
    }
    Ok(spki.raw.to_vec())
}

/// Authenticated node.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NodeIdentity {
    pub node: String,
    /// Earliest NotAfter in the verified chain, Unix seconds.
    pub expires: u64,
}

fn webpki_verifier(roots: &[Vec<u8>]) -> Result<Arc<dyn ClientCertVerifier>, PkiError> {
    let mut store = rustls::RootCertStore::empty();
    for r in roots {
        store
            .add(CertificateDer::from(r.clone()))
            .map_err(|_| PkiError::Unavailable)?;
    }
    rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(store),
        Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
    )
    .allow_unauthenticated()
    .build()
    .map_err(|_| PkiError::Unavailable)
}

/// Check a client chain against the committed roots with the node
/// certificate rule shared with the dataplane,
/// [`racer_crypto::identity::verify_node_chain`].
pub fn authenticate_client(
    chain: &[Vec<u8>],
    roots: &[Vec<u8>],
    cluster: &str,
    now: SystemTime,
) -> Result<NodeIdentity, PkiError> {
    use racer_crypto::identity::{ChainError, verify_node_chain};
    if roots.is_empty() {
        return Err(PkiError::Unavailable);
    }
    let time = UnixTime::since_unix_epoch(now.duration_since(UNIX_EPOCH).unwrap_or_default());
    match verify_node_chain(roots, chain, cluster, time) {
        Ok(c) => Ok(NodeIdentity {
            node: c.node,
            expires: c.expires,
        }),
        Err(ChainError::WrongCluster) => Err(PkiError::Forbidden),
        Err(ChainError::NoRoots) => Err(PkiError::Unavailable),
        Err(ChainError::Invalid) => Err(PkiError::Unauthenticated),
    }
}

/// Client certificate verifier with swappable roots. Anonymous clients pass
/// the handshake; handlers decide which routes need a certificate.
#[derive(Debug)]
pub struct DynamicClientVerifier {
    inner: RwLock<Option<Arc<dyn ClientCertVerifier>>>,
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl DynamicClientVerifier {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: RwLock::new(None),
            algorithms: rustls::crypto::aws_lc_rs::default_provider()
                .signature_verification_algorithms,
        })
    }

    /// Install the committed roots. Empty roots reject every certificate.
    pub fn set_roots(&self, roots: &[Vec<u8>]) {
        let next = if roots.is_empty() {
            None
        } else {
            webpki_verifier(roots).ok()
        };
        *self.inner.write().unwrap_or_else(|e| e.into_inner()) = next;
    }
}

impl ClientCertVerifier for DynamicClientVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner()).clone();
        match inner {
            Some(v) => v.verify_client_cert(end_entity, intermediates, now),
            None => Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            )),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// A serving identity: a leaf issued by the cluster CA, which is what
/// clients trust. Built by [`ClusterIssuer::serving`].
pub struct ServingIdentity {
    pub ca_der: Vec<u8>,
    pub leaf_der: Vec<u8>,
    key_der: zeroize::Zeroizing<Vec<u8>>,
    pub not_after: SystemTime,
}

impl ServingIdentity {
    /// TLS server config with an optional client verifier.
    pub fn server_config(
        &self,
        clients: Option<Arc<dyn ClientCertVerifier>>,
    ) -> Result<Arc<rustls::ServerConfig>, PkiError> {
        let builder = rustls::ServerConfig::builder_with_details(
            Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
            crate::rt::time_provider(),
        )
        .with_safe_default_protocol_versions()
        .map_err(|_| PkiError::Unavailable)?;
        let builder = match clients {
            Some(v) => builder.with_client_cert_verifier(v),
            None => builder.with_no_client_auth(),
        };
        let mut config = builder
            .with_single_cert(
                vec![
                    CertificateDer::from(self.leaf_der.clone()),
                    CertificateDer::from(self.ca_der.clone()),
                ],
                PrivateKeyDer::Pkcs8(self.key_der.to_vec().into()),
            )
            .map_err(|_| PkiError::Unavailable)?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Read, Write};

    pub const CLUSTER: &str = "11111111-1111-4111-8111-111111111111";
    pub const NODE: &str = "22222222-2222-4222-8222-222222222222";

    /// A cluster CA issuer valid from `now`.
    pub fn cluster_issuer(now: SystemTime) -> ClusterIssuer {
        let ca = crate::rules::keyring::new_ca(&mut crate::entropy::OsEntropy, unix(now)).unwrap();
        ClusterIssuer::new(&ca).unwrap()
    }

    /// A node key and CSR.
    pub fn csr() -> (KeyPair, Vec<u8>) {
        let key = KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let csr = CertificateParams::new(vec!["ignored.example".into()])
            .unwrap()
            .serialize_request(&key)
            .unwrap();
        (key, csr.der().to_vec())
    }

    #[test]
    fn issued_chain_is_accepted_by_the_dataplane_policy() {
        let now = SystemTime::now();
        let issuer = cluster_issuer(now);
        let (_key, csr) = csr();
        let chain = issuer.issue(CLUSTER, NODE, &csr, now).unwrap();
        let id = authenticate_client(&chain, &[issuer.der().to_vec()], CLUSTER, now).unwrap();
        assert_eq!(id.node, NODE);
        let lifetime = id.expires - unix(now);
        assert!(lifetime <= 86400 && lifetime > 86000);
        // The real dataplane identity check accepts the chain for the CSR key.
        let node_key = KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let pending =
            racer_crypto::identity::PendingIdentity::recover(&node_key.serialize_der()).unwrap();
        let real = issuer
            .issue(CLUSTER, NODE, &pending.csr_der().unwrap(), now)
            .unwrap();
        pending
            .accept(
                wire::ClusterId(CLUSTER.into()),
                wire::NodeId(NODE.into()),
                real,
                &[issuer.der().to_vec()],
                &racer_crypto::identity::WallClock::host(),
            )
            .unwrap();
        // Wrong cluster and unknown root.
        assert_eq!(
            authenticate_client(
                &chain,
                &[issuer.der().to_vec()],
                "33333333-3333-4333-8333-333333333333",
                now
            ),
            Err(PkiError::Forbidden)
        );
        let other = cluster_issuer(now);
        assert_eq!(
            authenticate_client(&chain, &[other.der().to_vec()], CLUSTER, now),
            Err(PkiError::Unauthenticated)
        );
        assert_eq!(
            authenticate_client(
                &chain,
                &[issuer.der().to_vec()],
                CLUSTER,
                now + Duration::from_secs(2 * 86400)
            ),
            Err(PkiError::Unauthenticated)
        );
        assert_eq!(
            authenticate_client(&chain, &[], CLUSTER, now),
            Err(PkiError::Unavailable)
        );
    }

    #[test]
    fn issuance_refusals() {
        let now = SystemTime::now();
        let issuer = cluster_issuer(now);
        let (_k, mut bad) = csr();
        let n = bad.len() - 5;
        bad[n] ^= 1;
        assert_eq!(
            issuer.issue(CLUSTER, NODE, &bad, now),
            Err(PkiError::InvalidRequest)
        );
        let ec = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let ec_csr = CertificateParams::new(vec![])
            .unwrap()
            .serialize_request(&ec)
            .unwrap();
        assert_eq!(
            issuer.issue(CLUSTER, NODE, ec_csr.der(), now),
            Err(PkiError::InvalidRequest)
        );
        let (_k, good) = csr();
        assert_eq!(
            issuer.issue(CLUSTER, "node", &good, now),
            Err(PkiError::Forbidden)
        );
        // Near the end of the CA's life nothing is issued.
        let late = now + crate::rules::keyring::CA_LIFETIME - Duration::from_secs(3600);
        assert!(!issuer.can_issue(late));
        assert_eq!(
            issuer.issue(CLUSTER, NODE, &good, late),
            Err(PkiError::Unavailable)
        );
    }

    fn pump(
        client: &mut rustls::ClientConnection,
        server: &mut rustls::ServerConnection,
    ) -> Result<(), rustls::Error> {
        for _ in 0..20 {
            let mut buf = Vec::new();
            client.write_tls(&mut buf).unwrap();
            server.read_tls(&mut buf.as_slice()).unwrap();
            server.process_new_packets()?;
            let mut buf = Vec::new();
            server.write_tls(&mut buf).unwrap();
            client.read_tls(&mut buf.as_slice()).unwrap();
            client.process_new_packets()?;
            if !client.is_handshaking() && !server.is_handshaking() {
                return Ok(());
            }
        }
        Ok(())
    }

    #[test]
    fn serving_leaf_chains_to_the_cluster_ca() {
        let now = SystemTime::now();
        let ip: IpAddr = "10.0.0.5".parse().unwrap();
        let issuer = cluster_issuer(now);
        let s = issuer.serving(&[ip], now, SERVING_LIFETIME).unwrap();
        assert_eq!(s.ca_der, issuer.der());
        let (_, c) = x509_parser::parse_x509_certificate(&s.leaf_der).unwrap();
        assert!(!c.is_ca());
        assert_ne!(c.subject(), c.issuer());
        assert!(s.not_after <= now + SERVING_LIFETIME);
        s.server_config(None).unwrap();
    }

    #[test]
    fn mtls_with_the_cluster_ca_and_root_swap() {
        let now = SystemTime::now();
        let ip: IpAddr = "10.0.0.5".parse().unwrap();
        let issuer = cluster_issuer(now);
        let serving = issuer.serving(&[ip], now, SERVING_LIFETIME).unwrap();
        let (key, csr) = csr();
        let chain = issuer.issue(CLUSTER, NODE, &csr, now).unwrap();
        let verifier = DynamicClientVerifier::new();
        verifier.set_roots(&[issuer.der().to_vec()]);
        let server_config = serving.server_config(Some(verifier.clone())).unwrap();
        let client_config = |with_cert: bool| {
            let mut roots = rustls::RootCertStore::empty();
            roots
                .add(CertificateDer::from(serving.ca_der.clone()))
                .unwrap();
            let b = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots);
            Arc::new(if with_cert {
                b.with_client_auth_cert(
                    chain
                        .iter()
                        .map(|c| CertificateDer::from(c.clone()))
                        .collect(),
                    PrivateKeyDer::Pkcs8(key.serialize_der().into()),
                )
                .unwrap()
            } else {
                b.with_no_client_auth()
            })
        };
        let name = rustls::pki_types::ServerName::IpAddress(ip.into());
        for with_cert in [true, false] {
            let mut c =
                rustls::ClientConnection::new(client_config(with_cert), name.clone()).unwrap();
            let mut s = rustls::ServerConnection::new(server_config.clone()).unwrap();
            pump(&mut c, &mut s).unwrap();
            c.writer().write_all(b"x").unwrap();
            pump(&mut c, &mut s).unwrap();
            let mut got = [0u8; 1];
            s.reader().read_exact(&mut got).unwrap();
            assert_eq!(
                s.peer_certificates().map(<[_]>::len),
                with_cert.then_some(2)
            );
        }
        // After the root is removed the certificate fails the handshake.
        verifier.set_roots(&[]);
        let mut c = rustls::ClientConnection::new(client_config(true), name).unwrap();
        let mut s = rustls::ServerConnection::new(server_config).unwrap();
        assert!(pump(&mut c, &mut s).is_err() || s.peer_certificates().is_none());
    }
}
