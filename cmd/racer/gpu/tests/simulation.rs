//! The CUDA wrapper on simulated GPUs.
#![cfg(feature = "dst")]

use racer_gpu::simulation::{self, Operation, SimDevice, Simulation};
use racer_gpu::{Error, Gpu};
use std::os::fd::OwnedFd;
use std::sync::Arc;

fn simulation(devices: usize) -> (Simulation, racer_gpu::simulation::Environment) {
    let simulation = Simulation::new((0..devices as u8).map(SimDevice::new).collect());
    let environment = simulation.enter();
    (simulation, environment)
}

fn gpu(devices: usize) -> (Gpu, Simulation, racer_gpu::simulation::Environment) {
    let (simulation, environment) = simulation(devices);
    let gpu = Gpu::load().unwrap();
    (gpu, simulation, environment)
}

fn allocation(simulation: &Simulation, ordinal: i32) -> (OwnedFd, u64) {
    let size = 2 * simulation::GRANULARITY;
    (simulation.allocate(ordinal, size), size)
}

#[test]
fn discovery_reports_simulated_devices() {
    let (gpu, _simulation, _environment) = gpu(2);
    let devices = gpu.devices().unwrap();
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[0].ordinal, 0);
    assert_eq!(devices[1].ordinal, 1);
    assert!(devices.iter().all(|device| device.usable()));
    assert_eq!(devices[0].display_id(), racer_gpu::display_id(&[0; 16]));
    assert!(gpu.context(2).is_err());
}

#[test]
fn imports_keep_their_window_and_ordinal() {
    let (gpu, simulation, _environment) = gpu(2);
    let context = gpu.context(1).unwrap();
    let (fd, size) = allocation(&simulation, 1);
    let import = context.import(fd, size, 4096..8192).unwrap();
    assert_eq!(import.ordinal(), 1);
    assert_eq!(import.size(), size);
    assert_eq!(import.window(), 4096..8192);
    drop((import, context));
    assert_eq!(gpu.leaked(), 0);
    assert_eq!(simulation.live().imports, 0);
}

#[test]
fn imports_reject_other_gpus_and_bad_sizes() {
    let (gpu, simulation, _environment) = gpu(2);
    let context = gpu.context(0).unwrap();
    let (fd, size) = allocation(&simulation, 1);
    assert_eq!(
        context.import(fd, size, 0..size).err(),
        Some(Error::WrongDevice)
    );
    let (fd, size) = allocation(&simulation, 0);
    assert_eq!(
        context
            .import(fd.try_clone().unwrap(), size - 1, 0..1)
            .err(),
        Some(Error::InvalidRequest)
    );
    assert_eq!(
        context.import(fd, size, 0..0).err(),
        Some(Error::InvalidRange)
    );
}

#[test]
fn events_and_fences_round_trip() {
    let (gpu, _simulation, _environment) = gpu(1);
    let context = gpu.context(0).unwrap();
    let stream = context.stream().unwrap();
    let pool = context.event_pool(1);
    let fence = stream.fence_in(&pool).unwrap();
    assert_eq!(fence.ordinal(), 0);
    assert!(fence.poll().unwrap());
    drop(fence);
    let fence = stream.fence().unwrap();
    fence.wait().unwrap();
    drop(fence);
    assert_eq!(pool.idle(), 1);
    assert!(pool.created() >= 1);
}

#[test]
fn faults_are_reported_and_traced() {
    let (gpu, simulation, _environment) = gpu(1);
    simulation.fault(Operation::Context, -4);
    assert_eq!(gpu.context(0).err(), Some(Error::WrongDevice));
    let context = gpu.context(0).unwrap();
    let (fd, size) = allocation(&simulation, 0);
    simulation.fault(Operation::Import, -5);
    assert_eq!(
        context.import(fd, size, 0..size).err(),
        Some(Error::Driver(0))
    );
    assert!(
        simulation
            .trace()
            .iter()
            .any(|event| event.operation == Operation::Import && event.result == -5)
    );
    drop(context);
    assert_eq!(gpu.leaked(), 0);
}

#[test]
fn dropping_resources_releases_everything() {
    let (gpu, simulation, _environment) = gpu(1);
    let context = gpu.context(0).unwrap();
    let (fd, size) = allocation(&simulation, 0);
    let import = Arc::new(context.import(fd, size, 0..size).unwrap());
    let stream = context.stream().unwrap();
    let fence = stream.fence().unwrap();
    drop(fence);
    drop(stream);
    drop(import);
    drop(context);
    assert_eq!(gpu.leaked(), 0);
    assert_eq!(
        simulation.live(),
        simulation::Live::default(),
        "all simulated resources are gone"
    );
}

/// Fill a simulated allocation with a recognizable pattern.
fn pattern(fd: &OwnedFd, size: u64, seed: u8) -> Vec<u8> {
    let bytes: Vec<u8> = (0..size).map(|i| (i % 251) as u8 ^ seed).collect();
    simulation::write_allocation(fd, 0, &bytes);
    bytes
}

/// Open descriptors in this process that refer to the same file as `fd`.
fn open_copies(fd: &OwnedFd) -> usize {
    use std::os::unix::fs::MetadataExt;
    let file = std::fs::File::from(fd.try_clone().unwrap());
    let target = file.metadata().unwrap();
    drop(file);
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| std::fs::metadata(entry.ok()?.path()).ok())
        .filter(|found| (found.dev(), found.ino()) == (target.dev(), target.ino()))
        .count()
}

#[test]
fn device_copies_land_inside_both_windows() {
    let (gpu, simulation, _environment) = gpu(1);
    let context = gpu.context(0).unwrap();
    let (source_fd, size) = allocation(&simulation, 0);
    let (destination_fd, _) = allocation(&simulation, 0);
    let source_bytes = pattern(&source_fd, size, 0x11);
    let before = pattern(&destination_fd, size, 0x77);
    let source = context
        .import(source_fd.try_clone().unwrap(), size, 100..4196)
        .unwrap();
    let destination = context
        .import(destination_fd.try_clone().unwrap(), size, 8000..12096)
        .unwrap();
    let stream = context.stream().unwrap();
    for (to, from, length) in [
        (8000, 99, 10),
        (7999, 100, 10),
        (8000, 100, 4097),
        (12000, 100, 97),
        (8000, 100, 0),
        (u64::MAX, 100, 2),
    ] {
        assert_eq!(
            stream.copy(&destination, to, &source, from, length),
            Err(Error::InvalidRange),
            "{to} {from} {length}"
        );
    }
    assert_eq!(stream.held_imports(), 0, "rejected copies hold nothing");
    stream.copy(&destination, 8000, &source, 100, 4096).unwrap();
    assert_eq!(stream.held_imports(), 2);
    stream.synchronize().unwrap();
    assert_eq!(stream.held_imports(), 0);
    let after = simulation::read_allocation(&destination_fd, 0, size as usize);
    assert_eq!(after[8000..12096], source_bytes[100..4196]);
    assert_eq!(
        after[..8000],
        before[..8000],
        "bytes below the window changed"
    );
    assert_eq!(
        after[12096..],
        before[12096..],
        "bytes above the window changed"
    );
    // The destination must live on the stream's GPU.
    assert_eq!(
        stream.copy(&source, 100, &destination, 8000, 1),
        Ok(()),
        "same GPU in either direction"
    );
    stream.synchronize().unwrap();
    drop((stream, source, destination, context));
    assert_eq!(gpu.leaked(), 0);
    assert_eq!(simulation.live(), simulation::Live::default());
}

#[test]
fn peer_copies_need_peer_access_and_a_grant() {
    let (gpu, simulation, _environment) = gpu(3);
    simulation.set_peer_access(2, 0, false);
    let contexts: Vec<_> = (0..3)
        .map(|ordinal| gpu.context(ordinal).unwrap())
        .collect();
    assert!(contexts[1].can_access_peer(&contexts[0]).unwrap());
    assert!(!contexts[2].can_access_peer(&contexts[0]).unwrap());
    assert!(
        contexts[0].can_access_peer(&contexts[2]).unwrap(),
        "one way only"
    );
    assert!(contexts[2].can_access_peer(&contexts[2]).unwrap());

    let (source_fd, size) = allocation(&simulation, 0);
    let (destination_fd, _) = allocation(&simulation, 1);
    let source_bytes = pattern(&source_fd, size, 0x5a);
    let source = contexts[0]
        .import(source_fd.try_clone().unwrap(), size, 0..size)
        .unwrap();
    let destination = contexts[1]
        .import(destination_fd.try_clone().unwrap(), size, 0..size)
        .unwrap();
    let stream = contexts[1].stream().unwrap();
    assert_eq!(
        stream.copy(&destination, 64, &source, 128, 512),
        Err(Error::WrongDevice),
        "no grant yet"
    );
    let other = contexts[0].stream().unwrap();
    assert_eq!(
        other.copy(&destination, 64, &source, 128, 512),
        Err(Error::WrongDevice),
        "the destination must be on the stream's GPU"
    );
    assert_eq!(
        source.grant_read(&contexts[2]),
        Err(Error::WrongDevice),
        "no peer access"
    );
    source.grant_read(&contexts[1]).unwrap();
    source.grant_read(&contexts[0]).unwrap();
    stream.copy(&destination, 64, &source, 128, 512).unwrap();
    let fence = stream.fence().unwrap();
    fence.wait().unwrap();
    assert_eq!(
        simulation::read_allocation(&destination_fd, 64, 512),
        source_bytes[128..640]
    );
    drop((fence, stream, other, source, destination, contexts));
    assert_eq!(gpu.leaked(), 0);
    assert_eq!(simulation.live(), simulation::Live::default());
}

#[test]
fn fences_hold_imports_until_their_copies_complete() {
    let (gpu, simulation, _environment) = gpu(1);
    let context = gpu.context(0).unwrap();
    let (source_fd, size) = allocation(&simulation, 0);
    let (destination_fd, _) = allocation(&simulation, 0);
    let source_bytes = pattern(&source_fd, size, 0x33);
    let source = context
        .import(source_fd.try_clone().unwrap(), size, 0..size)
        .unwrap();
    let destination = context
        .import(destination_fd.try_clone().unwrap(), size, 0..size)
        .unwrap();
    let stream = context.stream().unwrap();
    let pool = context.event_pool(2);
    let (woken, wake) = std::sync::mpsc::channel();
    simulation.pause();
    stream.copy(&destination, 0, &source, 0, size).unwrap();
    let fence = stream.fence_in(&pool).unwrap();
    stream
        .on_complete(Box::new(move || {
            let _ = woken.send(());
        }))
        .unwrap();
    assert_eq!((stream.held_imports(), fence.held_imports()), (0, 2));
    // The caller lets go; the fence still holds both mappings.
    drop((source, destination));
    assert_eq!(simulation.live().imports, 2);
    assert_eq!(simulation.live().queued_copies, 1);
    assert!(!fence.poll().unwrap());
    assert!(wake.try_recv().is_err(), "callback waits for the copy");
    assert_eq!(
        simulation::read_allocation(&destination_fd, 0, 16),
        vec![0; 16],
        "nothing copied yet"
    );
    simulation.resume();
    wake.recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    assert!(fence.poll().unwrap());
    assert_eq!(fence.held_imports(), 0);
    assert_eq!(simulation.live().imports, 0);
    assert_eq!(
        simulation::read_allocation(&destination_fd, 0, size as usize),
        source_bytes
    );
    drop(fence);
    assert_eq!(pool.idle(), 1);
    assert_eq!(simulation.violations(), 0);
    assert_eq!(gpu.leaked(), 0);
}

#[test]
fn failed_stream_teardown_keeps_imports_mapped_and_counts_a_leak() {
    let (gpu, simulation, _environment) = gpu(1);
    let context = gpu.context(0).unwrap();
    let (fd, size) = allocation(&simulation, 0);
    let import = context.import(fd, size, 0..size).unwrap();
    let stream = context.stream().unwrap();
    stream.copy(&import, 0, &import, size / 2, 64).unwrap();
    drop(import);
    simulation.fault(Operation::StreamFree, -5);
    drop(stream);
    assert_eq!(gpu.leaked(), 1);
    assert_eq!(simulation.live().imports, 1, "held for the queued copy");

    let (fd, size) = allocation(&simulation, 0);
    let import = context.import(fd, size, 0..size).unwrap();
    let stream = context.stream().unwrap();
    stream.copy(&import, 0, &import, size / 2, 64).unwrap();
    drop(import);
    stream.leak();
    assert_eq!(gpu.leaked(), 2);
    assert_eq!(simulation.live().imports, 2);

    // A fence whose event cannot be synchronized keeps its holds too.
    let (fd, size) = allocation(&simulation, 0);
    let import = context.import(fd, size, 0..size).unwrap();
    let stream = context.stream().unwrap();
    let pool = context.event_pool(1);
    stream.copy(&import, 0, &import, size / 2, 64).unwrap();
    let fence = stream.fence_in(&pool).unwrap();
    drop(import);
    simulation.fault(Operation::EventSync, -5);
    drop(fence);
    assert_eq!(gpu.leaked(), 3);
    assert_eq!(simulation.live().imports, 3);
    assert_eq!(simulation.violations(), 0);
}

#[test]
fn copy_and_peer_faults_are_reported_and_traced() {
    let (gpu, simulation, _environment) = gpu(2);
    let contexts: Vec<_> = (0..2)
        .map(|ordinal| gpu.context(ordinal).unwrap())
        .collect();
    simulation.fault(Operation::PeerAccess, -5);
    assert_eq!(
        contexts[1].can_access_peer(&contexts[0]),
        Err(Error::Driver(0))
    );
    let (fd, size) = allocation(&simulation, 0);
    let source = contexts[0].import(fd, size, 0..size).unwrap();
    simulation.fault(Operation::ImportGrant, -5);
    assert_eq!(source.grant_read(&contexts[1]), Err(Error::Driver(0)));
    source.grant_read(&contexts[1]).unwrap();
    let (fd, size) = allocation(&simulation, 1);
    let destination = contexts[1].import(fd, size, 0..size).unwrap();
    let stream = contexts[1].stream().unwrap();
    simulation.fault(Operation::CopyD2d, -5);
    assert_eq!(
        stream.copy(&destination, 0, &source, 0, 8),
        Err(Error::Driver(0))
    );
    assert_eq!(
        stream.held_imports(),
        2,
        "a failed copy may have queued work"
    );
    stream.synchronize().unwrap();
    assert_eq!(stream.held_imports(), 0);
    for operation in [
        Operation::PeerAccess,
        Operation::ImportGrant,
        Operation::CopyD2d,
    ] {
        assert!(
            simulation
                .trace()
                .iter()
                .any(|event| event.operation == operation && event.result == -5),
            "{operation:?}"
        );
    }
    drop((stream, source, destination, contexts));
    assert_eq!(gpu.leaked(), 0);
}

#[test]
fn copies_and_fences_cross_context_handles_of_one_gpu() {
    // Separate retains of one GPU's primary context are the same CUDA
    // context. A stream from one handle can copy and fence imports made
    // through another.
    let (gpu, simulation, _environment) = gpu(1);
    let importer = gpu.context(0).unwrap();
    let runner = gpu.context(0).unwrap();
    let (source_fd, size) = allocation(&simulation, 0);
    let (destination_fd, _) = allocation(&simulation, 0);
    let source_bytes = pattern(&source_fd, size, 0x6d);
    let before = pattern(&destination_fd, size, 0x21);
    let source = importer
        .import(source_fd.try_clone().unwrap(), size, 0..size)
        .unwrap();
    let destination = importer
        .import(destination_fd.try_clone().unwrap(), size, 0..size)
        .unwrap();
    let stream = runner.stream().unwrap();
    let pool = importer.event_pool(2);
    simulation.pause();
    stream.copy(&destination, 512, &source, 4096, 8192).unwrap();
    let fence = stream.fence_in(&pool).unwrap();
    assert_eq!((stream.held_imports(), fence.held_imports()), (0, 2));
    simulation.resume();
    fence.wait().unwrap();
    assert_eq!(fence.held_imports(), 0);
    assert_eq!(
        simulation::read_allocation(&destination_fd, 512, 8192),
        source_bytes[4096..12288]
    );
    let after = simulation::read_allocation(&destination_fd, 0, size as usize);
    assert_eq!(after[..512], before[..512], "bytes below the copy changed");
    assert_eq!(
        after[8704..],
        before[8704..],
        "bytes above the copy changed"
    );
    drop(fence);
    assert_eq!(pool.idle(), 1);
    drop((stream, source, destination, importer, runner, pool));
    assert_eq!(gpu.leaked(), 0);
    assert_eq!(simulation.violations(), 0);
    assert_eq!(simulation.live(), simulation::Live::default());
}

#[test]
fn copies_and_fences_reject_other_devices_and_backends() {
    let (simulation, _environment) = simulation(2);
    let first = Gpu::load().unwrap();
    let second = Gpu::load().unwrap();
    let importer = first.context(0).unwrap();
    let runner = second.context(0).unwrap();
    let other_gpu = second.context(1).unwrap();
    let (source_fd, size) = allocation(&simulation, 0);
    let (destination_fd, _) = allocation(&simulation, 0);
    let destination = importer.import(destination_fd, size, 0..size).unwrap();
    let source = importer
        .import(source_fd.try_clone().unwrap(), size, 0..size)
        .unwrap();
    let stream = runner.stream().unwrap();
    assert_eq!(
        stream.copy(&destination, 0, &source, 0, 1).err(),
        Some(Error::InvalidRequest),
        "the source belongs to another backend"
    );
    let local_source = runner
        .import(source_fd.try_clone().unwrap(), size, 0..size)
        .unwrap();
    assert_eq!(
        stream.copy(&destination, 0, &local_source, 0, 1).err(),
        Some(Error::InvalidRequest),
        "the destination belongs to another backend"
    );
    let (other_fd, _) = allocation(&simulation, 1);
    let other_destination = other_gpu.import(other_fd, size, 0..size).unwrap();
    assert_eq!(
        stream
            .copy(&other_destination, 0, &local_source, 0, 1)
            .err(),
        Some(Error::WrongDevice),
        "the destination is on another GPU"
    );
    let other_backend_pool = importer.event_pool(1);
    assert_eq!(
        stream.fence_in(&other_backend_pool).err(),
        Some(Error::InvalidRequest),
        "the pool belongs to another backend"
    );
    let other_gpu_pool = other_gpu.event_pool(1);
    assert_eq!(
        stream.fence_in(&other_gpu_pool).err(),
        Some(Error::WrongDevice),
        "the pool belongs to another GPU"
    );
    drop((
        stream,
        local_source,
        source,
        destination,
        other_destination,
        importer,
        runner,
        other_gpu,
        other_backend_pool,
        other_gpu_pool,
    ));
    assert_eq!(first.leaked(), 0);
    assert_eq!(second.leaked(), 0);
    assert_eq!(simulation.live(), simulation::Live::default());
    drop((first, second));
}

#[test]
fn imports_close_the_callers_descriptor() {
    let (gpu, simulation, _environment) = gpu(1);
    let context = gpu.context(0).unwrap();
    let (fd, size) = allocation(&simulation, 0);
    assert_eq!(open_copies(&fd), 1);
    for _ in 0..16 {
        let import = context
            .import(fd.try_clone().unwrap(), size, 0..size)
            .unwrap();
        drop(import);
        assert_eq!(
            context
                .import(fd.try_clone().unwrap(), size + 1, 0..1)
                .err(),
            Some(Error::InvalidRequest)
        );
    }
    assert_eq!(open_copies(&fd), 1);
    drop((fd, context));
    assert_eq!(gpu.leaked(), 0);
}
