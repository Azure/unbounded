//! The CUDA wrapper on simulated GPUs.
#![cfg(feature = "dst")]

use racer_gpu::simulation::{self, Operation, SimDevice, Simulation};
use racer_gpu::{Destination, Error, Gpu};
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
fn host_copies_land_inside_the_import_window() {
    let (gpu, simulation, _environment) = gpu(2);
    let context = gpu.context(1).unwrap();
    let (fd, size) = allocation(&simulation, 1);
    let check = fd.try_clone().unwrap();
    let import = context.import(fd, size, 4096..8192).unwrap();
    assert_eq!(import.ordinal(), 1);
    assert_eq!(import.window(), 4096..8192);

    let stream = context.stream().unwrap();
    let destination = Destination::Import(&import);
    assert_eq!(
        stream.copy_from_host(destination, 0, vec![1; 8]),
        Err(Error::InvalidRange)
    );
    assert_eq!(
        stream.copy_from_host(destination, 8190, vec![1; 8]),
        Err(Error::InvalidRange)
    );
    stream
        .copy_from_host(destination, 4096, b"hello".to_vec())
        .unwrap();
    stream.synchronize().unwrap();
    assert_eq!(simulation::read_allocation(&check, 4096, 5), b"hello");
    drop((stream, import, context));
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
fn fences_hold_host_sources_until_completion() {
    let (gpu, simulation, _environment) = gpu(1);
    let context = gpu.context(0).unwrap();
    let (fd, size) = allocation(&simulation, 0);
    let import = context.import(fd, size, 0..size).unwrap();
    let stream = context.stream().unwrap();
    let pool = context.event_pool(1);
    stream
        .copy_from_host(Destination::Import(&import), 0, vec![7; 32])
        .unwrap();
    assert_eq!(stream.retained_host_sources(), 1);
    let fence = stream.fence_in(&pool).unwrap();
    assert_eq!(stream.retained_host_sources(), 0);
    assert_eq!(fence.ordinal(), 0);
    assert!(fence.poll().unwrap());
    drop(fence);
    assert_eq!(pool.idle(), 1);
    assert!(pool.created() >= 1);
}

#[test]
fn pinned_copies_and_write_protection_work() {
    let (gpu, simulation, _environment) = gpu(1);
    let context = gpu.context(0).unwrap();
    let (fd, size) = allocation(&simulation, 0);
    let check = fd.try_clone().unwrap();
    let import = context.import(fd, size, 0..size).unwrap();
    let pinned = context.pinned(4096).unwrap();
    pinned.write(0, b"pinned").unwrap();
    let stream = context.stream().unwrap();
    stream
        .copy_from_pinned(Destination::Import(&import), 128, &pinned, 0, 6)
        .unwrap();
    assert!(pinned.in_flight());
    assert_eq!(pinned.write(0, b"x"), Err(Error::Busy));
    stream.synchronize().unwrap();
    assert!(!pinned.in_flight());
    assert_eq!(simulation::read_allocation(&check, 128, 6), b"pinned");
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
fn dropping_with_work_in_flight_releases_everything() {
    let (gpu, simulation, _environment) = gpu(1);
    let context = gpu.context(0).unwrap();
    let (fd, size) = allocation(&simulation, 0);
    let import = Arc::new(context.import(fd, size, 0..size).unwrap());
    let stream = context.stream().unwrap();
    let retained: Arc<[u8]> = vec![3u8; 64].into();
    stream
        .copy_from_host(Destination::Import(&import), 0, retained.clone())
        .unwrap();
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
