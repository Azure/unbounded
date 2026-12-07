//! End-to-end tests of the runtime against the fake Kubernetes API.
//!
//! Most run on the simulated driver in [`sim`]. The tests here use real
//! sockets and threads on purpose: they cover [`crate::start`], the kernel
//! driver, and TLS over loopback.

mod sim;

use crate::{
    Config, SeatPolicy,
    config::Rotation,
    conn::{self as http, Conn},
    kube::{KubeConfig, fake},
    rt::{self, Executor, Tcp},
    tls::TlsStream,
};

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::simulation::{NS, SECRET_UID, node_uid, pod_uid, seed};

/// Expiry of test JWTs: an hour of host time from now, in Unix seconds.
fn token_exp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600
}

/// Unsigned test JWT naming a Pod, valid for an hour of host time.
fn token(pod: usize) -> String {
    crate::simulation::token(pod, token_exp())
}

/// Run the fake API on its own thread.
struct FakeCluster {
    kube: KubeConfig,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    dir: PathBuf,
}

impl FakeCluster {
    fn start(pods: usize) -> Self {
        let dir = fake::scratch();
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let (d, s) = (dir.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            let mut ex = Executor::new(4096).unwrap();
            ex.block_on(async move {
                let api = fake::FakeApi::new();
                seed(&api, pods);
                tx.send(fake::serve(api, &d.join("api"))).unwrap();
                while !s.load(Ordering::SeqCst) {
                    rt::sleep(Duration::from_millis(50)).await;
                }
            });
        });
        let kube = rx.recv().unwrap();
        Self {
            kube,
            stop,
            thread: Some(thread),
            dir,
        }
    }

    fn config(&self, i: usize) -> Config {
        let token = self.dir.join(format!("control-token-{i}"));
        std::fs::write(&token, token_of(i)).unwrap();
        Config {
            namespace: NS.into(),
            pod_name: format!("p{i}"),
            pod_uid: pod_uid(i),
            node_name: format!("n{i}"),
            pod_ip: format!("127.0.0.{}", i + 1).parse().unwrap(),
            seats: SeatPolicy::Auto,
            control_listen: format!("127.0.0.{}:0", i + 1).parse().unwrap(),
            api_server: self.kube.server.clone(),
            api_ca: self.kube.ca.clone(),
            api_token: self.kube.token.clone(),
            control_token: token,
            daemonset: "racer".into(),
            service_account: "racer".into(),
            peer_port: 8082,
            page_size: racer_wire::object::PageSize::DEFAULT,
            rotation: Rotation::default(),
        }
    }
}

fn token_of(i: usize) -> String {
    token(i)
}

impl Drop for FakeCluster {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// One HTTPS request to a pinned endpoint.
async fn call(
    url: &str,
    pin: &[u8],
    client_cert: Option<(Vec<Vec<u8>>, Vec<u8>)>,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<u8>) {
    let address: std::net::SocketAddr = url.strip_prefix("https://").unwrap().parse().unwrap();
    let builder = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .dangerous()
    .with_custom_certificate_verifier(pin_verifier(pin));
    let config = match client_cert {
        Some((chain, key)) => builder
            .with_client_auth_cert(
                chain
                    .into_iter()
                    .map(rustls::pki_types::CertificateDer::from)
                    .collect(),
                rustls::pki_types::PrivateKeyDer::Pkcs8(key.into()),
            )
            .unwrap(),
        None => builder.with_no_client_auth(),
    };
    let tcp = Tcp::connect(address).await.unwrap();
    let name = rustls::pki_types::ServerName::IpAddress(address.ip().into());
    let mut conn = Conn::new(
        TlsStream::client(tcp, Arc::new(config), name)
            .await
            .unwrap(),
    );
    let mut h = headers.to_vec();
    if !body.is_empty() {
        h.push(("Content-Type", "application/json"));
    }
    conn.tls
        .write_all(&http::request(method, "x", target, &h, body))
        .await
        .unwrap();
    let head = conn.read_head(false, 1 << 16).await.unwrap().unwrap();
    let body = conn.read_response_body(&head, 64 << 20).await.unwrap();
    (head.status, body)
}

fn pin_verifier(pin: &[u8]) -> Arc<dyn rustls::client::danger::ServerCertVerifier> {
    #[derive(Debug)]
    struct V(Vec<u8>, rustls::crypto::WebPkiSupportedAlgorithms);
    impl rustls::client::danger::ServerCertVerifier for V {
        fn verify_server_cert(
            &self,
            e: &rustls::pki_types::CertificateDer<'_>,
            _: &[rustls::pki_types::CertificateDer<'_>],
            _: &rustls::pki_types::ServerName<'_>,
            _: &[u8],
            _: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            if e.as_ref() == self.0.as_slice() {
                Ok(rustls::client::danger::ServerCertVerified::assertion())
            } else {
                Err(rustls::Error::General("pin".into()))
            }
        }
        fn verify_tls12_signature(
            &self,
            m: &[u8],
            c: &rustls::pki_types::CertificateDer<'_>,
            d: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(m, c, d, &self.1)
        }
        fn verify_tls13_signature(
            &self,
            m: &[u8],
            c: &rustls::pki_types::CertificateDer<'_>,
            d: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(m, c, d, &self.1)
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.1.supported_schemes()
        }
    }
    Arc::new(V(
        pin.to_vec(),
        rustls::crypto::ring::default_provider().signature_verification_algorithms,
    ))
}

#[test]
fn start_and_shutdown_are_bounded_without_an_api() {
    let cluster = FakeCluster::start(1);
    let mut config = cluster.config(1);
    // Nothing listens here: every API call fails and retries with backoff.
    config.api_server = "127.0.0.1:1".into();
    let started = Instant::now();
    let h = crate::start(config.clone()).unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(matches!(
        h.bootstrap(Duration::from_millis(300)),
        Err(crate::Error::Timeout)
    ));
    let stopping = Instant::now();
    h.shutdown();
    assert!(
        stopping.elapsed() < Duration::from_secs(10),
        "{:?}",
        stopping.elapsed()
    );

    // A busy listen address fails start promptly instead of hanging.
    let busy = std::net::TcpListener::bind("127.0.0.2:0").unwrap();
    config.control_listen = busy.local_addr().unwrap();
    let started = Instant::now();
    assert!(crate::start(config).is_err());
    assert!(started.elapsed() < Duration::from_secs(5));
}
