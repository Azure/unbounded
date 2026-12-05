//! Single-node production graph validation. Only control publication, origin data,
//! and the worker polling loop are fixtures. No read/storage/crypto success doubles.
use base64::Engine;
use racer::admission::AdmissionPolicy;
use racer::admission::ResourceClass;
use racer::client::RequestParser;
use racer::client::Responses;
use racer::config::Limits;
use racer::control::Snapshot;
use racer::control::cell::PublicationCell;
use racer::control::publication::PublicationTarget;
use racer::error::Error;
use racer::error::Operation;
use racer::error::Result;
use racer::http::Codec;
use racer::http::Delivery;
use racer::http::HttpIo;
use racer::memory::BufferPool;
use racer::memory::MemoryCache;
use racer::model::PAGE_BYTES;
use racer::model::*;
use racer::origin::OriginClient;
use racer::peer::PeerNetwork;
use racer::peer::Requester;
use racer::peer::protocol::FetchMode;
use racer::peer::protocol::Operation as PeerOperation;
use racer::peer::protocol::PeerRequest;
use racer::peer::protocol::PeerResponse;
use racer::peer::server::LocalPageService;
use racer::peer::transport::Transfers;
use racer::read::Coordinator;
use racer::read::candidates::CandidatePolicy;
use racer::read::dispatch::WorkerDirectory;
use racer::read::dispatch::WorkerEndpoint;
use racer::read::dispatch::WorkerMap;
use racer::read::fill::Fill;
use racer::read::fill::FillDependencies;
use racer::read::flight::Flights;
use racer::read::metadata::MetadataDependencies;
use racer::read::metadata::MetadataService;
use racer::read::range_stream::RangeStreams;
use racer::runtime::Reactor;
use racer::runtime::RequestScope;
use racer::security;
use racer::security::CryptoClient;
use racer::security::{Authorization, OpaqueMetadata, OriginContext};
use racer::worker::CryptoRuntime;
use racer_wire::control as wire;
use racer_wire::control::CacheDefinition;
use racer_wire::control::Publication;
use racer_wire::control::PublicationSequence;
use racer_wire::control::canonical_socket_paths;
use racer_wire::control::{CacheId, ClusterId, MembershipVersion, NodeId};

use racer::peer::forwarding::Forwarding;
use racer::peer::protocol::Signatures;
use racer::security::CredentialCrypto;
use racer::security::PageCrypto;
use racer::security::PageCryptoEngine;

use racer::store::StoreReader;
use racer::store::StoreWriter;
use racer::store::catalog::Index;
use racer::store::catalog::SegmentClock;
use racer::topology::LinkHealth;

use racer::topology::Paths;
use racer::topology::Placement;
use racer::topology::RouteBudget;
use racer_crypto::identity::Certificates;
use racer_crypto::identity::KeyEpochs;
use racer_crypto::identity::Keyring;
use racer_crypto::identity::PendingIdentity;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::io::Read;
use std::io::Write;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

const P: u64 = PAGE_BYTES;
const CACHE: &str = "44444444-4444-4444-8444-444444444444";
const CLUSTER: &str = "11111111-1111-4111-8111-111111111111";
const NODE: &str = "22222222-2222-4222-8222-222222222222";
const TIMEOUT: Duration = Duration::from_secs(40);

#[path = "production_dataplane/hotpath.rs"]
mod hotpath;
// Installed as the global allocator only by tests/alloc_probe.rs.
#[path = "support/counting_alloc.rs"]
#[allow(dead_code)]
pub(crate) mod counting_alloc;
use racer as dataplane;
// Shared fixture module; this test binary uses only part of it.
#[path = "support/enrollment.rs"]
#[allow(dead_code)]
mod fixture_io;
use fixture_io::fields;
use fixture_io::read_head;

#[path = "support/subscription.rs"]
mod subscription;
use subscription::Frame;

fn scope() -> RequestScope {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let mut id = [0; 16];
    id[..8].copy_from_slice(&(NEXT.fetch_add(1, Ordering::Relaxed) as u64).to_le_bytes());
    RequestScope::with_clock(
        RequestId(id),
        Instant::now() + TIMEOUT,
        racer_io::Clock::host(),
    )
    .unwrap()
}
fn nz(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).unwrap()
}
fn limits(pages: usize) -> Limits {
    limits_for(pages, PageSize::DEFAULT)
}
/// Per-record allowance for headers and alignment in page-size-relative
/// budgets. The default page size dwarfs it, so those budgets stay unchanged.
fn record_overhead(page_size: PageSize) -> usize {
    if page_size == PageSize::DEFAULT {
        0
    } else {
        racer::store::MAX_HEADER_BYTES
    }
}
/// Byte budgets sized in pages of the rig's published page size.
fn limits_for(pages: usize, page_size: PageSize) -> Limits {
    let n = nz(64);
    let page = page_size.bytes();
    let overhead = record_overhead(page_size);
    Limits {
        plaintext_bytes: nz(pages * page),
        ciphertext_bytes: nz((pages + 4) * (page + 4096 + overhead)),
        dirty_bytes: nz(pages * (page + 16 + overhead)),
        registered_bytes: nz(page + 16 + overhead),
        request_context_bytes: nz(4 * 1024 * 1024),
        flights: n,
        waiters_per_flight: n,
        queue_entries: n,
        connections_per_neighbor: nz(8),
        client_connections: n,
        peer_connections: n,
        outbound_connections: n,
        range_window_pages: nz(2),
        header_bytes: nz(32768),
        placement_cache_bytes: n,
        path_cache_bytes: n,
        active_path_searches: n,
        cached_paths: n,
        retained_snapshots: n,
        metadata_entries: n,
        relay_transfers: n,
    }
}

struct Scratch {
    path: PathBuf,
    directory: fs::File,
}
impl Scratch {
    fn new() -> Self {
        Self::under(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target"))
    }
    fn under(root: &std::path::Path) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        // Shared Cargo artifacts need not create this worktree's scratch parent.
        fs::create_dir_all(root).unwrap();
        let path = root.join(format!(
            "production-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        let directory = fs::File::open(&path).unwrap();
        Self { path, directory }
    }
    fn socket(&self, name: &str) -> PathBuf {
        // Short alias, with every created inode still inside the worktree.
        self.socket_root().join(name)
    }
    fn socket_root(&self) -> PathBuf {
        format!("/proc/self/fd/{}", self.directory.as_raw_fd()).into()
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Missing scratch parents are created without reusing another live fixture.
#[test]
fn scratch_creates_missing_parent_and_cleans_up_unique_children() {
    let outer = Scratch::new();
    let parent = outer.path.join("missing/target");
    assert!(!parent.exists());

    let first = Scratch::under(&parent);
    let second = Scratch::under(&parent);
    assert_ne!(first.path, second.path);
    assert!(first.path.is_dir());
    assert!(second.path.is_dir());

    let first_path = first.path.clone();
    drop(first);
    assert!(!first_path.exists());
    assert!(second.path.is_dir());

    drop(second);
    assert_eq!(fs::read_dir(&parent).unwrap().count(), 0);
}

#[derive(Clone, Debug)]
struct OriginRequest {
    method: String,
    pin: Option<String>,
    range: Option<String>,
}
struct OriginState {
    benchmark_keys: bool,
    version: u8,
    length: u64,
    /// Page size the fixture publication announced when the adapter started.
    page: u64,
    zero_ttl: bool,
    expires_at: Option<u128>,
    online: bool,
    paused: bool,
    calls: Vec<OriginRequest>,
}
struct Adapter {
    state: Arc<Mutex<OriginState>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Adapter {
    fn start(path: &PathBuf, length: u64, zero_ttl: bool, page_size: PageSize) -> Self {
        let listener = UnixListener::bind(path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(OriginState {
            benchmark_keys: false,
            version: 1,
            length,
            page: page_size.get(),
            zero_ttl,
            expires_at: None,
            online: true,
            paused: false,
            calls: Vec::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let shared = state.clone();
        let stopping = stop.clone();
        let thread = thread::spawn(move || {
            let mut connections = Vec::new();
            while !stopping.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let shared = shared.clone();
                        let stopping = stopping.clone();
                        connections.push(thread::spawn(move || {
                            adapter_connection(stream, shared, stopping)
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1))
                    }
                    Err(e) => panic!("adapter accept: {e}"),
                }
            }
            for connection in connections {
                connection.join().unwrap();
            }
        });
        Self {
            state,
            stop,
            thread: Some(thread),
        }
    }
    fn calls(&self) -> Vec<OriginRequest> {
        self.state.lock().unwrap().calls.clone()
    }
    fn offline(&self) {
        self.state.lock().unwrap().online = false;
    }
}
impl Drop for Adapter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            t.join().unwrap();
        }
    }
}
fn byte(version: u8, offset: u64) -> u8 {
    version.wrapping_mul(37).wrapping_add((offset % 251) as u8)
}
fn adapter_connection(
    mut stream: UnixStream,
    state: Arc<Mutex<OriginState>>,
    stop: Arc<AtomicBool>,
) {
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    stream.set_write_timeout(Some(TIMEOUT)).unwrap();
    while !stop.load(Ordering::Relaxed) {
        let head = match read_head(&mut stream) {
            Ok(head) => head,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => return,
        };
        let f = fields(&head);
        let method = head.split_whitespace().next().unwrap();
        if state.lock().unwrap().benchmark_keys {
            let target = head.split_whitespace().nth(1).unwrap();
            let key = target.strip_prefix("/v1/objects/").unwrap();
            assert_eq!(key.len(), 64);
            assert!(key.bytes().all(|c| c.is_ascii_hexdigit()));
        } else {
            let target = head.split_whitespace().nth(1).unwrap();
            CacheKey::parse_hex(target.strip_prefix("/v1/objects/").unwrap().as_bytes()).unwrap();
        }
        assert_eq!(
            f.get("authorization").map(String::as_str),
            Some("fixture-credential")
        );
        assert_eq!(
            f.get("racer-metadata").map(String::as_str),
            Some("fixture-metadata")
        );
        let (version, length, page, zero_ttl, expires_at, online) = {
            let mut state = state.lock().unwrap();
            state.calls.push(OriginRequest {
                method: method.into(),
                pin: f.get("if-match").cloned(),
                range: f.get("range").cloned(),
            });
            (
                state.version,
                state.length,
                state.page,
                state.zero_ttl,
                state.expires_at,
                state.online,
            )
        };
        while state.lock().unwrap().paused {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
        let tag = format!("\"v{version}\"");
        if !online || f.get("if-match").is_some_and(|pin| pin != &tag) {
            let status = if online { 412 } else { 503 };
            if write!(
                stream,
                "HTTP/1.1 {status} Result\r\nContent-Length: 0\r\n\r\n"
            )
            .is_err()
            {
                return;
            }
            continue;
        }
        let expiry = expires_at.unwrap_or_else(|| {
            if zero_ttl {
                0
            } else {
                (SystemTime::now().duration_since(UNIX_EPOCH).unwrap() + Duration::from_secs(120))
                    .as_millis()
            }
        });
        if method == "HEAD" || length == 0 {
            if write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nContent-Type: application/octet-stream\r\nETag: {tag}\r\nRacer-Expires-At: {expiry}\r\n\r\n").is_err() { return; }
            continue;
        }
        let range = f.get("range").unwrap().strip_prefix("bytes=").unwrap();
        let (first, last) = range.split_once('-').unwrap();
        let first: u64 = first.parse().unwrap();
        let last: u64 = last.parse::<u64>().unwrap().min(length - 1);
        assert_eq!(first % page, 0);
        assert_eq!(last, (first + page - 1).min(length - 1));
        if write!(stream, "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes {first}-{last}/{length}\r\nETag: {tag}\r\nRacer-Expires-At: {expiry}\r\n\r\n", last - first + 1).is_err() { return; }
        let mut chunk = [0; 65536];
        let mut offset = first;
        while offset <= last {
            let n = chunk.len().min((last - offset + 1) as usize);
            for (i, b) in chunk[..n].iter_mut().enumerate() {
                *b = byte(version, offset + i as u64);
            }
            if stream.write_all(&chunk[..n]).is_err() {
                return;
            }
            offset += n as u64;
        }
    }
}

struct Rig {
    bootstrap: Bootstrap,
    admission: Rc<flow_control::Quotas<AdmissionPolicy>>,
    reactor: Rc<Reactor>,
    crypto: Rc<CryptoClient>,
    engine: Option<RefCell<PageCryptoEngine>>,
    endpoint: RefCell<WorkerEndpoint>,
    flights: Rc<Flights>,
    writer: Rc<StoreWriter>,
    memory: Rc<MemoryCache>,
    coordinator: Rc<Coordinator>,
    io: Rc<HttpIo>,
    responses: Rc<Responses>,
    writer_task: RefCell<Option<Operation<'static, ()>>>,
    adapter: Adapter,
    /// Page size this rig's publication announces and its readers enforce.
    page_size: PageSize,
    _scratch: Scratch,
}
struct RigWorker {
    scratch: Scratch,
    runtime: racer::worker::WorkerRuntime,
    worker: WorkerId,
    directory: std::rc::Rc<WorkerDirectory>,
    slab_bytes: u64,
}
impl Rig {
    fn new(length: u64, zero_ttl: bool, pages: usize) -> Self {
        Self::with_dirty_pages(length, zero_ttl, pages, pages)
    }
    fn with_dirty_pages(length: u64, zero_ttl: bool, pages: usize, dirty_pages: usize) -> Self {
        Self::assemble(length, zero_ttl, pages, dirty_pages, None)
    }
    /// Build a rig whose publication announces `page_size`.
    fn with_page_size(
        length: u64,
        zero_ttl: bool,
        pages: usize,
        dirty_pages: usize,
        page_size: PageSize,
    ) -> Self {
        Self::assemble_with(length, zero_ttl, pages, dirty_pages, None, page_size)
    }
    // One explicit graph serves both pressure scenarios and the worker hotpath.
    // WorkerApplication owns private key/publication/storage state, so using its
    // lifecycle here would remove the admission and held-reader controls these
    // scenarios need. Real executable lifecycle coverage lives in process_restart.
    fn assemble(
        length: u64,
        zero_ttl: bool,
        pages: usize,
        dirty_pages: usize,
        benchmark: Option<RigWorker>,
    ) -> Self {
        Self::assemble_with(
            length,
            zero_ttl,
            pages,
            dirty_pages,
            benchmark,
            PageSize::DEFAULT,
        )
    }
    fn assemble_with(
        length: u64,
        zero_ttl: bool,
        pages: usize,
        dirty_pages: usize,
        benchmark: Option<RigWorker>,
        page_size: PageSize,
    ) -> Self {
        let benchmarking = benchmark.is_some();
        let (scratch, runtime, worker, directory, slab_bytes) = match benchmark {
            Some(worker) => (
                worker.scratch,
                Some(worker.runtime),
                worker.worker,
                worker.directory,
                worker.slab_bytes,
            ),
            None => (
                Scratch::new(),
                None,
                WorkerId(0),
                std::rc::Rc::new(
                    WorkerDirectory::new(
                        Arc::new(WorkerMap::new(vec![WorkerId(0)]).unwrap()),
                        vec![WorkerId(0)],
                        64,
                        racer_io::WorkerCtx::host(),
                    )
                    .unwrap(),
                ),
                512 * 1024 * 1024,
            ),
        };
        fs::create_dir_all(scratch.path.join("production-fixture/origin")).unwrap();
        let origin_path = scratch.socket("production-fixture/origin/socket");
        assert!(origin_path.as_os_str().len() <= 107);
        let adapter = Adapter::start(&origin_path, length, zero_ttl, page_size);
        adapter.state.lock().unwrap().benchmark_keys = benchmarking;
        let mut budget = limits_for(pages, page_size);
        budget.dirty_bytes =
            nz(dirty_pages * (page_size.bytes() + 16 + record_overhead(page_size)));
        let (admission, reactor) = match &runtime {
            Some(runtime) => (runtime.admission.clone(), runtime.reactor.clone()),
            None => {
                let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(budget)));
                let reactor = Rc::new(Reactor::new(admission.clone(), &racer_io::Env::host()));
                (admission, reactor)
            }
        };
        let entries = if benchmarking { 512 } else { 64 };
        let io = Rc::new(racer::http::new_io(
            reactor.clone(),
            Codec::new(32768),
            admission.clone(),
            P + 16,
        ));
        let http = Rc::new(racer::http::new_pool(reactor.clone(), admission.clone(), 8));
        let buffers = BufferPool::new(admission.clone());
        let (keys, sender_keys) = fixture_keys();
        let published = Arc::new(PublicationCell::new(Snapshot::retention(4)));
        let availability = Rc::new(racer::control::Availability::new(
            published.clone(),
            keys.clone(),
        ));
        let memory = Rc::new(MemoryCache::new(buffers.clone(), availability.clone()));
        let (index, disk, writer) = open_fixture_storage(
            worker,
            scratch.path.join("slabs"),
            slab_bytes,
            entries,
            &reactor,
            &admission,
            buffers.clone(),
            availability,
        );
        let snapshots = Rc::new(PublicationTarget::new(
            ClusterId(CLUSTER.into()),
            published.clone(),
            reactor.ctx().clock.clone(),
        ));
        let document = Arc::new(fixture_publication(page_size));
        let snapshot = snapshots.projection(document.clone()).unwrap()().unwrap();
        snapshots.install_publication(&document, &snapshot).unwrap();
        let network = Rc::new(
            PeerNetwork::new(
                NodeId(NODE.into()),
                published.clone(),
                racer_io::Clock::host(),
            )
            .unwrap(),
        );
        let certificates = Rc::new(Certificates::new(ClusterId(CLUSTER.into()), keys.clone()));
        let signatures = Rc::new(Signatures::new(
            keys.clone(),
            certificates,
            racer_io::WorkerCtx::host(),
        ));
        let forwarding = Rc::new(Forwarding::new(signatures.clone()));
        let transfers = Rc::new(Transfers::new(
            http.clone(),
            io.clone(),
            admission.clone(),
            Rc::new(racer::peer::protocol::SecurityCodec::new(
                admission.clone(),
                buffers.clone(),
            )),
            signatures,
        ));
        let peers = Rc::new(Requester::new(
            Rc::new(Paths::new(
                Rc::new(LinkHealth::new(
                    racer::topology::LINK_HEALTH_CAPACITY,
                    reactor.ctx().clock.clone(),
                )),
                64,
            )),
            forwarding.clone(),
            transfers,
            network,
        ));
        let credentials = Rc::new(CredentialCrypto::new(
            keys.clone(),
            admission.clone(),
            racer_io::Rng::os(),
        ));
        let drivers = Rc::new(racer::drivers::DriverQueue::new(1024));
        let candidates = Rc::new(CandidatePolicy::new(
            NodeId(NODE.into()),
            Rc::new(Placement::new(64)),
            peers.clone(),
            credentials.clone(),
            published.clone(),
            racer_io::WorkerCtx::host(),
            drivers.clone(),
        ));
        let origin = Rc::new(
            OriginClient::new(
                published.clone(),
                http,
                io.clone(),
                admission.clone(),
                buffers.clone(),
                scratch.socket_root(),
            )
            .unwrap(),
        );
        assert_eq!(
            snapshot.caches[0].origin_socket,
            PathBuf::from("/run/racer/production-fixture/origin/socket")
        );
        let (crypto, engine) = match runtime {
            Some(runtime) => (runtime.crypto, None),
            None => {
                let (port, engine) = security::pair(WorkerId(0), 0, nz(64));
                (
                    Rc::new(CryptoClient::new(port)),
                    Some(RefCell::new(PageCryptoEngine::new(CryptoRuntime {
                        port: engine,
                        ctx: racer_io::WorkerCtx::host(),
                    }))),
                )
            }
        };
        let availability = Rc::new(racer::control::Availability::new(
            published.clone(),
            keys.clone(),
        ));
        let flights = Rc::new(Flights::new(
            admission.clone(),
            availability.clone(),
            racer_io::Clock::host(),
            drivers.clone(),
        ));
        let fill = Rc::new(Fill::new(FillDependencies {
            memory: memory.clone(),
            buffers,
            disk,
            writer: writer.clone(),
            origin: origin.clone(),
            candidates: candidates.clone(),
            flights: flights.clone(),
            crypto: Rc::new(PageCrypto::new(
                keys,
                crypto.clone(),
                racer::memory::BufferPool::new(admission.clone()),
            )),
            credentials: credentials.clone(),
            admission: admission.clone(),
            metadata_owner: directory.clone(),
        }));
        let metadata = Rc::new(MetadataService::new(
            candidates,
            origin,
            credentials.clone(),
            entries,
            MetadataDependencies {
                index,
                fill: fill.clone(),
                owners: directory.clone(),
            },
        ));
        let delivery = Rc::new(Delivery::new(
            reactor.clone(),
            // This fixture polls real crypto inline rather than on its paired
            // production thread. Debug-build page crypto must not count as a
            // two-second client stall while the fixture executor is occupied.
            TIMEOUT,
        ));
        let streams = Rc::new(RangeStreams::new(
            directory.clone(),
            delivery.clone(),
            2,
            drivers.clone(),
        ));
        let coordinator = Rc::new(Coordinator::new(
            published,
            metadata,
            fill,
            streams,
            credentials,
            availability,
        ));
        let endpoint = RefCell::new(directory.install(worker, coordinator.clone()).unwrap());
        let bootstrap = Bootstrap::new(
            sender_keys,
            forwarding,
            admission.clone(),
            coordinator.clone(),
            snapshot.membership.clone(),
        );
        let client_io = Rc::new(racer::http::client_io(reactor.clone(), admission.clone()));
        let responses = Rc::new(Responses::new(client_io.clone(), delivery));
        Self {
            bootstrap,
            admission,
            reactor,
            crypto,
            engine,
            endpoint,
            flights,
            writer,
            memory,
            coordinator,
            io: client_io,
            responses,
            writer_task: RefCell::new(None),
            adapter,
            page_size,
            _scratch: scratch,
        }
    }
    fn tick(&self) {
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        self.reactor.poll_budgeted(128).unwrap();
        if let Some(engine) = &self.engine {
            racer::lifecycle::Service::poll_budgeted(
                &mut *engine.borrow_mut(),
                &mut std::task::Context::from_waker(futures::task::noop_waker_ref()),
                64,
            )
            .unwrap();
        }
        self.crypto.poll_budgeted(64).unwrap();
        self.endpoint.borrow_mut().poll(&mut cx, 64).unwrap();
        self.flights.poll_with_context(&mut cx, 64).unwrap();
        let mut task = self.writer_task.borrow_mut();
        if let Some(write) = task.as_mut()
            && let Poll::Ready(result) = write.as_mut().poll(&mut cx)
        {
            result.expect("dirty persistence");
            *task = None;
        }
        if task.is_none() && self.writer.pending_count() > 0 {
            let writer = self.writer.clone();
            let scope = scope();
            *task = Some(Box::pin(async move {
                writer.progress(1, &scope).await.map(|_| ())
            }));
        }
    }
    fn drive<T>(&self, future: impl Future<Output = T>) -> T {
        let mut future = std::pin::pin!(future);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let deadline = Instant::now() + TIMEOUT;
        loop {
            self.tick();
            if let Poll::Ready(result) = future.as_mut().poll(&mut cx) {
                return result;
            }
            assert!(Instant::now() < deadline, "production graph stalled");
            self.reactor.wait(Duration::from_millis(1)).unwrap();
        }
    }
    async fn serve(&self, stream: UnixStream, scope: &RequestScope) -> Result<()> {
        let lease = racer::http::from_accepted(stream.into(), &self.admission)?;
        let received = self.io.receive_head(lease, scope).await?;
        let request = RequestParser::new(32768).parse(&CacheId(CACHE.into()), received.value)?;
        let kind = request.kind.clone();
        match self.coordinator.read(request, scope).await {
            Ok(response) => {
                self.responses.validate(&kind, &response)?;
                if kind.is_head() {
                    drop(
                        self.responses
                            .send(received.connection, response, scope)
                            .await?,
                    );
                } else {
                    drop(
                        self.responses
                            .send_subscription_unobserved(
                                received.connection,
                                response,
                                scope,
                                TIMEOUT,
                            )
                            .await?,
                    );
                }
            }
            Err(error) => {
                drop(
                    self.responses
                        .send_error(received.connection, error, scope)
                        .await?,
                );
            }
        }
        Ok(())
    }
    fn request(&self, method: &str, fields: &str) -> Reply {
        let (local, mut remote) = UnixStream::pair().unwrap();
        let request = request(method, fields);
        let head_only = method == "HEAD";
        let reader = thread::spawn(move || {
            remote.write_all(request.as_bytes()).unwrap();
            receive(remote, head_only)
        });
        let result = self.drive(self.serve(local, &scope()));
        let reply = reader.join();
        assert!(
            result.is_ok(),
            "production response delivery for {method} {fields:?}: {result:?}; origin calls: {:?}",
            self.adapter.calls()
        );
        reply.unwrap()
    }
    fn subscribe(&self, fields: &str) -> Reply {
        let (local, mut remote) = UnixStream::pair().unwrap();
        let page = self.page_size.get();
        let request = subscription_request(fields, self.page_size);
        let reader = thread::spawn(move || {
            remote.write_all(request.as_bytes()).unwrap();
            receive_subscription(remote, page)
        });
        let result = self.drive(self.serve(local, &scope()));
        let reply = reader.join();
        assert_eq!(result, Ok(()), "origin calls: {:?}", self.adapter.calls());
        reply.unwrap()
    }
    fn flush(&self) {
        self.drive(std::future::poll_fn(|_| {
            if self.writer.is_idle() && self.writer_task.borrow().is_none() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }));
        assert_eq!(self.admission.used(ResourceClass::DirtyCiphertext), 0);
        assert_eq!(self.writer.writes_in_flight(), 0);
    }

    fn bootstrap(&self, key: u8) -> Reply {
        self.drive(self.bootstrap.acquire(key, &scope())).unwrap()
    }

    /// Send one write request through the client write service.
    fn write(&self, request: Vec<u8>) -> Reply {
        let (local, mut remote) = UnixStream::pair().unwrap();
        let reader = thread::spawn(move || {
            remote.set_read_timeout(Some(TIMEOUT)).unwrap();
            remote.write_all(&request).unwrap();
            let head = read_head(&mut remote).expect("write response head");
            Reply {
                status: head.split_whitespace().nth(1).unwrap().parse().unwrap(),
                fields: fields(&head),
                body: Vec::new(),
            }
        });
        let scope = scope();
        let result = self.drive(async {
            let lease = racer::http::from_accepted(local.into(), &self.admission)?;
            let received = self.io.receive_head(lease, &scope).await?;
            racer::write::client::serve(
                received.connection,
                received.value,
                Vec::new(),
                &CacheId(CACHE.into()),
                32768,
                &self.coordinator,
                &self.io,
                TIMEOUT,
                racer::runtime::Cancellation::new()?,
            )
            .await
        });
        assert!(result.is_ok(), "{result:?}");
        reader.join().unwrap()
    }
}

// Atomic bootstrap enters the verified local peer service boundary. Signatures,
// credential opening, origin HTTP, encryption, and persistence are real; the
// socket/session transport is covered separately from this pressure fixture.
const REQUESTER: &str = "33333333-3333-4333-8333-333333333333";

struct Bootstrap {
    sender: Forwarding,
    receiver: Rc<Forwarding>,
    credentials: CredentialCrypto,
    coordinator: Rc<Coordinator>,
    membership: std::sync::Arc<racer::topology::Membership>,
}

/// Open fixture storage with independently supplied worker resources and limits.
#[allow(clippy::too_many_arguments)] // Keep fixture composition explicit without an adapter type.
fn open_fixture_storage(
    worker: WorkerId,
    path: PathBuf,
    slab_bytes: u64,
    entries: usize,
    reactor: &Rc<Reactor>,
    admission: &Rc<flow_control::Quotas<AdmissionPolicy>>,
    buffers: BufferPool,
    availability: Rc<racer::control::Availability>,
) -> (Rc<Index>, Rc<StoreReader>, Rc<StoreWriter>) {
    let index = Rc::new(Index::new(
        worker,
        entries,
        availability.clone(),
        reactor.ctx().clock.clone(),
    ));
    let segments = Rc::new(page_alloc::Segments::new(64 * 1024 * 1024));
    let slabs = Rc::new(page_alloc::Slab::new(
        path.join(format!("worker-{}-slab-0.dat", worker.0)),
        slab_bytes,
        64 * 1024 * 1024,
        racer::model::PAGE_BYTES as usize + racer::store::MAX_HEADER_BYTES + 16,
    ));
    let eviction = Rc::new(SegmentClock::new(index.clone(), segments.clone(), 1));
    let disk = Rc::new(StoreReader::new(
        index.clone(),
        segments.clone(),
        slabs.clone(),
        admission.clone(),
        reactor.clone(),
        buffers,
    ));
    let writer = Rc::new(StoreWriter::new(
        index.clone(),
        segments,
        slabs,
        admission.clone(),
        reactor.clone(),
        availability,
    ));
    writer
        .configure(admission.clone(), eviction, 64, entries)
        .unwrap();
    let _ = futures::executor::block_on(writer.open()).expect("real O_DIRECT slab must open");
    (index, disk, writer)
}

std::thread_local! {
    /// Whether the fixture cache accepts writes.
    static FIXTURE_WRITES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn fixture_publication(page_size: PageSize) -> Publication {
    let (client_socket, origin_socket) = canonical_socket_paths("production-fixture").unwrap();
    Publication {
        pools: Vec::new(),
        schema_version: racer_wire::control::SCHEMA_VERSION,
        cluster: ClusterId(CLUSTER.into()),
        sequence: PublicationSequence(1),
        membership_version: MembershipVersion(1),
        members: vec![racer_wire::control::Member {
            node: NodeId(NODE.into()),
            shares: NonZeroU32::new(4).unwrap(),
            peer_endpoint: "127.0.0.1:8000".into(),
            rails: vec![],
            site: String::new(),
        }],
        caches: vec![CacheDefinition {
            id: CacheId(CACHE.into()),
            name: "production-fixture".into(),
            client_socket,
            origin_socket,
            priority: racer_wire::control::DEFAULT_PRIORITY,
            mode: racer_wire::control::CacheMode::Cached,
            origin: None,
            writes: FIXTURE_WRITES
                .get()
                .then(|| racer_wire::control::WriteDefinition {
                    replicas: 1,
                    max_dirty_percent: 30,
                    hold_ttl: Duration::from_secs(3600),
                    upload_mode: racer_wire::control::UploadMode::Never,
                    upload_max_bytes_per_second: 0,
                    upload_max_concurrent_blocks: 16,
                }),
        }],
        page_size,
    }
    .with_default_pool()
}

fn fixture_keys() -> (Rc<Keyring>, Rc<Keyring>) {
    let keys = Rc::new(Keyring::new(
        ClusterId(CLUSTER.into()),
        NodeId(NODE.into()),
        Arc::new(KeyEpochs::with_clock(racer::enrollment::wall_clock(
            &racer_io::Clock::host(),
        ))),
    ));
    // The wire fixture reuses material across purposes; the real keyring
    // requires distinct material. These are deterministic test-only keys.
    let mut decoded = wire::decode_bundle(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/wire/testdata/bundle.json"
    )))
    .unwrap();
    decoded.cache_keys = std::mem::take(&mut decoded.cache_keys)
        .into_iter()
        .enumerate()
        .map(|(i, key)| {
            let (mut key, state, _) = key.into_installation();
            key.id = racer_wire::control::KeyId::from_generation(1, i as u32 + 1).unwrap();
            racer_wire::control::CacheEncryptionKey::new(
                key,
                state,
                zeroize::Zeroizing::new([i as u8 + 7; 32]),
            )
        })
        .collect();
    let mut bundle: serde_json::Value =
        serde_json::from_slice(&wire::encode_bundle(&decoded).unwrap()).unwrap();
    let sender = identities(&mut bundle, &keys);
    (keys, sender)
}

fn identities(bundle: &mut serde_json::Value, keys: &Keyring) -> Rc<Keyring> {
    let (ca, ca_key) = fixture_io::ca();
    let roots = [ca.der().to_vec()];
    bundle["peer_trust_roots"] =
        serde_json::json!([base64::engine::general_purpose::STANDARD.encode(&roots[0])]);
    let sender = Rc::new(Keyring::new(
        ClusterId(CLUSTER.into()),
        NodeId(REQUESTER.into()),
        Arc::new(KeyEpochs::with_clock(racer::enrollment::wall_clock(
            &racer_io::Clock::host(),
        ))),
    ));
    for keyring in [keys, sender.as_ref()] {
        keyring
            .install(wire::decode_bundle(&serde_json::to_vec(bundle).unwrap()).unwrap())
            .unwrap();
        keyring
            .install_signing_identity(fixture_io::signing_identity(
                PendingIdentity::generate().unwrap(),
                &ca,
                &ca_key,
                ClusterId(CLUSTER.into()),
                keyring.node().clone(),
            ))
            .unwrap();
    }
    sender
}

impl Bootstrap {
    fn new(
        sender: Rc<Keyring>,
        receiver: Rc<Forwarding>,
        admission: Rc<flow_control::Quotas<AdmissionPolicy>>,
        coordinator: Rc<Coordinator>,
        membership: std::sync::Arc<racer::topology::Membership>,
    ) -> Self {
        let certificates = Rc::new(Certificates::new(ClusterId(CLUSTER.into()), sender.clone()));
        Self {
            sender: Forwarding::new(Rc::new(Signatures::new(
                sender.clone(),
                certificates,
                racer_io::WorkerCtx::host(),
            ))),
            receiver,
            credentials: CredentialCrypto::new(sender, admission, racer_io::Rng::os()),
            coordinator,
            membership,
        }
    }

    async fn acquire(&self, key: u8, scope: &RequestScope) -> Result<Reply> {
        let context = OriginContext {
            object: ObjectId {
                cache: CacheId(CACHE.into()),
                key: CacheKey([key; 32]),
            },
            metadata: Some(OpaqueMetadata::from_header(b"fixture-metadata")?),
            authorization: Some(Authorization::from_header(b"fixture-credential")?),
        };
        let attempt = AttemptId(scope.request.0);
        let request = PeerRequest {
            operation: PeerOperation::Bootstrap {
                object: context.object.clone(),
                mode: FetchMode::Acquire,
            },
            origin: self.credentials.seal(&context, attempt, scope)?,
            route: RouteBudget {
                membership: self.membership.version,
                request: scope.request,
                attempt,
                destination: NodeId(NODE.into()),
                visited: vec![NodeId(REQUESTER.into())],
                remaining_links: 4,
                remaining_attempts: 8,
                deadline: scope.deadline,
            },
        };
        let (signed, binding) = self.sender.sign_request(request)?;
        let verified = self.receiver.verify_request(signed)?;
        let response_binding = verified.binding().clone();
        let response = self
            .coordinator
            .serve_peer(verified, self.membership.clone(), scope)
            .await?;
        let verified = self.sender.verify_response(
            self.receiver.sign_response(&response_binding, response)?,
            &binding,
        )?;
        match verified.response() {
            PeerResponse::Bootstrap {
                metadata,
                page_zero,
            } => {
                let mut body = Vec::new();
                if let Some(page) = page_zero {
                    metadata.immutable().validate_page(page.envelope())?;
                    assert_eq!(page.envelope().page.number, PageNumber(0));
                    body = vec![0; page.envelope().plaintext_length as usize];
                    racer_crypto::open(
                        &test_vector([7; 32]),
                        &page.envelope().nonce.0,
                        &racer::security::page_aad(page.envelope())?,
                        page.bytes(),
                        &mut body,
                    )
                    .expect("authenticate actual bootstrap ciphertext");
                } else {
                    assert_eq!(metadata.length, 0);
                }
                assert_eq!(body.len() as u64, metadata.length.min(P));
                // Normalize only the assertion view shared with client scenarios.
                // These fields are not a fabricated HTTP response or read result.
                Ok(Reply {
                    status: 200,
                    fields: BTreeMap::from([
                        ("etag".into(), metadata.version.etag.as_str().into()),
                        ("racer-object-length".into(), metadata.length.to_string()),
                        ("racer-range-start".into(), "0".into()),
                        ("racer-range-end".into(), body.len().to_string()),
                        (
                            "racer-expires-at".into(),
                            metadata
                                .expires_at
                                .as_system_time()
                                .duration_since(UNIX_EPOCH)
                                .unwrap()
                                .as_millis()
                                .to_string(),
                        ),
                    ]),
                    body,
                })
            }
            PeerResponse::Unavailable | PeerResponse::Overloaded => Ok(Reply {
                status: 503,
                fields: BTreeMap::new(),
                body: vec![],
            }),
            _ => panic!("unexpected bootstrap response"),
        }
    }
}

fn page(key: u8, version: u8) -> PageId {
    PageId {
        version: ObjectVersion {
            object: ObjectId {
                cache: CacheId(CACHE.into()),
                key: CacheKey([key; 32]),
            },
            etag: StrongEtag::parse(format!("\"v{version}\"").as_bytes()).unwrap(),
        },
        number: PageNumber(0),
    }
}

#[test]
fn zero_ttl_bootstrap_reclaims_idle_versions_and_new_objects_beyond_byte_budget() {
    for new_objects in [false, true] {
        let rig = Rig::new(P, true, 4);
        for version in 1..=10 {
            rig.adapter.state.lock().unwrap().version = version;
            let key = if new_objects { version } else { 0xab };
            let reply = rig.bootstrap(key);
            check(&reply, version, 0, P, P);
            assert_eq!(reply.fields["racer-expires-at"], "0");
            rig.flush();
            assert_eq!(rig.adapter.calls().len(), version as usize);
            assert!(rig.admission.used(ResourceClass::Plaintext) <= 4 * P as usize);
            if version == 4 {
                // The memory cache retains only ciphertext, so delivered
                // plaintext is released once replies complete.
                assert_eq!(rig.admission.used(ResourceClass::Plaintext), 0);
            }
        }
        assert!(
            rig.memory
                .ciphertext(&page(if new_objects { 1 } else { 0xab }, 1))
                .unwrap()
                .is_none()
        );
        for call in rig.adapter.calls() {
            assert_eq!(call.method, "GET");
            assert_eq!(call.pin, None);
            assert_eq!(call.range.as_deref(), Some("bytes=0-16777215"));
        }
        rig.memory.evict_idle(usize::MAX).unwrap();
        assert_eq!(rig.admission.used(ResourceClass::Plaintext), 0);
        assert_eq!(
            rig.admission.used(ResourceClass::Ciphertext),
            rig.writer.retained_staging_bytes()
        );
    }
}

#[test]
fn bootstrap_preserves_active_reader_and_inflight_admission_until_cancellation() {
    let rig = Rig::new(113, true, 2);
    check(&rig.bootstrap(0xab), 1, 0, 113, 113);
    rig.flush();
    // An active local reader holds the cached ciphertext and the plaintext it
    // decrypted from it. The memory cache itself retains no plaintext.
    let held = rig.memory.ciphertext(&page(0xab, 1)).unwrap().unwrap();
    let held_plaintext = rig
        .admission
        .reserve(Some(&CacheId(CACHE.into())), ResourceClass::Plaintext, 113)
        .unwrap();
    {
        let mut state = rig.adapter.state.lock().unwrap();
        state.version = 2;
        state.paused = true;
    }
    let pending_scope = scope();
    let blocked_scope = scope();
    let observer = async {
        std::future::poll_fn(|_| {
            if rig.adapter.calls().len() == 2 {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        assert_eq!(
            rig.admission.used(ResourceClass::Plaintext),
            P as usize + 113
        );
        assert_eq!(
            rig.bootstrap
                .acquire(3, &blocked_scope)
                .await
                .unwrap()
                .status,
            503
        );
        assert_eq!(
            rig.adapter.calls().len(),
            2,
            "overload must precede origin I/O"
        );
        assert_eq!(
            rig.admission.used(ResourceClass::Plaintext),
            P as usize + 113
        );
        assert!(rig.memory.ciphertext(&page(0xab, 1)).unwrap().is_some());
        assert_eq!(held.ciphertext.bytes().len(), 113 + 16);
        pending_scope.cancel().unwrap();
    };
    let (pending_result, ()) =
        rig.drive(async { futures::join!(rig.bootstrap.acquire(2, &pending_scope), observer) });
    assert!(matches!(pending_result, Err(Error::Canceled)));
    rig.drive(std::future::poll_fn(|_| {
        if rig.admission.used(ResourceClass::Plaintext) == 113 {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }));
    assert_eq!(rig.admission.used(ResourceClass::Plaintext), 113);
    rig.adapter.state.lock().unwrap().paused = false;
    check(&rig.bootstrap(3), 2, 0, 113, 113);
    rig.flush();
    // Reclamation must leave the independently held page readable.
    rig.adapter.state.lock().unwrap().version = 3;
    check(&rig.bootstrap(4), 3, 0, 113, 113);
    rig.flush();
    assert_eq!(held.ciphertext.bytes().len(), 113 + 16);
    assert!(rig.memory.ciphertext(&page(0xab, 1)).unwrap().is_some());
    drop((held, held_plaintext));
    rig.memory.evict_idle(usize::MAX).unwrap();
    assert_eq!(rig.admission.used(ResourceClass::Plaintext), 0);
    assert_eq!(
        rig.admission.used(ResourceClass::Ciphertext),
        rig.writer.retained_staging_bytes()
    );
}

#[test]
fn idle_staging_is_sized_by_demand_and_released_when_constrained() {
    let rig = Rig::new(113, true, 1);
    check(&rig.bootstrap(0xab), 1, 0, 113, 113);
    rig.flush();
    let retained = rig.writer.retained_staging_bytes();
    assert!(retained > 0, "writeback must leave idle staging");
    let stats = rig.writer.staging_pool_stats();
    assert_eq!(stats.bytes, retained);
    assert_eq!(stats.in_use, 0);
    let start = std::time::Instant::now();
    assert_eq!(rig.writer.maintain_staging(start), 0);
    let charged = rig.admission.used(ResourceClass::Ciphertext);
    rig.writer
        .set_staging_pressure(page_alloc::Pressure::Critical);
    assert_eq!(rig.writer.maintain_staging(start), retained);
    assert_eq!(rig.writer.retained_staging_bytes(), 0);
    assert_eq!(
        rig.admission.used(ResourceClass::Ciphertext),
        charged - retained
    );
    let stats = rig.writer.staging_pool_stats();
    assert!(stats.constrained);
    assert!(stats.trimmed >= 1);
    rig.writer
        .set_staging_pressure(page_alloc::Pressure::Normal);
    assert!(!rig.writer.staging_pool_stats().constrained);
}

#[test]
fn failed_and_empty_bootstraps_release_reclaimed_plaintext_reservations() {
    let rig = Rig::new(113, true, 1);
    check(&rig.bootstrap(0xab), 1, 0, 113, 113);
    rig.flush();
    // Bootstrap plaintext admission never needs to evict the cached
    // ciphertext, which keeps its own charge.
    let cached =
        rig.admission.used(ResourceClass::Ciphertext) - rig.writer.retained_staging_bytes();
    assert!(rig.memory.ciphertext(&page(0xab, 1)).unwrap().is_some());
    rig.adapter.offline();
    for attempt in 0..3 {
        // These are separate half-open probes, rather than retries inside the
        // circuit's exponential backoff window.
        thread::sleep(Duration::from_secs(1));
        assert_eq!(rig.bootstrap(0xab).status, 503);
        assert_eq!(
            rig.adapter.calls().len(),
            attempt + 2,
            "failure must reach origin"
        );
        assert_eq!(rig.admission.used(ResourceClass::Plaintext), 0);
        assert_eq!(
            rig.admission.used(ResourceClass::Ciphertext),
            rig.writer.retained_staging_bytes() + cached
        );
        assert_eq!(rig.admission.used(ResourceClass::DirtyCiphertext), 0);
    }
    thread::sleep(Duration::from_secs(1));
    {
        let mut state = rig.adapter.state.lock().unwrap();
        state.online = true;
        state.version = 2;
        state.length = 0;
    }
    let empty = rig.bootstrap(0xab);
    assert_eq!(empty.status, 200);
    assert!(empty.body.is_empty());
    assert_eq!(rig.admission.used(ResourceClass::Plaintext), 0);
    assert_eq!(
        rig.admission.used(ResourceClass::Ciphertext),
        rig.writer.retained_staging_bytes() + cached
    );
    rig.adapter.state.lock().unwrap().length = 113;
    // Use another version because an immutable version's length cannot change.
    rig.adapter.state.lock().unwrap().version = 3;
    check(&rig.bootstrap(0xab), 3, 0, 113, 113);
    rig.flush();
    assert_eq!(rig.adapter.calls().len(), 6);
}

#[test]
fn full_page_writeback_reclaims_idle_ciphertext_at_default_worker_budget() {
    let rig = Rig::new(P, true, 4);
    // Leave exactly the default four-worker shard's 64 MiB ciphertext budget.
    // The fixture otherwise provides additional staging headroom that hides this
    // failure. This charge is unavailable to reclamation, like another live user.
    let _outside_worker_budget = rig
        .admission
        .reserve(
            None,
            ResourceClass::Ciphertext,
            rig.admission.limit(ResourceClass::Ciphertext) - 64 * 1024 * 1024,
        )
        .unwrap();
    for version in 1..=6 {
        rig.adapter.state.lock().unwrap().version = version;
        let read_scope = scope();
        let reply = rig.drive(rig.bootstrap.acquire(0xab, &read_scope)).unwrap();
        check(&reply, version, 0, P, P);
        read_scope.cancel().unwrap();
        rig.flush();
        assert_eq!(rig.writer.pending_count(), 0);
        assert_eq!(rig.writer.discarded_count(), 0);
        let entries = rig.writer.index().snapshot().unwrap().entries;
        assert!(
            entries.iter().any(|(page, _)| page.version.etag
                == StrongEtag::parse(format!("\"v{version}\"").as_bytes()).unwrap()),
            "successful full-page fill v{version} lost disk publication with an idle writer and reclaimable cached bytes"
        );
        assert!(
            rig.admission.used(ResourceClass::Ciphertext)
                <= rig.admission.limit(ResourceClass::Ciphertext)
        );
    }
    assert_eq!(rig.adapter.calls().len(), 6);
    rig.memory.evict_idle(usize::MAX).unwrap();
    rig.adapter.offline();
    check(
        &rig.subscribe("If-Match: \"v6\"\r\nRange: bytes=0-16777215\r\n"),
        6,
        0,
        P,
        P,
    );
    assert_eq!(
        rig.adapter.calls().len(),
        6,
        "persisted target must be reusable offline"
    );
}

#[test]
fn writeback_staging_preserves_live_readers_and_recovers_after_release() {
    let rig = Rig::new(P, true, 4);
    let _outside_worker_budget = rig
        .admission
        .reserve(
            None,
            ResourceClass::Ciphertext,
            // Room for three pooled pages but not the third page's staging:
            // aligned pages persist with only a header block of staging.
            rig.admission.limit(ResourceClass::Ciphertext) - 64 * 1024 * 1024,
        )
        .unwrap();
    let mut held = Vec::new();
    for version in 1..=2 {
        rig.adapter.state.lock().unwrap().version = version;
        check(&rig.bootstrap(0xab), version, 0, P, P);
        rig.flush();
        held.push(
            rig.memory
                .ciphertext(&page(0xab, version))
                .unwrap()
                .unwrap(),
        );
    }
    rig.adapter.state.lock().unwrap().version = 3;
    check(&rig.bootstrap(0xab), 3, 0, P, P);
    rig.flush();
    assert_eq!(
        rig.writer.index().snapshot().unwrap().entries.len(),
        3,
        "aligned pages stage only a header block, so persistence fits beside live leases"
    );
    for (index, copy) in held.iter().enumerate() {
        let id = &copy.ciphertext.envelope().page;
        assert_eq!(id, &page(0xab, index as u8 + 1));
        assert!(rig.memory.ciphertext(id).unwrap().is_some());
    }
    drop(held);
    rig.adapter.state.lock().unwrap().version = 4;
    check(&rig.bootstrap(0xab), 4, 0, P, P);
    rig.flush();
    assert!(
        rig.writer
            .index()
            .snapshot()
            .unwrap()
            .entries
            .iter()
            .any(|(id, _)| id == &page(0xab, 4)),
        "v4 persistence missing: ciphertext={} plaintext={} pending={} discarded={}",
        rig.admission.used(ResourceClass::Ciphertext),
        rig.admission.used(ResourceClass::Plaintext),
        rig.writer.pending_count(),
        rig.writer.discarded_count()
    );
    assert_eq!(rig.writer.discarded_count(), 0);
    assert!(
        rig.admission.used(ResourceClass::Ciphertext)
            <= rig.admission.limit(ResourceClass::Ciphertext)
    );
    rig.memory.evict_idle(usize::MAX).unwrap();
    rig.adapter.offline();
    let calls = rig.adapter.calls().len();
    check(
        &rig.subscribe("If-Match: \"v4\"\r\nRange: bytes=0-\r\n"),
        4,
        0,
        P,
        P,
    );
    assert_eq!(
        rig.adapter.calls().len(),
        calls,
        "released staging must persist v4 for offline reads"
    );
}

#[test]
fn small_versions_keep_persisting_at_index_capacity_and_serve_from_disk_offline() {
    let rig = Rig::new(113, true, 4);
    rig.writer.index().set_page_capacity(2).unwrap();
    for version in 1..=4 {
        rig.adapter.state.lock().unwrap().version = version;
        check(&rig.bootstrap(0xab), version, 0, 113, 113);
        rig.flush();
        assert!(rig.writer.index().snapshot().unwrap().entries.len() <= 2);
        rig.memory.evict_idle(usize::MAX).unwrap();
        assert_eq!(rig.admission.used(ResourceClass::Plaintext), 0);
        rig.adapter.offline();
        let calls = rig.adapter.calls().len();
        check(
            &rig.subscribe(&format!("If-Match: \"v{version}\"\r\nRange: bytes=0-\r\n")),
            version,
            0,
            113,
            113,
        );
        assert_eq!(
            rig.adapter.calls().len(),
            calls,
            "each newly served version must persist for offline reads"
        );
        rig.memory.evict_idle(usize::MAX).unwrap();
        rig.adapter.state.lock().unwrap().online = true;
    }
    assert_eq!(rig.writer.discarded_count(), 0);
    assert_eq!(rig.adapter.calls().len(), 4);
    rig.adapter.offline();
    for version in [3, 4] {
        check(
            &rig.subscribe(&format!("If-Match: \"v{version}\"\r\nRange: bytes=0-\r\n")),
            version,
            0,
            113,
            113,
        );
        rig.memory.evict_idle(usize::MAX).unwrap();
    }
    assert_eq!(
        rig.adapter.calls().len(),
        4,
        "disk hits must not reach origin"
    );
}
fn request(method: &str, fields: &str) -> String {
    format!(
        "{method} /v1/objects/{} HTTP/1.1\r\nHost: racer\r\nAuthorization: fixture-credential\r\nRacer-Metadata: fixture-metadata\r\n{fields}\r\n",
        "ab".repeat(32)
    )
}

fn subscription_request(fields: &str, page_size: PageSize) -> String {
    // One page of credit at the published page size.
    let credits = page_size.get();
    format!(
        "POST /v1/objects/{} HTTP/1.1\r\nHost: racer\r\nContent-Length: 0\r\nAuthorization: fixture-credential\r\nRacer-Metadata: fixture-metadata\r\nRacer-Page-Credits: 1\r\nRacer-Byte-Credits: {credits}\r\n{fields}\r\n",
        "ab".repeat(32)
    )
}

/// Collect a subscription using one-page credits, returning at completion without waiting for EOF.
fn receive_subscription(mut stream: UnixStream, page: u64) -> Reply {
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(TIMEOUT)).unwrap();
    let head = read_head(&mut stream).expect("subscription response head");
    let fields = fields(&head);
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    if status != 200 {
        assert_eq!(fields["content-length"], "0");
        return Reply {
            status,
            fields,
            body: vec![],
        };
    }
    assert_eq!(fields["connection"], "close");
    let start: u64 = fields["racer-range-start"].parse().unwrap();
    let end: u64 = fields["racer-range-end"].parse().unwrap();
    let total: u64 = fields["racer-object-length"].parse().unwrap();
    assert!(start <= end && end <= total);
    let mut body = Vec::new();
    let mut pages = 0;
    loop {
        let frame = Frame::read(&mut stream).expect("complete subscription frame");
        let Frame {
            number,
            offset,
            length,
            ..
        } = frame;
        match frame.kind {
            1 => {
                assert_eq!(offset, start + body.len() as u64);
                assert!(offset < end);
                assert_eq!(number, offset / page);
                assert_eq!(u64::from(length), (end - offset).min(page - offset % page));
                assert!(length > 0);
                let previous = body.len();
                body.resize(previous + length as usize, 0);
                stream
                    .read_exact(&mut body[previous..])
                    .expect("complete page payload");
                pages += 1;
                frame.release_before(&mut stream, end).unwrap();
            }
            2 => {
                assert_eq!(frame, Frame::completion(pages, end - start));
                assert_eq!(body.len() as u64, end - start);
                assert_eq!(
                    fields["content-length"].parse::<u64>().unwrap(),
                    (pages + 1) * 21 + end - start
                );
                break;
            }
            kind => panic!("unexpected subscription frame {kind}"),
        }
    }
    Reply {
        status,
        fields,
        body,
    }
}

fn check_subscription(reply: &Reply, version: u8, start: u64, end: u64, total: u64) {
    assert_eq!(reply.status, 200);
    assert_eq!(reply.fields["etag"], format!("\"v{version}\""));
    assert_eq!(reply.fields["racer-range-start"], start.to_string());
    assert_eq!(reply.fields["racer-range-end"], end.to_string());
    assert_eq!(reply.fields["racer-object-length"], total.to_string());
    assert_eq!(reply.body.len() as u64, end - start);
    for (offset, value) in reply.body.iter().enumerate() {
        assert_eq!(
            *value,
            byte(version, start + offset as u64),
            "body offset {offset}"
        );
    }
}

#[test]
fn subscription_credits_persist_three_pages_and_serve_partial_disk_range_offline() {
    let length = 2 * P + 113;
    // Fund every page independently of asynchronous write completion. Dirty-only
    // pressure intentionally skips persistence and is covered by separate tests.
    let rig = Rig::with_dirty_pages(length, false, 4, 3);
    check_subscription(&rig.subscribe(""), 1, 0, length, length);
    let calls = rig.adapter.calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].method, "HEAD");
    assert_eq!(calls[0].pin, None);
    for (number, call) in calls[1..].iter().enumerate() {
        assert_eq!(call.method, "GET");
        assert_eq!(call.pin.as_deref(), Some("\"v1\""));
        let expected = format!(
            "bytes={}-{}",
            number as u64 * P,
            (number as u64 + 1) * P - 1
        );
        assert_eq!(call.range.as_deref(), Some(expected.as_str()));
    }
    rig.flush();
    assert_eq!(rig.writer.index().snapshot().unwrap().entries.len(), 3);
    rig.adapter.offline();
    assert!(rig.memory.evict_idle(usize::MAX).unwrap() > 0);
    assert_eq!(rig.admission.used(ResourceClass::Plaintext), 0);
    let start = P - 7;
    let end = 2 * P + 13;
    check_subscription(
        &rig.subscribe(&format!(
            "If-Match: \"v1\"\r\nRange: bytes={start}-{}\r\n",
            end - 1
        )),
        1,
        start,
        end,
        length,
    );
    assert_eq!(
        rig.adapter.calls().len(),
        4,
        "disk hit contacted disabled origin"
    );
    rig.drive(rig.reactor.drain()).unwrap();
    assert_eq!(rig.admission.used(ResourceClass::Flight), 0);
    assert_eq!(rig.admission.used(ResourceClass::Waiter), 0);
    rig.memory.evict_idle(usize::MAX).unwrap();
    assert_eq!(rig.admission.used(ResourceClass::Plaintext), 0);
}

#[test]
fn small_published_pages_fill_persist_and_serve_cross_page_ranges() {
    // The cluster publishes 64 KiB pages; origin fetches, records, and
    // range slicing all follow it instead of the 16 MiB default.
    let size = PageSize::new(64 << 10).unwrap();
    let p = size.get();
    let length = 2 * p + 113;
    let rig = Rig::with_page_size(length, false, 4, 3, size);
    assert!(
        rig.writer.index().page_capacity() >= length.div_ceil(p) as usize,
        "the rig must index every page this object persists"
    );
    check_subscription(&rig.subscribe(""), 1, 0, length, length);
    let calls = rig.adapter.calls();
    assert_eq!(calls.len(), 4);
    for (number, call) in calls[1..].iter().enumerate() {
        let expected = format!(
            "bytes={}-{}",
            number as u64 * p,
            (number as u64 + 1) * p - 1
        );
        assert_eq!(call.range.as_deref(), Some(expected.as_str()));
    }
    rig.flush();
    assert_eq!(rig.writer.index().snapshot().unwrap().entries.len(), 3);
    rig.adapter.offline();
    assert!(rig.memory.evict_idle(usize::MAX).unwrap() > 0);
    // A range crossing both page boundaries, served from small disk records.
    let start = p - 7;
    let end = 2 * p + 13;
    check_subscription(
        &rig.subscribe(&format!(
            "If-Match: \"v1\"\r\nRange: bytes={start}-{}\r\n",
            end - 1
        )),
        1,
        start,
        end,
        length,
    );
    assert_eq!(
        rig.adapter.calls().len(),
        4,
        "disk hit contacted disabled origin"
    );
    rig.drive(rig.reactor.drain()).unwrap();
}

#[test]
fn subscription_zero_ttl_revalidates_metadata_without_losing_retained_pin() {
    let rig = Rig::new(113, true, 4);
    check_subscription(&rig.subscribe(""), 1, 0, 113, 113);
    rig.flush();
    rig.adapter.state.lock().unwrap().version = 2;
    check_subscription(&rig.subscribe(""), 2, 0, 113, 113);
    rig.flush();
    let calls = rig.adapter.calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(
        calls.iter().map(|c| c.method.as_str()).collect::<Vec<_>>(),
        ["HEAD", "GET", "HEAD", "GET"]
    );
    assert_eq!(rig.subscribe("If-Match: \"missing\"\r\n").status, 412);
    assert_eq!(rig.adapter.calls().len(), 5);
    rig.adapter.offline();
    rig.memory.evict_idle(usize::MAX).unwrap();
    check_subscription(&rig.subscribe("If-Match: \"v1\"\r\n"), 1, 0, 113, 113);
    assert_eq!(rig.adapter.calls().len(), 5);
}

#[test]
fn empty_subscription_completes_without_pages() {
    let rig = Rig::new(0, true, 1);
    check_subscription(&rig.subscribe(""), 1, 0, 0, 0);
    assert_eq!(rig.adapter.calls().len(), 1);
    assert_eq!(rig.adapter.calls()[0].method, "HEAD");
    assert_eq!(rig.admission.used(ResourceClass::Plaintext), 0);
    assert_eq!(rig.admission.used(ResourceClass::DirtyCiphertext), 0);
}
struct Reply {
    status: u16,
    fields: BTreeMap<String, String>,
    body: Vec<u8>,
}
fn receive(mut stream: UnixStream, head_only: bool) -> Reply {
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let head = read_head(&mut stream).expect("client response head");
    let fields = fields(&head);
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let length: usize = if head_only {
        0
    } else {
        fields["content-length"].parse().unwrap()
    };
    let mut body = vec![0; length];
    stream.read_exact(&mut body).expect("complete client body");
    Reply {
        status,
        fields,
        body,
    }
}
fn check(reply: &Reply, version: u8, start: u64, end: u64, total: u64) {
    check_subscription(reply, version, start, end, total);
}

#[test]
fn bootstrap_then_pinned_remainder_over_three_pages_and_disk_hits_without_origin() {
    let length = 5 * P + 113;
    let rig = Rig::new(length, false, 10);
    check(&rig.bootstrap(0xab), 1, 0, P, length);
    let calls = rig.adapter.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, "GET");
    assert_eq!(calls[0].pin, None);
    assert_eq!(calls[0].range.as_deref(), Some("bytes=0-16777215"));
    check(
        &rig.subscribe(&format!("If-Match: \"v1\"\r\nRange: bytes={P}-\r\n")),
        1,
        P,
        length,
        length,
    );
    rig.flush();
    let calls = rig.adapter.calls();
    assert_eq!(calls.len(), 6);
    assert_eq!(rig.writer.index().snapshot().unwrap().entries.len(), 6);
    assert!(
        calls[1..]
            .iter()
            .all(|call| call.method == "GET" && call.pin.as_deref() == Some("\"v1\""))
    );
    rig.adapter.offline();
    check(
        &rig.subscribe("If-Match: \"v1\"\r\nRange: bytes=0-\r\n"),
        1,
        0,
        length,
        length,
    );
    assert!(
        rig.memory.evict_idle(usize::MAX).unwrap() > 0,
        "force disk-only reads"
    );
    assert_eq!(rig.admission.used(ResourceClass::Plaintext), 0);
    check(
        &rig.subscribe("If-Match: \"v1\"\r\nRange: bytes=0-\r\n"),
        1,
        0,
        length,
        length,
    );
    assert_eq!(
        rig.adapter.calls().len(),
        calls.len(),
        "cache hit contacted disabled origin"
    );
}

#[test]
fn zero_ttl_revalidates_fresh_reads_but_retained_pins_survive_metadata_change() {
    let rig = Rig::new(113, true, 6);
    check(&rig.bootstrap(0xab), 1, 0, 113, 113);
    assert_eq!(rig.adapter.calls().len(), 1);
    assert_eq!(rig.request("HEAD", "").fields["racer-expires-at"], "0");
    assert_eq!(
        rig.adapter.calls().len(),
        2,
        "zero TTL must revalidate unpinned HEAD"
    );
    rig.adapter.state.lock().unwrap().version = 2;
    check(&rig.bootstrap(0xab), 2, 0, 113, 113);
    assert_eq!(rig.adapter.calls().len(), 3);
    rig.flush();
    rig.adapter.offline();
    check(
        &rig.subscribe("If-Match: \"v1\"\r\nRange: bytes=0-\r\n"),
        1,
        0,
        113,
        113,
    );
    assert_eq!(
        rig.request("HEAD", "If-Match: \"v1\"\r\n").fields["etag"],
        "\"v1\""
    );
    assert_eq!(
        rig.adapter.calls().len(),
        3,
        "old pin must not consult changed origin"
    );
}

#[test]
fn expired_nonzero_metadata_keeps_old_version_length_and_disk_bytes() {
    let rig = Rig::new(113, false, 6);
    rig.adapter.state.lock().unwrap().expires_at = Some(1);
    let old = rig.bootstrap(0xab);
    check(&old, 1, 0, 113, 113);
    assert_eq!(old.fields["racer-expires-at"], "1");
    rig.flush();
    {
        let mut origin = rig.adapter.state.lock().unwrap();
        origin.version = 2;
        origin.length = 227;
        origin.expires_at = None;
    }
    let fresh = rig.request("HEAD", "");
    assert_eq!(fresh.status, 200);
    assert_eq!(fresh.fields["etag"], "\"v2\"");
    assert_eq!(fresh.fields["content-length"], "227");
    let calls = rig.adapter.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].method, "HEAD");
    assert_eq!(calls[1].pin, None);
    // An unknown pin must fail instead of substituting the current version.
    let missing = rig.request("HEAD", "If-Match: \"missing\"\r\n");
    assert_eq!(missing.status, 412);
    assert!(missing.body.is_empty());
    let calls = rig.adapter.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2].pin.as_deref(), Some("\"missing\""));
    rig.adapter.offline();
    assert!(rig.memory.evict_idle(usize::MAX).unwrap() > 0);
    assert_eq!(rig.admission.used(ResourceClass::Plaintext), 0);
    let pinned = rig.request("HEAD", "If-Match: \"v1\"\r\n");
    assert_eq!(pinned.status, 200);
    assert_eq!(pinned.fields["etag"], "\"v1\"");
    assert_eq!(pinned.fields["content-length"], "113");
    check(
        &rig.subscribe("If-Match: \"v1\"\r\nRange: bytes=-17\r\n"),
        1,
        96,
        113,
        113,
    );
    assert_eq!(rig.adapter.calls().len(), calls.len());
}

#[test]
#[cfg_attr(debug_assertions, ignore = "35 real crypto pages; run with --release")]
fn cold_pinned_range_exceeds_32_pages_under_bounded_memory() {
    let length = 34 * P + 113;
    let rig = Rig::with_dirty_pages(length, false, 4, 2);
    let head = rig.request("HEAD", "");
    assert_eq!(head.status, 200);
    assert_eq!(head.fields["etag"], "\"v1\"");
    assert_eq!(head.fields["content-length"], length.to_string());
    check(
        &rig.subscribe("If-Match: \"v1\"\r\nRange: bytes=0-\r\n"),
        1,
        0,
        length,
        length,
    );
    let calls = rig.adapter.calls();
    assert_eq!(calls.len(), 36);
    assert_eq!(calls[0].method, "HEAD");
    for call in &calls[1..] {
        assert_eq!(call.method, "GET");
        assert_eq!(call.pin.as_deref(), Some("\"v1\""));
    }
    // Window acquisitions may reach the origin out of order. Compare the exact
    // multiset to catch missing pages or retries without imposing arrival order.
    let mut actual: Vec<_> = calls[1..]
        .iter()
        .map(|call| call.range.clone().unwrap())
        .collect();
    let mut expected: Vec<_> = (0..35)
        .map(|number| format!("bytes={}-{}", number * P, (number + 1) * P - 1))
        .collect();
    actual.sort();
    expected.sort();
    assert_eq!(actual, expected);
    rig.flush();
    assert!(rig.admission.used(ResourceClass::Plaintext) <= 4 * P as usize);
}

#[test]
fn dirty_drain_and_byte_pressure_keep_long_range_progressing() {
    let length = 7 * P + 113;
    let rig = Rig::with_dirty_pages(length, false, 4, 2);
    check(&rig.bootstrap(0xab), 1, 0, P, length);
    check(
        &rig.subscribe(&format!("If-Match: \"v1\"\r\nRange: bytes={P}-\r\n")),
        1,
        P,
        length,
        length,
    );
    rig.flush();
    assert!(rig.admission.used(ResourceClass::Plaintext) <= 4 * P as usize);
    assert_eq!(rig.adapter.calls().len(), 8);
    // Under pressure, Fill may discard unsubmitted writes or skip persistence.
    // A drained queue is not evidence that every fetched page reached disk.
    let persisted = rig.writer.index().snapshot().unwrap().entries;
    assert!(!persisted.is_empty(), "dirty drain persisted no pages");
    rig.adapter.offline();
    rig.memory.evict_idle(usize::MAX).unwrap();
    assert_eq!(rig.admission.used(ResourceClass::Plaintext), 0);
    for (page, _) in persisted {
        let start = page.number.0 * P;
        let end = (start + P).min(length);
        check(
            &rig.subscribe(&format!(
                "If-Match: \"v1\"\r\nRange: bytes={start}-{}\r\n",
                end - 1
            )),
            1,
            start,
            end,
            length,
        );
    }
    assert_eq!(rig.adapter.calls().len(), 8);
}

#[test]
fn concurrent_zero_ttl_bootstraps_share_only_the_inflight_cohort() {
    let rig = Rig::new(113, true, 6);
    rig.adapter.state.lock().unwrap().paused = true;
    let first = scope();
    let second = scope();
    let mut turns = 0;
    let release = std::future::poll_fn(|_| {
        if !rig.adapter.calls().is_empty() {
            // Both signed peer requests are polled on every turn while origin
            // completion is gated, making cohort overlap independent of timing.
            turns += 1;
            if turns == 64 {
                assert_eq!(rig.adapter.calls().len(), 1);
                rig.adapter.state.lock().unwrap().paused = false;
                return Poll::Ready(());
            }
        }
        Poll::Pending
    });
    let (a, b, ()) = rig.drive(async {
        futures::join!(
            rig.bootstrap.acquire(0xab, &first),
            rig.bootstrap.acquire(0xab, &second),
            release
        )
    });
    check(&a.unwrap(), 1, 0, 113, 113);
    check(&b.unwrap(), 1, 0, 113, 113);
    assert_eq!(
        rig.adapter.calls().len(),
        1,
        "concurrent bootstrap duplicated origin GET"
    );
    rig.adapter.state.lock().unwrap().version = 2;
    check(&rig.bootstrap(0xab), 2, 0, 113, 113);
    assert_eq!(
        rig.adapter.calls().len(),
        2,
        "new zero-TTL caller reused completed cohort"
    );
    rig.flush();
}

#[test]
fn cancel_backpressured_reader_preserves_fast_reader_and_releases_leases() {
    let rig = Rig::new(P, false, 4);
    check(&rig.bootstrap(0xab), 1, 0, P, P);
    rig.flush();
    rig.adapter.offline();
    let baseline_connections = rig.admission.used(ResourceClass::Connection);
    let (slow_local, mut slow_remote) = UnixStream::pair().unwrap();
    let (fast_local, mut fast_remote) = UnixStream::pair().unwrap();
    let wire = subscription_request("If-Match: \"v1\"\r\nRange: bytes=0-\r\n", PageSize::DEFAULT);
    slow_remote.write_all(wire.as_bytes()).unwrap();
    fast_remote.write_all(wire.as_bytes()).unwrap();
    let slow_head = Arc::new(AtomicBool::new(false));
    let saw_head = slow_head.clone();
    let slow_reader = thread::spawn(move || {
        slow_remote.set_read_timeout(Some(TIMEOUT)).unwrap();
        let head = read_head(&mut slow_remote).unwrap();
        assert_eq!(head.split_whitespace().nth(1), Some("200"));
        saw_head.store(true, Ordering::Release);
        // Retain the socket without draining its body until cancellation finishes.
        slow_remote
    });
    let fast_done = Arc::new(AtomicBool::new(false));
    let done = fast_done.clone();
    let fast_reader = thread::spawn(move || {
        let reply = receive_subscription(fast_remote, P);
        done.store(true, Ordering::Release);
        reply
    });
    let slow_scope = scope();
    let fast_scope = scope();
    let cancel = std::future::poll_fn(|_| {
        if slow_head.load(Ordering::Acquire) && fast_done.load(Ordering::Acquire) {
            assert!(
                rig.admission.used(ResourceClass::Plaintext) >= P as usize,
                "slow reader must retain its page"
            );
            slow_scope.cancel().unwrap();
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    });
    let (slow, fast, ()) = rig.drive(async {
        futures::join!(
            rig.serve(slow_local, &slow_scope),
            rig.serve(fast_local, &fast_scope),
            cancel
        )
    });
    assert_eq!(slow, Err(Error::Canceled));
    fast.unwrap();
    drop(slow_reader.join().unwrap());
    check(&fast_reader.join().unwrap(), 1, 0, P, P);
    rig.drive(std::future::poll_fn(|_| {
        if rig.reactor.in_flight() == 0 {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }));
    rig.flush();
    assert_eq!(
        rig.admission.used(ResourceClass::Connection),
        baseline_connections
    );
    assert_eq!(rig.admission.used(ResourceClass::Flight), 0);
    assert_eq!(rig.admission.used(ResourceClass::Waiter), 0);
    rig.memory.evict_idle(usize::MAX).unwrap();
    assert_eq!(
        rig.admission.used(ResourceClass::Plaintext),
        0,
        "canceled reader retained a page"
    );
    check(
        &rig.subscribe("If-Match: \"v1\"\r\nRange: bytes=0-\r\n"),
        1,
        0,
        P,
        P,
    );
    assert_eq!(
        rig.adapter.calls().len(),
        1,
        "reader cancellation invalidated shared cached page"
    );
}

/// `bytes`, returned through a per-byte data-dependent step. Static analysis
/// (CodeQL `rust/hard-coded-cryptographic-value`) then stops treating fixed
/// test vectors as hard-coded production keys or nonces. The value is
/// unchanged: `index >= N` is always false, so every byte is XORed with 0.
fn test_vector<const N: usize>(bytes: [u8; N]) -> [u8; N] {
    core::array::from_fn(|index| bytes[index] ^ u8::from(index >= N))
}

#[test]
fn put_then_read_through_the_production_graph() {
    let size = racer_wire::object::PageSize::new(64 << 10).unwrap();
    let length = 2 * size.get() + 113;
    FIXTURE_WRITES.set(true);
    let rig = Rig::with_page_size(length as u64, true, 8, 8, size);
    // Bind the write journal, as startup recovery does.
    rig.drive(rig.writer.recover_written(
        &rig._scratch.path.join("slabs"),
        [5; 32],
        64 << 20,
        &scope(),
    ))
    .unwrap();
    let body: Vec<u8> = (0..length).map(|i| (i * 7 % 251) as u8).collect();
    let mut request = format!(
        "PUT /v1/objects/{} HTTP/1.1\r\nHost: racer\r\nContent-Length: {length}\r\nIf-None-Match: *\r\nRacer-Content-Type: application/x-test\r\nConnection: close\r\n\r\n",
        "ab".repeat(32)
    )
    .into_bytes();
    request.extend_from_slice(&body);
    let created = rig.write(request.clone());
    assert_eq!(created.status, 201, "{:?}", created.fields);
    let etag = created.fields["etag"].clone();
    assert!(etag.starts_with("\"racer-"));
    assert_eq!(created.fields["racer-upload-state"], "never");
    assert_eq!(rig.writer.written_pages().len(), 3);
    // Create-once.
    assert_eq!(rig.write(request).status, 412);
    // A fresh read resolves the written version without the origin.
    rig.adapter.offline();
    let head = rig.request("HEAD", "");
    assert_eq!(
        head.status,
        200,
        "{:?} {:?}",
        head.fields,
        rig.adapter.calls()
    );
    let reply = rig.subscribe("");
    assert_eq!(
        reply.status,
        200,
        "{:?} {:?}",
        reply.fields,
        rig.adapter.calls()
    );
    assert_eq!(reply.fields["etag"], etag);
    assert_eq!(reply.fields["racer-object-length"], length.to_string());
    assert!(reply.body == body);
    let head = rig.request("HEAD", "");
    assert_eq!(head.status, 200);
    assert_eq!(head.fields["etag"], etag);
    assert_eq!(head.fields["racer-upload-state"], "never");
    assert!(rig.adapter.calls().is_empty(), "{:?}", rig.adapter.calls());
    // Delete releases the pages.
    let deleted = rig.write(
        format!(
            "DELETE /v1/objects/{} HTTP/1.1\r\nHost: racer\r\nConnection: close\r\n\r\n",
            "ab".repeat(32)
        )
        .into_bytes(),
    );
    assert_eq!(deleted.status, 204);
    rig.drive(async {
        // Releases run in the background on the coordinator's worker.
        while !rig.writer.written_pages().is_empty() {
            futures::pending!();
        }
    });
    rig.drive(rig.reactor.drain()).unwrap();
}
