//! `gpu-read` end to end over the client socket, on simulated GPUs.
//!
//! The CPU verifies and decrypts every page, then the GPU helper copies the
//! plaintext into the client allocation. These tests exercise that path and
//! the lifecycle around it; there is no GPU decryption, cuFile, GPU landing,
//! or GPU-to-GPU sharing left to test.
use super::*;
use crate::config::GpuMode;
use crate::gpu::GpuClient;
use crate::gpu::GpuHelper;
use crate::telemetry::Event;
use racer_gpu::simulation::Environment;
use racer_gpu::simulation::Live;
use racer_gpu::simulation::Operation;
use racer_gpu::simulation::SimDevice;
use racer_gpu::simulation::Simulation;
use racer_gpu::simulation::read_allocation;

#[cfg(feature = "cuda")]
mod hardware;

const GRANULE: u64 = racer_gpu::simulation::GRANULARITY;

thread_local! {
    /// The simulation, on the GPU coordinator thread only.
    static SIM: RefCell<Option<(Simulation, Environment)>> = const { RefCell::new(None) };
}

fn sim() -> Simulation {
    SIM.with(|sim| sim.borrow().as_ref().unwrap().0.clone())
}

/// A helper backed by `count` simulated GPUs.
fn start(mode: GpuMode, count: u8) -> Option<Arc<GpuHelper>> {
    let devices: Vec<SimDevice> = (0..count).map(SimDevice::new).collect();
    GpuHelper::start_with(
        mode,
        Box::new(move || {
            let simulation = Simulation::new(devices);
            let environment = simulation.enter();
            SIM.with(|sim| *sim.borrow_mut() = Some((simulation, environment)));
            racer_gpu::Gpu::load()
        }),
    )
    .unwrap()
}

fn allocate(helper: &GpuHelper, ordinal: i32, size: u64) -> OwnedFd {
    helper.run(move || sim().allocate(ordinal, size))
}

fn live(helper: &GpuHelper) -> Live {
    helper.run(|| sim().live())
}

/// No request holds GPU resources. Contexts stay retained by the helper.
fn assert_released(helper: &GpuHelper) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut live = live(helper);
    while (live.imports, live.streams) != (0, helper.executor_streams())
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(1));
        live = self::live(helper);
    }
    assert_eq!(
        (live.imports, live.streams),
        (0, helper.executor_streams()),
        "{live:?}"
    );
    assert_eq!(helper.open_requests(), 0);
    assert_eq!(helper.leaked(), 0);
}

fn gpu_fixture(env: &racer_io::Env, body: Vec<u8>, helper: &Arc<GpuHelper>) -> Fixture {
    direct_fixture(env, body, Some(Rc::new(GpuClient::new(helper.clone()))))
}

fn fields(range: &str, offset: u64, length: u64, size: u64) -> String {
    format!(
        "{range}Racer-Destination-Offset: {offset}\r\nRacer-Destination-Length: {length}\r\n\
         Racer-Allocation-Size: {size}\r\n"
    )
}

#[test]
fn gpu_read_writes_the_range_at_the_destination_offset() {
    let env = racer_io::Env::host();
    let helper = start(GpuMode::Required, 2).unwrap();
    assert_eq!(helper.devices().len(), 2);
    let fixture = gpu_fixture(&env, b"hello".to_vec(), &helper);
    // The allocation is on the second GPU, so the helper must find it.
    let allocation = allocate(&helper, 1, GRANULE);
    let output = exchange(
        &fixture,
        &direct_request(
            "gpu-read",
            &fields("Range: bytes=1-3\r\nIf-Match: \"v1\"\r\n", 100, 3, GRANULE),
        ),
        &[allocation.as_raw_fd()],
    );
    let (head, body) = split(&output);
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains("racer-delivery: gpu\r\n"), "{head}");
    assert!(head.contains("content-length: 42\r\n"), "{head}");
    assert_eq!(frames(body), [(1, 0, 1, 3), (2, 1, 3, 0)]);
    assert_eq!(read_allocation(&allocation, 99, 5), b"\0ell\0");
    settle(&fixture);
    assert_released(&helper);
    assert_no_body_leases(&fixture);
}

/// A UUID header as `nvidia-smi` prints it for simulated GPU `index`.
fn uuid_field(index: u8) -> String {
    format!(
        "Racer-Gpu-Uuid: {}\r\n",
        racer_gpu::display_id(&[index; 16])
    )
}

/// Serve a five-byte `gpu-read` into an allocation on GPU `ordinal` of four,
/// sending `extra` fields. Returns the status line and the import attempts.
fn read_on_four_gpus(env: &racer_io::Env, ordinal: i32, extra: &str) -> (String, usize, Vec<u8>) {
    let helper = start(GpuMode::Required, 4).unwrap();
    let fixture = gpu_fixture(env, b"hello".to_vec(), &helper);
    let allocation = allocate(&helper, ordinal, GRANULE);
    let from = trace_len(&helper);
    let output = exchange(
        &fixture,
        &direct_request("gpu-read", &format!("{}{extra}", fields("", 0, 5, GRANULE))),
        &[allocation.as_raw_fd()],
    );
    let (head, _) = split(&output);
    let status = head.lines().next().unwrap().to_string();
    let imports = calls(&helper, from, Operation::Import);
    settle(&fixture);
    assert_released(&helper);
    assert_no_body_leases(&fixture);
    (status, imports, read_allocation(&allocation, 0, 5))
}

#[test]
fn gpu_read_uuid_selects_a_nonzero_ordinal_first() {
    let env = racer_io::Env::host();
    let (status, imports, written) = read_on_four_gpus(&env, 3, &uuid_field(3));
    assert!(status.starts_with("http/1.1 200"), "{status}");
    assert_eq!(imports, 1, "only the named GPU is tried");
    assert_eq!(written, b"hello");
}

#[test]
fn gpu_read_without_uuid_tries_each_gpu() {
    let env = racer_io::Env::host();
    let (status, imports, written) = read_on_four_gpus(&env, 3, "");
    assert!(status.starts_with("http/1.1 200"), "{status}");
    assert_eq!(imports, 4);
    assert_eq!(written, b"hello");
}

#[test]
fn gpu_read_unknown_uuid_is_501_so_the_client_uses_the_host() {
    let env = racer_io::Env::host();
    let (status, imports, written) = read_on_four_gpus(&env, 3, &uuid_field(9));
    assert!(status.starts_with("http/1.1 501"), "{status}");
    assert_eq!(imports, 0, "nothing is imported");
    assert_eq!(written, [0; 5]);
}

#[test]
fn gpu_read_wrong_uuid_still_finds_the_owning_gpu() {
    let env = racer_io::Env::host();
    let (status, imports, written) = read_on_four_gpus(&env, 2, &uuid_field(1));
    assert!(status.starts_with("http/1.1 200"), "{status}");
    // GPU 1 first, then 0, then 2.
    assert_eq!(imports, 3);
    assert_eq!(written, b"hello");
}

fn page_id(number: u64) -> crate::model::PageId {
    crate::model::PageId {
        version: ObjectVersion {
            object: ObjectId {
                cache: definition().id,
                key: CacheKey([0; 32]),
            },
            etag: StrongEtag::parse(b"\"v1\"").unwrap(),
        },
        number: crate::model::PageNumber(number),
    }
}

fn worker(fixture: &Fixture) -> &crate::test_support::ReadWorker {
    fixture.worker.as_ref().unwrap()
}

/// Calls to `operation` in the trace from `from` on.
fn calls(helper: &GpuHelper, from: usize, operation: Operation) -> usize {
    helper.run(move || {
        sim().trace()[from..]
            .iter()
            .filter(|event| event.operation == operation)
            .count()
    })
}

fn trace_len(helper: &GpuHelper) -> usize {
    helper.run(|| sim().trace().len())
}

fn counter(value: &std::sync::atomic::AtomicU64) -> u64 {
    value.load(std::sync::atomic::Ordering::Relaxed)
}

/// A response head, its frames, the allocation and its size.
type Read = (String, Vec<(u8, u64, u64, u32)>, OwnedFd, u64);

/// Read `range` of the object into a fresh allocation at offset 64.
fn gpu_read(fixture: &Fixture, helper: &GpuHelper, range: Option<(u64, u64)>, length: u64) -> Read {
    let size = (length + 64).next_multiple_of(GRANULE);
    let allocation = allocate(helper, 0, size);
    let header = range.map_or(String::new(), |(start, end)| {
        format!("Range: bytes={start}-{end}\r\n")
    });
    let output = exchange(
        fixture,
        &direct_request("gpu-read", &fields(&header, 64, length, size)),
        &[allocation.as_raw_fd()],
    );
    let (head, body) = split(&output);
    let frames = frames(body);
    settle(fixture);
    (head, frames, allocation, size)
}

/// Fill the page cache with an ordinary read, then leave each page's
/// ciphertext in memory, on disk, or both, and no plaintext.
fn arrange(
    fixture: &Fixture,
    helper: &GpuHelper,
    pages: u64,
    length: u64,
    memory: bool,
    disk: bool,
) {
    let worker = worker(fixture);
    worker.retain(true);
    if disk {
        worker.open_disk();
    }
    let (head, _, _, _) = gpu_read(fixture, helper, None, length);
    assert!(head.starts_with("http/1.1 200"), "{head}");
    let mut copies = Vec::new();
    for number in 0..pages {
        let copy = worker
            .memory()
            .ciphertext(&page_id(number))
            .unwrap()
            .unwrap();
        copies.push(copy);
    }
    worker.memory().remove_cache(&definition().id).unwrap();
    for copy in copies {
        if disk {
            worker.persist(copy.clone());
        }
        if memory {
            worker
                .memory()
                .publish_ciphertext(crate::memory::UnverifiedPage {
                    copy,
                    disk_token: None,
                })
                .unwrap();
        }
    }
}

fn body(length: usize) -> Vec<u8> {
    (0..length).map(|i| (i * 7 % 251) as u8).collect()
}

#[test]
/// A page cached as ciphertext is decrypted and verified by the CPU, then
/// copied to the GPU. The GPU never sees the sealed page.
fn gpu_read_memory_ciphertext_hit_uses_cpu_decryption() {
    let env = racer_io::Env::host();
    let helper = start(GpuMode::Required, 1).unwrap();
    let data = body(5000);
    let fixture = gpu_fixture(&env, data.clone(), &helper);
    arrange(&fixture, &helper, 1, 5000, true, false);
    let mark = trace_len(&helper);
    let decrypts = worker(&fixture).cpu_decrypts();
    let plaintext = counter(&helper.counters().plaintext);
    let (head, frames, allocation, _) = gpu_read(&fixture, &helper, Some((10, 99)), 90);
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert_eq!(frames, [(1, 0, 10, 90), (2, 1, 90, 0)]);
    assert_eq!(read_allocation(&allocation, 64, 90), &data[10..100]);
    assert_eq!(calls(&helper, mark, Operation::CopyH2d), 1);
    assert_eq!(worker(&fixture).cpu_decrypts(), decrypts + 1);
    assert_eq!(counter(&helper.counters().plaintext), plaintext + 1);
    assert_released(&helper);
}

#[test]
/// A disk page is read and decrypted by the CPU like any other page, then
/// copied to the GPU. There is no direct disk-to-GPU path.
fn gpu_read_disk_pages_use_cpu_decryption() {
    let env = racer_io::Env::host();
    let helper = start(GpuMode::Required, 1).unwrap();
    let data = body(5000);
    let fixture = gpu_fixture(&env, data.clone(), &helper);
    arrange(&fixture, &helper, 1, 5000, false, true);
    assert!(worker(&fixture).disk_location(&page_id(0)).is_some());
    let decrypts = worker(&fixture).cpu_decrypts();
    let mark = trace_len(&helper);
    let (head, frames, allocation, _) = gpu_read(&fixture, &helper, None, 5000);
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert_eq!(frames, [(1, 0, 0, 5000), (2, 1, 5000, 0)]);
    assert_eq!(read_allocation(&allocation, 64, 5000), data);
    assert_eq!(worker(&fixture).cpu_decrypts(), decrypts + 1);
    assert_eq!(calls(&helper, mark, Operation::CopyH2d), 1);
    assert_released(&helper);
}

#[test]
/// A whole multi-page object is CPU decrypted and copied page by page.
fn gpu_read_spans_pages() {
    let env = racer_io::Env::host();
    let helper = start(GpuMode::Auto, 1).unwrap();
    let length = PAGE_BYTES as usize + 4099;
    let data = body(length);
    let fixture = gpu_fixture(&env, data.clone(), &helper);
    let plaintext = counter(&helper.counters().plaintext);
    let (head, frames, allocation, _) = gpu_read(&fixture, &helper, None, length as u64);
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert_eq!(
        frames,
        [
            (1, 0, 0, PAGE_BYTES as u32),
            (1, 1, PAGE_BYTES, 4099),
            (2, 2, length as u64, 0),
        ]
    );
    assert_eq!(read_allocation(&allocation, 64, length), data);
    assert_eq!(counter(&helper.counters().plaintext), plaintext + 2);
    let metrics = &fixture.listeners.metrics;
    assert_eq!(metrics.count(Event::GpuReadRequestCount), 1);
    assert_eq!(metrics.count(Event::GpuReadFirstPageCount), 1);
    assert!(metrics.count(Event::GpuReadRequestNs) >= metrics.count(Event::GpuReadFirstPageNs));
    assert_released(&helper);
}

#[test]
fn gpu_read_client_disconnect_releases_the_import() {
    let env = racer_io::Env::host();
    let helper = start(GpuMode::Required, 1).unwrap();
    let fixture = gpu_fixture(&env, b"hello".to_vec(), &helper);
    let allocation = allocate(&helper, 0, GRANULE);
    let fd = allocation.as_raw_fd();
    let mut socket = fixture.connect();
    send_with_fds(
        &socket,
        &direct_request("gpu-read", &fields("", 0, 5, GRANULE)),
        &[fd],
    );
    let output = fixture.receive(&mut socket, false);
    assert!(split(&output).0.starts_with("http/1.1 200"));
    drop(socket);
    settle(&fixture);
    assert_released(&helper);
}

/// A loader on `count` simulated GPUs that counts its calls.
fn counted_loader(count: u8, calls: &Arc<std::sync::atomic::AtomicUsize>) -> crate::gpu::Loader {
    let calls = calls.clone();
    Box::new(move || {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let devices: Vec<SimDevice> = (0..count).map(SimDevice::new).collect();
        let simulation = Simulation::new(devices);
        let environment = simulation.enter();
        SIM.with(|sim| *sim.borrow_mut() = Some((simulation, environment)));
        racer_gpu::Gpu::load()
    })
}

/// The process GPU slot for `mode` in a `cuda` build, as the app makes it.
fn slot(
    mode: GpuMode,
    loader: crate::gpu::Loader,
    telemetry: Arc<crate::gpu_telemetry::GpuTelemetry>,
) -> crate::error::Result<Arc<crate::gpu_slot::GpuSlot>> {
    let mut config = crate::test_support::cluster::config(false);
    config.enable_gpu = mode;
    crate::app::gpu_slot(&config, true, telemetry, None, loader)
}

fn lazy_fixture(
    env: &racer_io::Env,
    body: Vec<u8>,
    slot: &Arc<crate::gpu_slot::GpuSlot>,
) -> Fixture {
    let slot = slot.clone();
    direct_fixture_with(env, body, move |responses| responses.with_lazy_gpu(slot))
}

fn render(telemetry: &crate::gpu_telemetry::GpuTelemetry) -> String {
    let mut out = String::new();
    telemetry.write(&mut out).unwrap();
    out
}

fn calls_now(calls: &std::sync::atomic::AtomicUsize) -> usize {
    calls.load(std::sync::atomic::Ordering::SeqCst)
}

#[test]
/// `auto` touches no GPU at startup, for host reads, or for metrics. The
/// first `gpu-read` starts the helper once, and later reads reuse it.
fn auto_starts_the_gpu_on_the_first_gpu_read_only() {
    let env = racer_io::Env::host();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let telemetry = Arc::new(crate::gpu_telemetry::GpuTelemetry::default());
    let slot = slot(GpuMode::Auto, counted_loader(1, &calls), telemetry.clone()).unwrap();
    telemetry.attach_slot(slot.clone());
    assert!(slot.standby());
    assert!(slot.get().is_none());
    let fixture = lazy_fixture(&env, b"hello".to_vec(), &slot);
    // A host read, and a metrics scrape, never start it.
    let memfd = Memfd::new();
    let output = exchange(
        &fixture,
        &direct_request(
            "host-read",
            "Racer-Destination-Offset: 0\r\nRacer-Destination-Length: 5\r\nRacer-Page-Credits: 1\r\n",
        ),
        &[memfd.file.as_raw_fd()],
    );
    assert!(split(&output).0.starts_with("http/1.1 200"));
    settle(&fixture);
    let text = render(&telemetry);
    assert!(text.contains("racer_gpu_standby 1\n"), "{text}");
    assert!(text.contains("racer_gpu_enabled 0\n"), "{text}");
    assert_eq!(calls_now(&calls), 0);
    // The first gpu-read starts it. A host buffer is not a GPU allocation,
    // so the import rejects this one as invalid.
    let output = exchange(
        &fixture,
        &direct_request("gpu-read", &fields("", 0, 5, GRANULE)),
        &[memfd.file.as_raw_fd()],
    );
    let (head, _) = split(&output);
    assert!(head.starts_with("http/1.1 400"), "{head}");
    settle(&fixture);
    assert_eq!(calls_now(&calls), 1);
    assert!(!slot.standby());
    let helper = slot.get().unwrap().clone();
    let text = render(&telemetry);
    assert!(text.contains("racer_gpu_standby 0\n"), "{text}");
    assert!(text.contains("racer_gpu_enabled 1\n"), "{text}");
    use crate::gpu_telemetry::GpuReadOutcome;
    assert_eq!(
        fixture
            .listeners
            .metrics
            .gpu_requests(GpuReadOutcome::Invalid),
        1
    );
    // Later reads use the started helper.
    let allocation = allocate(&helper, 0, GRANULE);
    let output = exchange(
        &fixture,
        &direct_request("gpu-read", &fields("", 0, 5, GRANULE)),
        &[allocation.as_raw_fd()],
    );
    let (head, _) = split(&output);
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert_eq!(read_allocation(&allocation, 0, 5), b"hello");
    settle(&fixture);
    assert_released(&helper);
    assert_eq!(calls_now(&calls), 1);
    assert_eq!(
        fixture.listeners.metrics.gpu_requests(GpuReadOutcome::Gpu),
        1
    );
}

#[test]
/// Concurrent first `gpu-read` requests share one start.
fn concurrent_first_gpu_reads_start_the_gpu_once() {
    let env = racer_io::Env::host();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let slot = slot(GpuMode::Auto, counted_loader(1, &calls), Default::default()).unwrap();
    let fixture = lazy_fixture(&env, b"hello".to_vec(), &slot);
    let memfd = Memfd::new();
    let request = direct_request("gpu-read", &fields("", 0, 5, GRANULE));
    let mut sockets: Vec<_> = (0..4)
        .map(|_| {
            let socket = fixture.connect();
            send_with_fds(&socket, &request, &[memfd.file.as_raw_fd()]);
            socket
        })
        .collect();
    for socket in &mut sockets {
        let output = fixture.receive(socket, true);
        let (head, _) = split(&output);
        // A host buffer is not a GPU allocation; the helper did start.
        assert!(head.starts_with("http/1.1 400"), "{head}");
    }
    drop(sockets);
    settle(&fixture);
    assert_eq!(calls_now(&calls), 1);
    assert!(slot.get().is_some());
}

#[test]
/// A failed start or a node with no usable GPU leaves `gpu-read` off (501)
/// for good, so clients use host reads, and it is never retried.
fn auto_start_failure_is_501_and_not_retried() {
    let env = racer_io::Env::host();
    let failing = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = failing.clone();
    let failed: crate::gpu::Loader = Box::new(move || {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(racer_gpu::Error::Unavailable)
    });
    let empty = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for (loader, calls) in [(failed, &failing), (counted_loader(0, &empty), &empty)] {
        let telemetry = Arc::new(crate::gpu_telemetry::GpuTelemetry::default());
        let slot = slot(GpuMode::Auto, loader, telemetry.clone()).unwrap();
        telemetry.attach_slot(slot.clone());
        let fixture = lazy_fixture(&env, b"hello".to_vec(), &slot);
        let memfd = Memfd::new();
        for _ in 0..3 {
            let output = exchange(
                &fixture,
                &direct_request("gpu-read", &fields("", 0, 5, GRANULE)),
                &[memfd.file.as_raw_fd()],
            );
            let (head, _) = split(&output);
            assert!(head.starts_with("http/1.1 501"), "{head}");
            settle(&fixture);
        }
        assert_eq!(calls_now(calls), 1);
        assert!(!slot.standby());
        assert!(slot.get().is_none());
        use crate::gpu_telemetry::GpuReadOutcome;
        assert_eq!(
            fixture
                .listeners
                .metrics
                .gpu_requests(GpuReadOutcome::NotEnabled),
            3
        );
        let text = render(&telemetry);
        assert!(text.contains("racer_gpu_standby 0\n"), "{text}");
        assert!(text.contains("racer_gpu_enabled 0\n"), "{text}");
    }
}

#[test]
/// `true` starts eagerly and fails startup without a usable GPU; `false`
/// and an `auto` build without `cuda` never load a driver.
fn required_starts_eagerly_and_off_modes_never_load() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let telemetry = Arc::new(crate::gpu_telemetry::GpuTelemetry::default());
    let required = slot(
        GpuMode::Required,
        counted_loader(1, &calls),
        telemetry.clone(),
    )
    .unwrap();
    assert_eq!(calls_now(&calls), 1);
    assert!(!required.standby());
    assert!(required.get().is_some());
    assert!(render(&telemetry).contains("racer_gpu_enabled 1\n"));
    {
        let count = 0;
        let none = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        assert!(
            slot(
                GpuMode::Required,
                counted_loader(count, &none),
                Default::default(),
            )
            .is_err()
        );
        assert_eq!(calls_now(&none), 1);
    }
    assert!(
        slot(
            GpuMode::Required,
            Box::new(|| Err(racer_gpu::Error::Unavailable)),
            Default::default(),
        )
        .is_err()
    );
    let off = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let disabled = slot(
        GpuMode::Disabled,
        counted_loader(1, &off),
        Default::default(),
    )
    .unwrap();
    assert!(!disabled.standby());
    assert!(disabled.get().is_none());
    let mut config = crate::test_support::cluster::config(false);
    config.enable_gpu = GpuMode::Auto;
    let unbuilt = crate::app::gpu_slot(
        &config,
        false,
        Default::default(),
        None,
        counted_loader(1, &off),
    )
    .unwrap();
    assert!(!unbuilt.standby());
    assert!(futures::executor::block_on(unbuilt.get_or_start()).is_none());
    assert_eq!(calls_now(&off), 0);
}

/// A loader like [`counted_loader`] on one GPU that first waits for `gate`,
/// standing in for a CUDA initialization that stalls.
fn gated_loader(
    calls: &Arc<std::sync::atomic::AtomicUsize>,
    gate: std::sync::mpsc::Receiver<()>,
) -> crate::gpu::Loader {
    let load = counted_loader(1, calls);
    Box::new(move || {
        let _ = gate.recv();
        load()
    })
}

#[test]
/// A `gpu-read` that expires or is canceled while the GPU start stalls
/// stops waiting and releases its connection; the shared start keeps going
/// and a later `gpu-read` uses the helper it started.
fn stalled_gpu_start_honors_request_expiry_and_cancellation() {
    let env = racer_io::Env::host();
    for mode in ["expire", "cancel"] {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (open, gate) = std::sync::mpsc::channel();
        let slot = slot(
            GpuMode::Auto,
            gated_loader(&calls, gate),
            Default::default(),
        )
        .unwrap();
        let mut fixture = lazy_fixture(&env, b"hello".to_vec(), &slot);
        let timeout = Duration::from_millis(200);
        if mode == "expire" {
            fixture.listeners = fixture.listeners.with_request_timeout(timeout);
        }
        let memfd = Memfd::new();
        let mut socket = fixture.connect();
        send_with_fds(
            &socket,
            &direct_request("gpu-read", &fields("", 0, 5, GRANULE)),
            &[memfd.file.as_raw_fd()],
        );
        let started = Instant::now();
        for _ in 0..16 {
            fixture.pump(16);
        }
        assert!(slot.standby(), "{mode}");
        assert_eq!(fixture.listeners.active_connections(), 1, "{mode}");
        if mode == "expire" {
            std::thread::sleep(
                (started + timeout + Duration::from_millis(20))
                    .saturating_duration_since(Instant::now()),
            );
        } else {
            fixture.listeners.cancel_cache(&definition().id).unwrap();
        }
        let output = fixture.receive(&mut socket, true);
        let (head, _) = split(&output);
        assert!(head.starts_with("http/1.1 503"), "{mode}: {head}");
        settle(&fixture);
        assert!(slot.standby(), "{mode}");
        open.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while slot.standby() {
            assert!(Instant::now() < deadline, "{mode}: start did not finish");
            std::thread::yield_now();
        }
        assert_eq!(calls_now(&calls), 1, "{mode}");
        let helper = slot.get().unwrap().clone();
        if mode == "expire" {
            fixture.listeners = fixture
                .listeners
                .with_request_timeout(Duration::from_secs(30));
            let allocation = allocate(&helper, 0, GRANULE);
            let output = exchange(
                &fixture,
                &direct_request("gpu-read", &fields("", 0, 5, GRANULE)),
                &[allocation.as_raw_fd()],
            );
            let (head, _) = split(&output);
            assert!(head.starts_with("http/1.1 200"), "{head}");
            assert_eq!(read_allocation(&allocation, 0, 5), b"hello");
            settle(&fixture);
            assert_released(&helper);
            assert_eq!(calls_now(&calls), 1);
        }
    }
}
