//! The GPU helper on simulated GPUs: imports, releases, and copies.
use super::testing::*;
use super::*;

#[test]
fn queue_wake_ends_a_wait_early() {
    let queue = Arc::new(Queue::new(1));
    let waker = queue.clone();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        waker.wake();
    });
    let started = std::time::Instant::now();
    let (tasks, closed) = queue.take(Some(std::time::Duration::from_secs(30)));
    handle.join().unwrap();
    assert!(tasks.is_empty() && !closed);
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

#[test]
fn helper_reports_devices_and_no_leaks() {
    let helper = helper(&[None, Some(1)]);
    assert_eq!(helper.devices().len(), 2);
    assert_eq!(helper.devices()[1].numa_node, Some(1));
    assert!(helper.leaked() == 0);
}

#[test]
fn full_queue_is_overloaded() {
    use racer_gpu::simulation::{GRANULARITY, SimDevice, Simulation};
    let simulation = Simulation::new(vec![SimDevice::new(0)]);
    let _environment = simulation.enter();
    let gpu = racer_gpu::Gpu::load().unwrap();
    let context = gpu.context(0).unwrap();
    let import = Arc::new(
        context
            .import(
                simulation.allocate(0, GRANULARITY),
                GRANULARITY,
                0..GRANULARITY,
            )
            .unwrap(),
    );
    let queue = Queue::new(1);
    let (reply, _answer) = oneshot::channel();
    queue
        .control(Task::Release {
            id: 1,
            reply: Some(reply),
        })
        .unwrap();
    assert_eq!(
        queue.control(Task::Adopt { id: 2, import }),
        Err(Error::Overloaded)
    );
    assert_eq!(queue.admit(true), Err(Error::Overloaded), "a copy too");
    let (reply, _answer) = oneshot::channel();
    queue
        .control(Task::Release {
            id: 3,
            reply: Some(reply),
        })
        .unwrap();
    assert_eq!(queue.queued(), 2);
    queue.close();
    assert_eq!(queue.admit(false), Err(Error::Unavailable));
}

#[test]
fn release_after_import_reports_success() {
    let helper = helper(&[None]);
    let (id, fd) = import(&helper, 0);
    assert_eq!(helper.open_requests(), 1);
    let (reply, done) = oneshot::channel();
    helper.release(id, Some(reply)).unwrap();
    assert_eq!(futures::executor::block_on(done).unwrap(), Ok(()));
    assert_eq!(helper.open_requests(), 0);
    assert_eq!(live(&helper).imports, 0);
    assert_eq!(helper.leaked(), 0);
    drop(fd);
}

#[test]
fn release_before_import_answer_is_forwarded() {
    let helper = helper(&[None]);
    let size = racer_gpu::simulation::GRANULARITY;
    let fd = allocate(&helper, 0, size);
    let (id, answer) = helper
        .import(fd.try_clone().unwrap(), size, 0..size, None)
        .unwrap();
    let (reply, done) = oneshot::channel();
    helper.release(id, Some(reply)).unwrap();
    assert_eq!(futures::executor::block_on(answer).unwrap(), Ok(0));
    assert_eq!(futures::executor::block_on(done).unwrap(), Ok(()));
    assert_eq!(helper.open_requests(), 0);
    assert_eq!(live(&helper).imports, 0);
    assert_eq!(helper.leaked(), 0);
    drop(fd);
}

fn uuid_field(index: u8) -> [u8; 16] {
    [index; 16]
}

/// Import an allocation on GPU `ordinal` with an optional UUID, returning
/// the answer and the number of import attempts the coordinator made.
fn import_on_four_gpus(helper: &GpuHelper, ordinal: i32, uuid: Option<u8>) -> (Result<i32>, usize) {
    let size = racer_gpu::simulation::GRANULARITY;
    let fd = allocate(helper, ordinal, size);
    let from = trace_len(helper);
    let (id, answer) = helper
        .import(fd, size, 0..size, uuid.map(uuid_field))
        .unwrap();
    let answer = futures::executor::block_on(answer).unwrap();
    let imports = calls(helper, from, racer_gpu::simulation::Operation::Import);
    if answer.is_ok() {
        let (reply, done) = oneshot::channel();
        helper.release(id, Some(reply)).unwrap();
        assert_eq!(futures::executor::block_on(done).unwrap(), Ok(()));
    }
    (answer, imports)
}

#[test]
fn import_uuid_selects_a_nonzero_ordinal_first() {
    let helper = helper(&[None; 4]);
    let (answer, imports) = import_on_four_gpus(&helper, 3, Some(3));
    assert_eq!(answer, Ok(3));
    assert_eq!(imports, 1, "only the named GPU is tried");
}

#[test]
fn import_without_uuid_tries_each_gpu() {
    let helper = helper(&[None; 4]);
    let (answer, imports) = import_on_four_gpus(&helper, 3, None);
    assert_eq!(answer, Ok(3));
    assert_eq!(imports, 4);
}

#[test]
fn import_unknown_uuid_is_not_implemented() {
    let helper = helper(&[None; 4]);
    let (answer, imports) = import_on_four_gpus(&helper, 3, Some(9));
    assert_eq!(answer, Err(Error::NotImplemented));
    assert_eq!(imports, 0, "nothing is imported");
}

#[test]
fn import_wrong_uuid_still_finds_the_owning_gpu() {
    let helper = helper(&[None; 4]);
    let (answer, imports) = import_on_four_gpus(&helper, 2, Some(1));
    assert_eq!(answer, Ok(2));
    // GPU 1 first, then 0, then 2.
    assert_eq!(imports, 3);
}

#[test]
fn shutdown_releases_imports() {
    let helper = helper(&[None]);
    let simulation = helper.run(simulation);
    let (_id, fd) = import(&helper, 0);
    assert_eq!(simulation.live().imports, 1);
    drop(helper);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while simulation.live().imports != 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(simulation.live().imports, 0);
    drop(fd);
}

use racer_gpu::simulation::{GRANULARITY, Operation, SimDevice, read_allocation, write_allocation};

/// Every allocation in these tests.
const SIZE: u64 = 2 * GRANULARITY;

#[test]
fn fence_poll_nap_is_bounded() {
    assert!(POLL_MIN <= POLL_MAX);
    assert!(POLL_MAX <= Duration::from_micros(100));
}

/// Fill `fd` with bytes that depend on `seed`, and return them.
fn fill(fd: &OwnedFd, seed: u8) -> Vec<u8> {
    let bytes: Vec<u8> = (0..SIZE).map(|i| (i % 251) as u8 ^ seed).collect();
    write_allocation(fd, 0, &bytes);
    bytes
}

/// Start copying `length` bytes from `source` at `from` to `destination` at
/// `to`.
fn start(
    helper: &Arc<GpuHelper>,
    source: &OwnedFd,
    from: u64,
    destination: &OwnedFd,
    to: u64,
    length: u64,
) -> GpuCopy {
    helper
        .copy(
            side(source, SIZE, from),
            side(destination, SIZE, to),
            length,
        )
        .unwrap()
}

/// Copy and wait for the outcome.
fn copy(
    helper: &Arc<GpuHelper>,
    source: &OwnedFd,
    from: u64,
    destination: &OwnedFd,
    to: u64,
    length: u64,
) -> CopyOutcome {
    futures::executor::block_on(start(helper, source, from, destination, to, length))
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

/// Wait for `condition`, bounded.
fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(std::time::Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn copies_on_one_gpu_land_inside_the_destination_window() {
    let helper = helper(&[None, None]);
    let source = allocate(&helper, 1, SIZE);
    let destination = allocate(&helper, 1, SIZE);
    let bytes = fill(&source, 0x11);
    let guard = fill(&destination, 0x77);
    let from = trace_len(&helper);
    let (at, to, length) = (100, GRANULARITY - 50, 4096);
    assert_eq!(
        copy(&helper, &source, at, &destination, to, length),
        CopyOutcome::Done
    );
    assert_copied(&destination, &guard, &bytes, at, to, length);
    assert_eq!(calls(&helper, from, Operation::CopyD2d), 1);
    assert_eq!(calls(&helper, from, Operation::PeerAccess), 0);
    assert_eq!(calls(&helper, from, Operation::ImportGrant), 0);
    assert_released(&helper);
    assert_eq!(
        read_allocation(&source, 0, SIZE as usize),
        bytes,
        "source unchanged"
    );
}

#[test]
fn two_descriptors_for_one_allocation_copy_without_overlap() {
    let helper = helper(&[None]);
    let source = allocate(&helper, 0, SIZE);
    let destination = source.try_clone().unwrap();
    let bytes = fill(&source, 0x6d);
    let from = trace_len(&helper);
    let (at, to, length) = (0, GRANULARITY + 32, 4096);
    assert_eq!(
        copy(&helper, &source, at, &destination, to, length),
        CopyOutcome::Done
    );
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
    assert_released(&helper);
}

#[test]
fn copies_across_gpus_grant_the_destination_read_access() {
    let helper = helper(&[None, None]);
    for (owner, reader) in [(0, 1), (1, 0)] {
        let source = allocate(&helper, owner, SIZE);
        let destination = allocate(&helper, reader, SIZE);
        let bytes = fill(&source, 0x5a);
        let guard = fill(&destination, 0xa5);
        let from = trace_len(&helper);
        let (at, to, length) = (GRANULARITY + 3, 7, GRANULARITY - 3);
        assert_eq!(
            copy(&helper, &source, at, &destination, to, length),
            CopyOutcome::Done
        );
        assert_copied(&destination, &guard, &bytes, at, to, length);
        assert_eq!(calls(&helper, from, Operation::PeerAccess), 1);
        assert_eq!(calls(&helper, from, Operation::ImportGrant), 1);
        assert_eq!(calls(&helper, from, Operation::CopyD2d), 1);
        assert_released(&helper);
    }
}

#[test]
fn copies_without_peer_access_fail_before_device_work() {
    let helper = helper_with(&[None, None], |simulation| {
        simulation.set_peer_access(1, 0, false)
    });
    let source = allocate(&helper, 0, SIZE);
    let destination = allocate(&helper, 1, SIZE);
    fill(&source, 0x01);
    let guard = fill(&destination, 0x02);
    let from = trace_len(&helper);
    assert_eq!(
        copy(&helper, &source, 0, &destination, 0, 64),
        CopyOutcome::Untouched(Error::NotImplemented)
    );
    assert_eq!(calls(&helper, from, Operation::PeerAccess), 1);
    assert_eq!(calls(&helper, from, Operation::ImportGrant), 0);
    assert_eq!(calls(&helper, from, Operation::CopyD2d), 0);
    assert_eq!(read_allocation(&destination, 0, SIZE as usize), guard);
    assert_released(&helper);
    // Peer access is one way: GPU 0 can still read GPU 1.
    assert_eq!(
        copy(&helper, &destination, 0, &source, 0, 64),
        CopyOutcome::Done
    );
    assert_released(&helper);
}

#[test]
fn a_failed_read_grant_fails_before_device_work() {
    let helper = helper_with(&[None, None], |simulation| {
        simulation.fault(Operation::ImportGrant, -5)
    });
    let source = allocate(&helper, 0, SIZE);
    let destination = allocate(&helper, 1, SIZE);
    fill(&source, 0x03);
    let guard = fill(&destination, 0x04);
    let from = trace_len(&helper);
    assert_eq!(
        copy(&helper, &source, 0, &destination, 0, 64),
        CopyOutcome::Untouched(Error::NotImplemented)
    );
    assert_eq!(calls(&helper, from, Operation::PeerAccess), 1);
    assert_eq!(calls(&helper, from, Operation::ImportGrant), 1);
    assert_eq!(calls(&helper, from, Operation::Stream), 0);
    assert_eq!(calls(&helper, from, Operation::CopyD2d), 0);
    assert_eq!(calls(&helper, from, Operation::EventRecord), 0);
    assert_eq!(read_allocation(&destination, 0, SIZE as usize), guard);
    assert_released(&helper);
}

#[test]
fn copies_touching_an_unmanaged_gpu_are_not_implemented() {
    let mut devices = vec![SimDevice::new(0), SimDevice::new(1)];
    // Prohibited compute mode: the helper does not use it.
    devices[1].compute_mode = 2;
    let helper = helper_on(devices, GpuOptions::default(), |_| {});
    assert_eq!(helper.devices().len(), 1);
    let managed = allocate(&helper, 0, SIZE);
    let unmanaged = allocate(&helper, 1, SIZE);
    let from = trace_len(&helper);
    for (source, destination) in [(&unmanaged, &managed), (&managed, &unmanaged)] {
        assert_eq!(
            copy(&helper, source, 0, destination, 0, 64),
            CopyOutcome::Untouched(Error::NotImplemented)
        );
    }
    assert_eq!(calls(&helper, from, Operation::CopyD2d), 0);
    assert_released(&helper);
}

#[test]
fn bad_windows_and_descriptors_leave_the_destination_untouched() {
    let helper = helper(&[None]);
    let source = allocate(&helper, 0, SIZE);
    let destination = allocate(&helper, 0, SIZE);
    let guard = fill(&destination, 0x44);
    // Refused before anything is queued.
    for (from, to, length) in [
        (SIZE - 1, 0, 2),
        (0, SIZE, 1),
        (0, SIZE - 8, 9),
        (0, 0, 0),
        (u64::MAX, 0, 1),
        (0, u64::MAX, 2),
    ] {
        assert!(
            matches!(
                helper.copy(
                    side(&source, SIZE, from),
                    side(&destination, SIZE, to),
                    length
                ),
                Err(Error::InvalidRequest)
            ),
            "{from} {to} {length}"
        );
    }
    assert_eq!(helper.open_copies(), 0);
    let host = {
        let fd = unsafe { libc::memfd_create(c"not-a-gpu".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        let fd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
        std::fs::File::from(fd.try_clone().unwrap())
            .set_len(SIZE)
            .unwrap();
        fd
    };
    let from = trace_len(&helper);
    for (source, destination) in [
        // A descriptor that is not a GPU allocation.
        (side(&host, SIZE, 0), side(&destination, SIZE, 0)),
        (side(&source, SIZE, 0), side(&host, SIZE, 0)),
        // A declared size past the allocation, or off the granularity.
        (side(&source, 2 * SIZE, 0), side(&destination, SIZE, 0)),
        (side(&source, SIZE, 0), side(&destination, SIZE - 1, 0)),
    ] {
        let copy = helper.copy(source, destination, 64).unwrap();
        assert_eq!(
            futures::executor::block_on(copy),
            CopyOutcome::Untouched(Error::InvalidRequest)
        );
    }
    assert_eq!(calls(&helper, from, Operation::CopyD2d), 0);
    assert_eq!(read_allocation(&destination, 0, SIZE as usize), guard);
    assert_released(&helper);
    // One allocation may be both sides when the windows do not overlap.
    let bytes = fill(&source, 0x99);
    assert_eq!(
        copy(&helper, &source, 0, &source, GRANULARITY, 4096),
        CopyOutcome::Done
    );
    assert_eq!(
        read_allocation(&source, GRANULARITY, 4096),
        bytes[..4096].to_vec()
    );
    assert_released(&helper);
}

#[test]
fn the_open_copy_cap_is_overloaded_until_a_copy_ends() {
    let helper = helper_with_options(
        &[None],
        GpuOptions {
            max_copies: 1,
            ..GpuOptions::default()
        },
        |_| {},
    );
    let simulation = helper.run(simulation);
    let source = allocate(&helper, 0, SIZE);
    let destination = allocate(&helper, 0, SIZE);
    simulation.pause();
    let first = start(&helper, &source, 0, &destination, 0, 64);
    assert_eq!(helper.open_copies(), 1);
    assert!(matches!(
        helper.copy(side(&source, SIZE, 0), side(&destination, SIZE, 64), 64),
        Err(Error::Overloaded)
    ));
    simulation.resume();
    assert_eq!(futures::executor::block_on(first), CopyOutcome::Done);
    assert_released(&helper);
    assert_eq!(
        copy(&helper, &source, 0, &destination, 64, 64),
        CopyOutcome::Done
    );
    assert_released(&helper);
}

#[test]
fn copy_and_fence_faults_after_submission_are_unknown() {
    for operation in [
        Operation::CopyD2d,
        Operation::EventRecord,
        Operation::EventQuery,
    ] {
        let helper = helper_with(&[None, None], move |simulation| {
            simulation.fault(operation, -5)
        });
        let source = allocate(&helper, 0, SIZE);
        let destination = allocate(&helper, 1, SIZE);
        assert_eq!(
            copy(&helper, &source, 0, &destination, 0, 64),
            CopyOutcome::Unknown,
            "{operation:?}"
        );
        assert_released(&helper);
        // The executor recovers for the next copy.
        assert_eq!(
            copy(&helper, &source, 0, &destination, 0, 64),
            CopyOutcome::Done
        );
        assert_released(&helper);
    }
}

#[test]
fn a_failed_drain_leaks_the_imports_on_purpose() {
    let helper = helper_with(&[None], |simulation| {
        simulation.fault(Operation::CopyD2d, -5);
        simulation.fault(Operation::StreamSync, -5);
    });
    let source = allocate(&helper, 0, SIZE);
    let destination = allocate(&helper, 0, SIZE);
    assert_eq!(
        copy(&helper, &source, 0, &destination, 0, 64),
        CopyOutcome::Unknown
    );
    eventually("copy released", || helper.open_copies() == 0);
    assert_eq!(helper.leaked(), 1);
    assert_eq!(live(&helper).imports, 2, "kept mapped for the lost stream");
    assert_eq!(helper.open_requests(), 0);
    // A fresh stream serves the next copy.
    assert_eq!(
        copy(&helper, &source, 0, &destination, 64, 64),
        CopyOutcome::Done
    );
}

#[test]
fn a_release_while_a_copy_runs_waits_for_its_fence() {
    let helper = helper(&[None, None]);
    let simulation = helper.run(simulation);
    let source = allocate(&helper, 0, SIZE);
    let destination = allocate(&helper, 1, SIZE);
    let bytes = fill(&source, 0x21);
    let guard = fill(&destination, 0x12);
    let from = trace_len(&helper);
    simulation.pause();
    let copy = start(&helper, &source, 0, &destination, 128, 4096);
    eventually("copy submitted", || {
        calls(&helper, from, Operation::CopyD2d) == 1
    });
    let (reply, mut released) = oneshot::channel();
    helper.release(copy.id(), Some(reply)).unwrap();
    eventually("release taken", || helper.queued(1) == 0);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(released.try_recv(), Ok(None), "answered before the fence");
    assert_eq!(live(&helper).imports, 2);
    assert_eq!(helper.open_copies(), 1);
    simulation.resume();
    assert_eq!(futures::executor::block_on(released), Ok(Ok(())));
    assert_eq!(futures::executor::block_on(copy), CopyOutcome::Done);
    assert_copied(&destination, &guard, &bytes, 0, 128, 4096);
    assert_released(&helper);
}

#[test]
fn dropping_a_running_copy_keeps_its_imports_until_the_fence() {
    let helper = helper(&[None]);
    let simulation = helper.run(simulation);
    let source = allocate(&helper, 0, SIZE);
    let destination = allocate(&helper, 0, SIZE);
    let bytes = fill(&source, 0x31);
    let guard = fill(&destination, 0x13);
    let from = trace_len(&helper);
    simulation.pause();
    let copy = start(&helper, &source, 64, &destination, 0, 512);
    eventually("copy submitted", || {
        calls(&helper, from, Operation::CopyD2d) == 1
    });
    drop(copy);
    eventually("release taken", || helper.queued(0) == 0);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(live(&helper).imports, 2);
    assert_eq!(helper.open_copies(), 1);
    let telemetry = crate::gpu_telemetry::GpuTelemetry::default();
    telemetry.attach_helper(helper.clone());
    let render = || {
        let mut text = String::new();
        telemetry.write(&mut text).unwrap();
        text
    };
    assert!(render().contains("racer_gpu_open_copies 1\n"));
    simulation.resume();
    assert_released(&helper);
    assert!(render().contains("racer_gpu_open_copies 0\n"));
    assert_copied(&destination, &guard, &bytes, 64, 0, 512);
}

#[test]
fn a_release_before_a_copy_starts_cancels_it() {
    let helper = helper(&[None]);
    let simulation = helper.run(simulation);
    let source = allocate(&helper, 0, SIZE);
    let destination = allocate(&helper, 0, SIZE);
    let guard = fill(&destination, 0x55);
    let from = trace_len(&helper);
    simulation.pause();
    // Fill every lane so the next copy waits.
    let running: Vec<GpuCopy> = (0..STREAMS as u64)
        .map(|lane| start(&helper, &source, 0, &destination, lane * 64, 64))
        .collect();
    eventually("lanes busy", || {
        calls(&helper, from, Operation::CopyD2d) == STREAMS
    });
    let mut waiting = start(&helper, &source, 0, &destination, GRANULARITY, 64);
    eventually("copy handed over", || helper.open_requests() == STREAMS + 1);
    waiting.cancel();
    assert_eq!(
        futures::executor::block_on(&mut waiting),
        CopyOutcome::Untouched(Error::Canceled)
    );
    assert_eq!(calls(&helper, from, Operation::CopyD2d), STREAMS);
    assert_eq!(helper.open_copies(), STREAMS);
    simulation.resume();
    for copy in running {
        assert_eq!(futures::executor::block_on(copy), CopyOutcome::Done);
    }
    assert_released(&helper);
    assert_eq!(
        read_allocation(&destination, GRANULARITY, 64),
        guard[GRANULARITY as usize..GRANULARITY as usize + 64].to_vec(),
        "the canceled copy never ran"
    );
}
