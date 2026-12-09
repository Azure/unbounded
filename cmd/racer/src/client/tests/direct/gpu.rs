//! `POST /v1/gpu-copies` over the real client socket, on simulated GPUs.
//!
//! The simulated GPUs keep allocations in memfds, so these tests check the
//! copied bytes, the guard bytes around them, and that every descriptor and
//! import is released on every path.
use super::*;
use crate::config::GpuMode;
use crate::gpu::GpuHelper;
use crate::gpu::GpuOptions;
use crate::gpu::testing::{
    allocate, assert_released, calls, counted_loader, helper, helper_on, helper_with,
    helper_with_options, live, trace_len,
};
use crate::gpu_slot::GpuSlot;
use crate::gpu_telemetry::GpuCopyOutcome;
use crate::telemetry::Event;
use racer_gpu::simulation::{
    GRANULARITY, Operation, SimDevice, Simulation, read_allocation, write_allocation,
};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

#[cfg(feature = "cuda")]
mod hardware;

/// Every simulated allocation here.
const SIZE: u64 = 2 * GRANULARITY;

/// A copy request: `(allocation size, offset)` for each side.
fn copy_request(source: (u64, u64), destination: (u64, u64), length: u64) -> Vec<u8> {
    copy_request_with(source, destination, length, "")
}

/// [`copy_request`] with `extra` header lines.
fn copy_request_with(
    source: (u64, u64),
    destination: (u64, u64),
    length: u64,
    extra: &str,
) -> Vec<u8> {
    format!(
        "POST /v1/gpu-copies HTTP/1.1\r\nHost: racer\r\nContent-Length: 0\r\n\
         Racer-Source-Allocation-Size: {}\r\nRacer-Source-Offset: {}\r\n\
         Racer-Destination-Allocation-Size: {}\r\nRacer-Destination-Offset: {}\r\n\
         Racer-Copy-Length: {length}\r\n{extra}\r\n",
        source.0, source.1, destination.0, destination.1
    )
    .into_bytes()
}

/// A fixture whose responses serve GPU copies from `slot`.
fn gpu_fixture(env: &racer_io::Env, slot: &Arc<GpuSlot>) -> Fixture {
    let slot = slot.clone();
    direct_fixture_with(env, b"hello".to_vec(), move |responses| {
        responses.with_gpu(slot)
    })
}

/// A slot holding a started helper.
fn ready(helper: &Arc<GpuHelper>) -> Arc<GpuSlot> {
    Arc::new(GpuSlot::ready(Some(helper.clone())))
}

/// The status and `Racer-Gpu-Copy` value of a complete response, checking
/// the fields every GPU copy response carries.
fn answer(output: &[u8]) -> (u16, String) {
    let (head, body) = split(output);
    assert!(body.is_empty(), "{head}");
    assert!(head.contains("content-length: 0\r\n"), "{head}");
    assert!(head.contains("connection: close\r\n"), "{head}");
    let status = head["http/1.1 ".len()..]
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let state = head
        .lines()
        .find_map(|line| line.strip_prefix("racer-gpu-copy: "))
        .unwrap_or_else(|| panic!("no racer-gpu-copy: {head}"))
        .to_string();
    (status, state)
}

/// Send one copy request with `fds` and read the answer.
fn exchange_copy(fixture: &Fixture, request: &[u8], fds: &[RawFd]) -> (u16, String) {
    answer(&exchange(fixture, request, fds))
}

/// Fill `fd` with bytes that depend on `seed`, and return them.
fn fill(fd: &OwnedFd, seed: u8) -> Vec<u8> {
    let bytes: Vec<u8> = (0..SIZE).map(|i| (i % 251) as u8 ^ seed).collect();
    write_allocation(fd, 0, &bytes);
    bytes
}

/// Descriptors in this process that refer to the same file as `fd`.
fn copies_of(fd: &OwnedFd) -> usize {
    let target = File::from(fd.try_clone().unwrap()).metadata().unwrap();
    fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| fs::metadata(entry.ok()?.path()).ok())
        .filter(|found| (found.dev(), found.ino()) == (target.dev(), target.ino()))
        .count()
}

/// Pump the fixture until `condition` holds, bounded.
fn pump_until(fixture: &Fixture, what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "{what}");
        fixture.pump(16);
        std::thread::yield_now();
    }
}

/// `destination` holds `source[from..from + length]` at `to` and `guard`
/// everywhere else.
fn assert_copied(
    destination: &OwnedFd,
    guard: &[u8],
    source: &[u8],
    from: u64,
    to: u64,
    length: u64,
) {
    let after = read_allocation(destination, 0, SIZE as usize);
    let (from, to, length) = (from as usize, to as usize, length as usize);
    assert!(after[..to] == guard[..to], "bytes below the window changed");
    assert!(
        after[to..to + length] == source[from..from + length],
        "copied bytes differ"
    );
    assert!(
        after[to + length..] == guard[to + length..],
        "bytes above the window changed"
    );
}

/// GPU copies counted with `outcome` on the fixture's worker.
fn counted(fixture: &Fixture, outcome: GpuCopyOutcome) -> u64 {
    fixture.listeners.metrics.gpu_copies(outcome)
}

/// The simulation behind `helper`.
fn simulation(helper: &GpuHelper) -> Simulation {
    helper.run(crate::gpu::testing::simulation)
}

#[test]
fn gpu_copy_on_one_gpu_lands_inside_the_destination_window() {
    let env = racer_io::Env::host();
    let helper = helper(&[None, None]);
    let fixture = gpu_fixture(&env, &ready(&helper));
    let source = allocate(&helper, 1, SIZE);
    let destination = allocate(&helper, 1, SIZE);
    let bytes = fill(&source, 0x11);
    let guard = fill(&destination, 0x77);
    let from = trace_len(&helper);
    let (at, to, length) = (4097, GRANULARITY - 33, GRANULARITY + 5);
    let (status, state) = exchange_copy(
        &fixture,
        &copy_request_with(
            (SIZE, at),
            (SIZE, to),
            length,
            "Authorization: Bearer ignored\r\nRacer-Metadata: ignored\r\n",
        ),
        &[source.as_raw_fd(), destination.as_raw_fd()],
    );
    assert_eq!((status, state.as_str()), (200, "done"));
    assert_copied(&destination, &guard, &bytes, at, to, length);
    assert_eq!(read_allocation(&source, 0, SIZE as usize), bytes);
    assert_eq!(calls(&helper, from, Operation::CopyD2d), 1);
    assert_eq!(calls(&helper, from, Operation::ImportGrant), 0);
    settle(&fixture);
    assert_released(&helper);
    assert_eq!((copies_of(&source), copies_of(&destination)), (1, 1));
    assert_eq!(counted(&fixture, GpuCopyOutcome::Done), 1);
    let metrics = &fixture.listeners.metrics;
    assert_eq!(metrics.count(Event::GpuCopyBytes), length);
    assert_eq!(metrics.count(Event::GpuCopyCount), 1);
    assert_no_body_leases(&fixture);
}

#[test]
fn gpu_copy_across_gpus_uses_peer_access() {
    let env = racer_io::Env::host();
    let helper = helper(&[None, None]);
    let fixture = gpu_fixture(&env, &ready(&helper));
    let source = allocate(&helper, 0, SIZE);
    let destination = allocate(&helper, 1, SIZE);
    let bytes = fill(&source, 0x5a);
    let guard = fill(&destination, 0xa5);
    let from = trace_len(&helper);
    let (at, to, length) = (1, SIZE - 4096, 4096);
    let (status, state) = exchange_copy(
        &fixture,
        &copy_request((SIZE, at), (SIZE, to), length),
        &[source.as_raw_fd(), destination.as_raw_fd()],
    );
    assert_eq!((status, state.as_str()), (200, "done"));
    assert_copied(&destination, &guard, &bytes, at, to, length);
    assert_eq!(calls(&helper, from, Operation::PeerAccess), 1);
    assert_eq!(calls(&helper, from, Operation::ImportGrant), 1);
    assert_eq!(calls(&helper, from, Operation::CopyD2d), 1);
    settle(&fixture);
    assert_released(&helper);
    assert_eq!((copies_of(&source), copies_of(&destination)), (1, 1));
}

#[test]
fn gpu_copy_without_peer_access_is_501_untouched() {
    let env = racer_io::Env::host();
    let helper = helper_with(&[None, None], |simulation| {
        simulation.set_peer_access(1, 0, false)
    });
    let fixture = gpu_fixture(&env, &ready(&helper));
    let source = allocate(&helper, 0, SIZE);
    let destination = allocate(&helper, 1, SIZE);
    fill(&source, 0x01);
    let guard = fill(&destination, 0x02);
    let from = trace_len(&helper);
    let (status, state) = exchange_copy(
        &fixture,
        &copy_request((SIZE, 0), (SIZE, 0), 64),
        &[source.as_raw_fd(), destination.as_raw_fd()],
    );
    assert_eq!((status, state.as_str()), (501, "untouched"));
    assert_eq!(calls(&helper, from, Operation::CopyD2d), 0);
    assert_eq!(calls(&helper, from, Operation::ImportGrant), 0);
    assert_eq!(read_allocation(&destination, 0, SIZE as usize), guard);
    settle(&fixture);
    assert_released(&helper);
    assert_eq!((copies_of(&source), copies_of(&destination)), (1, 1));
    assert_eq!(counted(&fixture, GpuCopyOutcome::Unsupported), 1);
}

#[test]
fn gpu_copy_with_a_failed_read_grant_is_501_untouched() {
    let env = racer_io::Env::host();
    let helper = helper_with(&[None, None], |simulation| {
        simulation.fault(Operation::ImportGrant, -5)
    });
    let fixture = gpu_fixture(&env, &ready(&helper));
    let source = allocate(&helper, 0, SIZE);
    let destination = allocate(&helper, 1, SIZE);
    fill(&source, 0x03);
    let guard = fill(&destination, 0x04);
    let from = trace_len(&helper);
    let (status, state) = exchange_copy(
        &fixture,
        &copy_request((SIZE, 0), (SIZE, 0), 64),
        &[source.as_raw_fd(), destination.as_raw_fd()],
    );
    assert_eq!((status, state.as_str()), (501, "untouched"));
    assert_eq!(calls(&helper, from, Operation::PeerAccess), 1);
    assert_eq!(calls(&helper, from, Operation::ImportGrant), 1);
    assert_eq!(calls(&helper, from, Operation::Stream), 0);
    assert_eq!(calls(&helper, from, Operation::CopyD2d), 0);
    assert_eq!(calls(&helper, from, Operation::EventRecord), 0);
    assert_eq!(read_allocation(&destination, 0, SIZE as usize), guard);
    settle(&fixture);
    assert_released(&helper);
    assert_eq!((copies_of(&source), copies_of(&destination)), (1, 1));
    assert_eq!(counted(&fixture, GpuCopyOutcome::Unsupported), 1);
}

#[test]
fn gpu_copy_with_two_descriptors_for_one_allocation_copies_without_overlap() {
    let env = racer_io::Env::host();
    let helper = helper(&[None]);
    let fixture = gpu_fixture(&env, &ready(&helper));
    let source = allocate(&helper, 0, SIZE);
    let destination = source.try_clone().unwrap();
    let bytes = fill(&source, 0x6d);
    let from = trace_len(&helper);
    let (at, to, length) = (0, GRANULARITY + 32, 4096);
    let (status, state) = exchange_copy(
        &fixture,
        &copy_request((SIZE, at), (SIZE, to), length),
        &[source.as_raw_fd(), destination.as_raw_fd()],
    );
    assert_eq!((status, state.as_str()), (200, "done"));
    assert_eq!(
        calls(&helper, from, Operation::Import),
        2,
        "both descriptors were imported"
    );
    assert_copied(&destination, &bytes, &bytes, at, to, length);
    assert_eq!(
        read_allocation(&source, 0, SIZE as usize),
        read_allocation(&destination, 0, SIZE as usize),
        "both descriptors see the same allocation"
    );
    settle(&fixture);
    assert_released(&helper);
    assert_eq!((copies_of(&source), copies_of(&destination)), (2, 2));
    assert_eq!(counted(&fixture, GpuCopyOutcome::Done), 1);
}

#[test]
fn gpu_copy_on_an_unmanaged_gpu_is_501_untouched() {
    let env = racer_io::Env::host();
    let mut devices = vec![SimDevice::new(0), SimDevice::new(1)];
    devices[1].compute_mode = 2;
    let helper = helper_on(devices, GpuOptions::default(), |_| {});
    let fixture = gpu_fixture(&env, &ready(&helper));
    let managed = allocate(&helper, 0, SIZE);
    let unmanaged = allocate(&helper, 1, SIZE);
    let from = trace_len(&helper);
    for fds in [
        [managed.as_raw_fd(), unmanaged.as_raw_fd()],
        [unmanaged.as_raw_fd(), managed.as_raw_fd()],
    ] {
        let (status, state) =
            exchange_copy(&fixture, &copy_request((SIZE, 0), (SIZE, 0), 64), &fds);
        assert_eq!((status, state.as_str()), (501, "untouched"));
        settle(&fixture);
    }
    assert_eq!(calls(&helper, from, Operation::CopyD2d), 0);
    assert_released(&helper);
    assert_eq!((copies_of(&managed), copies_of(&unmanaged)), (1, 1));
}

#[test]
fn gpu_copy_without_a_gpu_helper_is_501_untouched() {
    let env = racer_io::Env::host();
    let source = Memfd::new();
    let destination = Memfd::new();
    let fds = [source.file.as_raw_fd(), destination.file.as_raw_fd()];
    let request = copy_request((SIZE, 0), (SIZE, 0), 64);
    // No slot at all, GPU mode off, and an `auto` start that found nothing.
    let failed: crate::gpu::Loader = Box::new(|| Err(racer_gpu::Error::Unavailable));
    let empty = Arc::new(AtomicUsize::new(0));
    for slot in [
        None,
        Some(Arc::new(GpuSlot::default())),
        Some(lazy(failed)),
        Some(lazy(counted_loader(0, &empty))),
    ] {
        let fixture = match &slot {
            Some(slot) => gpu_fixture(&env, slot),
            None => direct_fixture(&env, b"hello".to_vec()),
        };
        for _ in 0..2 {
            let (status, state) = exchange_copy(&fixture, &request, &fds);
            assert_eq!((status, state.as_str()), (501, "untouched"));
            settle(&fixture);
        }
        assert_eq!((source.open_copies(), destination.open_copies()), (1, 1));
        assert_eq!(counted(&fixture, GpuCopyOutcome::Unsupported), 2);
    }
    assert_eq!(empty.load(Ordering::SeqCst), 1, "a failed start is final");
}

#[test]
fn gpu_copy_bad_requests_are_untouched_and_close_descriptors() {
    let env = racer_io::Env::host();
    let helper = helper(&[None]);
    let fixture = gpu_fixture(&env, &ready(&helper));
    let source = allocate(&helper, 0, SIZE);
    let destination = allocate(&helper, 0, SIZE);
    let guard = fill(&destination, 0x44);
    let host = Memfd::new();
    host.file.set_len(SIZE).unwrap();
    let (s, d, h) = (
        source.as_raw_fd(),
        destination.as_raw_fd(),
        host.file.as_raw_fd(),
    );
    let good = copy_request((SIZE, 0), (SIZE, 0), 64);
    let from = trace_len(&helper);
    for (request, fds, status) in [
        // Descriptor count and truncation.
        (good.clone(), vec![], 400),
        (good.clone(), vec![s], 400),
        (good.clone(), vec![s, d, d], 400),
        (good.clone(), vec![s; 9], 400),
        // Malformed fields.
        (copy_request((SIZE, 0), (SIZE, 0), 0), vec![s, d], 400),
        (
            copy_request((SIZE, SIZE - 8), (SIZE, 0), 64),
            vec![s, d],
            400,
        ),
        (copy_request((SIZE, 0), (SIZE, 1), SIZE), vec![s, d], 400),
        (
            copy_request_with((SIZE, 0), (SIZE, 0), 64, "Racer-Copy-Length: 64\r\n"),
            vec![s, d],
            400,
        ),
        (
            b"POST /v1/gpu-copies HTTP/1.1\r\nHost: racer\r\nContent-Length: 0\r\n\r\n".to_vec(),
            vec![s, d],
            400,
        ),
        (
            String::from_utf8(good.clone())
                .unwrap()
                .replace("Racer-Source-Offset: 0", "Racer-Source-Offset: 00")
                .into_bytes(),
            vec![s, d],
            400,
        ),
        // Not a GPU allocation, and sizes the allocations do not have.
        (good.clone(), vec![h, d], 400),
        (good.clone(), vec![s, h], 400),
        (copy_request((2 * SIZE, 0), (SIZE, 0), 64), vec![s, d], 400),
        (copy_request((SIZE, 0), (SIZE - 1, 0), 64), vec![s, d], 400),
        // Other methods.
        (
            String::from_utf8(good.clone())
                .unwrap()
                .replacen("POST", "GET", 1)
                .into_bytes(),
            vec![s, d],
            405,
        ),
    ] {
        let output = exchange(&fixture, &request, &fds);
        let (found, state) = answer(&output);
        let text = String::from_utf8_lossy(&request);
        assert_eq!((found, state.as_str()), (status, "untouched"), "{text}");
        if status == 405 {
            assert!(split(&output).0.contains("allow: post\r\n"), "{text}");
        }
        settle(&fixture);
        assert_eq!(
            (
                copies_of(&source),
                copies_of(&destination),
                host.open_copies()
            ),
            (1, 1, 1),
            "{text}"
        );
    }
    assert_eq!(calls(&helper, from, Operation::CopyD2d), 0);
    assert_eq!(read_allocation(&destination, 0, SIZE as usize), guard);
    assert_released(&helper);
    assert_eq!(counted(&fixture, GpuCopyOutcome::Invalid), 15);
    // The helper still serves a good request.
    let (status, state) = exchange_copy(&fixture, &good, &[s, d]);
    assert_eq!((status, state.as_str()), (200, "done"));
    settle(&fixture);
    assert_released(&helper);
}

#[test]
fn gpu_copy_over_the_open_copy_cap_is_503_untouched() {
    let env = racer_io::Env::host();
    let helper = helper_with_options(
        &[None],
        GpuOptions {
            max_copies: 1,
            ..GpuOptions::default()
        },
        |_| {},
    );
    let simulation = simulation(&helper);
    let fixture = gpu_fixture(&env, &ready(&helper));
    let source = allocate(&helper, 0, SIZE);
    let destination = allocate(&helper, 0, SIZE);
    let fds = [source.as_raw_fd(), destination.as_raw_fd()];
    let from = trace_len(&helper);
    simulation.pause();
    let mut first = fixture.connect();
    send_with_fds(&first, &copy_request((SIZE, 0), (SIZE, 0), 64), &fds);
    pump_until(&fixture, "first copy submitted", || {
        calls(&helper, from, Operation::CopyD2d) == 1
    });
    let (status, state) = exchange_copy(&fixture, &copy_request((SIZE, 0), (SIZE, 64), 64), &fds);
    assert_eq!((status, state.as_str()), (503, "untouched"));
    assert_eq!(calls(&helper, from, Operation::CopyD2d), 1);
    simulation.resume();
    let (status, state) = answer(&fixture.receive(&mut first, true));
    assert_eq!((status, state.as_str()), (200, "done"));
    settle(&fixture);
    assert_released(&helper);
    assert_eq!(counted(&fixture, GpuCopyOutcome::Overloaded), 1);
    assert_eq!(counted(&fixture, GpuCopyOutcome::Done), 1);
}

#[test]
fn gpu_copy_failures_after_submission_are_500_unknown() {
    let env = racer_io::Env::host();
    for operation in [Operation::CopyD2d, Operation::EventQuery] {
        let helper = helper_with(&[None, None], move |simulation| {
            simulation.fault(operation, -5)
        });
        let fixture = gpu_fixture(&env, &ready(&helper));
        let source = allocate(&helper, 0, SIZE);
        let destination = allocate(&helper, 1, SIZE);
        let (status, state) = exchange_copy(
            &fixture,
            &copy_request((SIZE, 0), (SIZE, 0), 64),
            &[source.as_raw_fd(), destination.as_raw_fd()],
        );
        assert_eq!((status, state.as_str()), (500, "unknown"), "{operation:?}");
        settle(&fixture);
        assert_released(&helper);
        assert_eq!((copies_of(&source), copies_of(&destination)), (1, 1));
        assert_eq!(counted(&fixture, GpuCopyOutcome::Unknown), 1);
    }
}

#[test]
fn client_disconnect_after_submission_keeps_imports_until_the_fence() {
    let env = racer_io::Env::host();
    let helper = helper(&[None, None]);
    let simulation = simulation(&helper);
    let fixture = gpu_fixture(&env, &ready(&helper));
    let source = allocate(&helper, 0, SIZE);
    let destination = allocate(&helper, 1, SIZE);
    let bytes = fill(&source, 0x61);
    let guard = fill(&destination, 0x16);
    let from = trace_len(&helper);
    simulation.pause();
    let socket = fixture.connect();
    send_with_fds(
        &socket,
        &copy_request((SIZE, 100), (SIZE, 200), 4096),
        &[source.as_raw_fd(), destination.as_raw_fd()],
    );
    pump_until(&fixture, "copy submitted", || {
        calls(&helper, from, Operation::CopyD2d) == 1
    });
    drop(socket);
    settle(&fixture);
    // The client is gone, but the GPU may still use both mappings.
    assert_eq!(live(&helper).imports, 2);
    assert_eq!(helper.open_copies(), 1);
    simulation.resume();
    assert_released(&helper);
    assert_copied(&destination, &guard, &bytes, 100, 200, 4096);
    assert_eq!((copies_of(&source), copies_of(&destination)), (1, 1));
    assert_eq!(counted(&fixture, GpuCopyOutcome::Canceled), 1);
    assert_no_body_leases(&fixture);
}

/// A lazy slot in `auto` mode, as the app makes it in a `cuda` build.
fn lazy(loader: crate::gpu::Loader) -> Arc<GpuSlot> {
    lazy_with(loader, Default::default())
}

fn lazy_with(
    loader: crate::gpu::Loader,
    telemetry: Arc<crate::gpu_telemetry::GpuTelemetry>,
) -> Arc<GpuSlot> {
    let mut config = crate::test_support::cluster::config(false);
    config.enable_gpu = GpuMode::Auto;
    let slot = crate::app::gpu_slot(&config, true, telemetry.clone(), loader).unwrap();
    telemetry.attach_slot(slot.clone());
    slot
}

/// A loader like [`counted_loader`] on two GPUs that first waits for
/// `gate`, standing in for a CUDA initialization that stalls.
fn gated_loader(
    calls: &Arc<AtomicUsize>,
    gate: std::sync::mpsc::Receiver<()>,
) -> crate::gpu::Loader {
    let load = counted_loader(2, calls);
    Box::new(move || {
        let _ = gate.recv();
        load()
    })
}

fn render(telemetry: &crate::gpu_telemetry::GpuTelemetry) -> String {
    let mut out = String::new();
    telemetry.write(&mut out).unwrap();
    out
}

#[test]
/// `auto` touches no GPU for host reads or metrics. The first GPU copy
/// starts the helper once, and later copies reuse it.
fn auto_starts_the_gpu_on_the_first_gpu_copy_only() {
    let env = racer_io::Env::host();
    let calls = Arc::new(AtomicUsize::new(0));
    let telemetry = Arc::new(crate::gpu_telemetry::GpuTelemetry::default());
    let slot = lazy_with(counted_loader(2, &calls), telemetry.clone());
    let fixture = gpu_fixture(&env, &slot);
    let memfd = Memfd::new();
    let output = exchange(
        &fixture,
        &direct_request(
            "host-read",
            "Racer-Destination-Offset: 0\r\nRacer-Destination-Length: 5\r\n",
        ),
        &[memfd.file.as_raw_fd()],
    );
    assert!(split(&output).0.starts_with("http/1.1 200"));
    settle(&fixture);
    let text = render(&telemetry);
    assert!(text.contains("racer_gpu_standby 1\n"), "{text}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(slot.standby());
    // The first GPU copy starts the helper. Host memory is not a GPU
    // allocation, so the import rejects this one.
    let host = Memfd::new();
    host.file.set_len(SIZE).unwrap();
    let fds = [host.file.as_raw_fd(), host.file.as_raw_fd()];
    let (status, state) = exchange_copy(&fixture, &copy_request((SIZE, 0), (SIZE, 64), 64), &fds);
    assert_eq!((status, state.as_str()), (400, "untouched"));
    settle(&fixture);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!slot.standby());
    let text = render(&telemetry);
    assert!(text.contains("racer_gpu_standby 0\n"), "{text}");
    assert!(text.contains("racer_gpu_enabled 1\n"), "{text}");
    let helper = slot.get().unwrap().clone();
    let source = allocate(&helper, 0, SIZE);
    let destination = allocate(&helper, 1, SIZE);
    let bytes = fill(&source, 0x7e);
    let guard = fill(&destination, 0xe7);
    let (status, state) = exchange_copy(
        &fixture,
        &copy_request((SIZE, 8), (SIZE, 16), 1024),
        &[source.as_raw_fd(), destination.as_raw_fd()],
    );
    assert_eq!((status, state.as_str()), (200, "done"));
    assert_copied(&destination, &guard, &bytes, 8, 16, 1024);
    settle(&fixture);
    assert_released(&helper);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(host.open_copies(), 1);
}

#[test]
/// Concurrent first GPU copies share one start.
fn concurrent_first_gpu_copies_start_the_helper_once() {
    let env = racer_io::Env::host();
    let calls = Arc::new(AtomicUsize::new(0));
    let slot = lazy(counted_loader(1, &calls));
    let fixture = gpu_fixture(&env, &slot);
    let host = Memfd::new();
    host.file.set_len(SIZE).unwrap();
    let request = copy_request((SIZE, 0), (SIZE, 64), 64);
    let mut sockets: Vec<_> = (0..4)
        .map(|_| {
            let socket = fixture.connect();
            send_with_fds(
                &socket,
                &request,
                &[host.file.as_raw_fd(), host.file.as_raw_fd()],
            );
            socket
        })
        .collect();
    for socket in &mut sockets {
        let (status, state) = answer(&fixture.receive(socket, true));
        assert_eq!((status, state.as_str()), (400, "untouched"));
    }
    drop(sockets);
    settle(&fixture);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(slot.get().is_some());
    assert_eq!(host.open_copies(), 1);
}

#[test]
/// A client that hangs up while the GPU start stalls never reaches the GPU:
/// nothing is imported and its descriptors close.
fn client_disconnect_before_submission_releases_everything() {
    let env = racer_io::Env::host();
    let calls = Arc::new(AtomicUsize::new(0));
    let (open, gate) = std::sync::mpsc::channel();
    let slot = lazy(gated_loader(&calls, gate));
    let fixture = gpu_fixture(&env, &slot);
    let source = Memfd::new();
    let destination = Memfd::new();
    let socket = fixture.connect();
    send_with_fds(
        &socket,
        &copy_request((SIZE, 0), (SIZE, 0), 64),
        &[source.file.as_raw_fd(), destination.file.as_raw_fd()],
    );
    for _ in 0..16 {
        fixture.pump(16);
    }
    assert!(slot.standby());
    assert_eq!(fixture.listeners.active_connections(), 1);
    drop(socket);
    settle(&fixture);
    assert_eq!((source.open_copies(), destination.open_copies()), (1, 1));
    assert_eq!(counted(&fixture, GpuCopyOutcome::Canceled), 1);
    open.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while slot.standby() {
        assert!(Instant::now() < deadline, "start did not finish");
        std::thread::yield_now();
    }
    let helper = slot.get().unwrap().clone();
    assert_eq!(
        calls_from_start(&helper, Operation::Import),
        0,
        "nothing was imported"
    );
    assert_released(&helper);
}

/// Calls to `operation` since the simulation started.
fn calls_from_start(helper: &GpuHelper, operation: Operation) -> usize {
    calls(helper, 0, operation)
}

#[test]
/// A GPU copy that expires or is canceled while the GPU start stalls gets
/// 503 untouched and releases its connection; the shared start keeps going
/// and a later copy uses the helper it started.
fn stalled_gpu_start_honors_request_expiry_and_cancellation() {
    let env = racer_io::Env::host();
    for mode in ["expire", "cancel"] {
        let calls = Arc::new(AtomicUsize::new(0));
        let (open, gate) = std::sync::mpsc::channel();
        let slot = lazy(gated_loader(&calls, gate));
        let mut fixture = gpu_fixture(&env, &slot);
        let timeout = Duration::from_millis(200);
        if mode == "expire" {
            fixture.listeners = fixture.listeners.with_request_timeout(timeout);
        }
        let source = Memfd::new();
        let destination = Memfd::new();
        let mut socket = fixture.connect();
        send_with_fds(
            &socket,
            &copy_request((SIZE, 0), (SIZE, 0), 64),
            &[source.file.as_raw_fd(), destination.file.as_raw_fd()],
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
        let (status, state) = answer(&fixture.receive(&mut socket, true));
        assert_eq!((status, state.as_str()), (503, "untouched"), "{mode}");
        settle(&fixture);
        assert_eq!((source.open_copies(), destination.open_copies()), (1, 1));
        assert_eq!(counted(&fixture, GpuCopyOutcome::Canceled), 1, "{mode}");
        open.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while slot.standby() {
            assert!(Instant::now() < deadline, "{mode}: start did not finish");
            std::thread::yield_now();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{mode}");
        let helper = slot.get().unwrap().clone();
        assert_released(&helper);
        if mode != "expire" {
            continue;
        }
        fixture.listeners = fixture
            .listeners
            .with_request_timeout(Duration::from_secs(30));
        let source = allocate(&helper, 0, SIZE);
        let destination = allocate(&helper, 1, SIZE);
        let bytes = fill(&source, 0x3c);
        let guard = fill(&destination, 0xc3);
        let (status, state) = exchange_copy(
            &fixture,
            &copy_request((SIZE, 0), (SIZE, 0), 64),
            &[source.as_raw_fd(), destination.as_raw_fd()],
        );
        assert_eq!((status, state.as_str()), (200, "done"), "{mode}");
        assert_copied(&destination, &guard, &bytes, 0, 0, 64);
        settle(&fixture);
        assert_released(&helper);
    }
}

#[test]
/// A copy that is on the GPU when its request expires still reports what
/// the destination holds: done once its fence completes in time, unknown
/// when it does not.
fn expiry_during_a_running_copy_waits_briefly_for_its_outcome() {
    let env = racer_io::Env::host();
    for finish in [true, false] {
        let helper = helper(&[None]);
        let simulation = simulation(&helper);
        let mut fixture = gpu_fixture(&env, &ready(&helper));
        let timeout = Duration::from_millis(200);
        fixture.listeners = fixture.listeners.with_request_timeout(timeout);
        let source = allocate(&helper, 0, SIZE);
        let destination = allocate(&helper, 0, SIZE);
        let from = trace_len(&helper);
        simulation.pause();
        let mut socket = fixture.connect();
        let started = Instant::now();
        send_with_fds(
            &socket,
            &copy_request((SIZE, 0), (SIZE, 64), 64),
            &[source.as_raw_fd(), destination.as_raw_fd()],
        );
        pump_until(&fixture, "copy submitted", || {
            calls(&helper, from, Operation::CopyD2d) == 1
        });
        std::thread::sleep(
            (started + timeout + Duration::from_millis(20))
                .saturating_duration_since(Instant::now()),
        );
        // Let the route see the expiry and start its short wait.
        for _ in 0..16 {
            fixture.pump(16);
        }
        if finish {
            simulation.resume();
        }
        let (status, state) = answer(&fixture.receive(&mut socket, true));
        let expected = if finish {
            (200, "done")
        } else {
            (500, "unknown")
        };
        assert_eq!((status, state.as_str()), expected);
        settle(&fixture);
        if !finish {
            // The imports stay until the fence completes.
            assert_eq!(live(&helper).imports, 2);
            simulation.resume();
        }
        assert_released(&helper);
    }
}
