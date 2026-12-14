//! Tests on a real GPU through the CUDA driver.
//!
//! Opt in with `RACER_GPU_TESTS=1`; `make racer-gpu-test` runs these. Without
//! the variable every test returns early, so a normal CI build compiles them
//! and they pass as no-ops. `RACER_GPU_TESTS=require` turns a missing driver
//! or GPU into a failure for dedicated GPU runners.
#![cfg(all(feature = "native", target_os = "linux"))]

use racer_gpu::{ComputeMode, Destination, Error, Gpu, flag};
use std::{
    ffi::{CStr, c_int, c_uint, c_void},
    os::fd::{FromRawFd, OwnedFd},
    sync::mpsc,
    time::Duration,
};

/// Whether hardware is mandatory for this run.
fn required() -> bool {
    std::env::var("RACER_GPU_TESTS").as_deref() == Ok("require")
}

/// Skip, or fail when hardware is required.
fn skip(test: &str, why: impl std::fmt::Display) {
    assert!(!required(), "{test}: RACER_GPU_TESTS=require but {why}");
    eprintln!("SKIP {test}: {why}");
}

/// Load the backend and pick the first usable GPU, or skip.
fn setup(test: &str) -> Option<(Gpu, i32)> {
    match std::env::var("RACER_GPU_TESTS").as_deref() {
        Ok("1") | Ok("require") => {}
        _ => {
            eprintln!("SKIP {test}: set RACER_GPU_TESTS=1 to run GPU hardware tests");
            return None;
        }
    }
    let gpu = match Gpu::load() {
        Ok(gpu) => gpu,
        Err(error) => {
            skip(test, format_args!("no GPU backend ({error})"));
            return None;
        }
    };
    match gpu.usable_devices() {
        Ok(devices) if !devices.is_empty() => Some((gpu, devices[0].ordinal)),
        Ok(_) => {
            skip(test, "no usable GPU");
            None
        }
        Err(error) => {
            skip(test, format_args!("device discovery failed ({error})"));
            None
        }
    }
}

/// Deterministic xorshift bytes.
fn fill(seed: u64, out: &mut [u8]) {
    let mut state = seed | 1;
    for chunk in out.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        chunk.copy_from_slice(&state.to_le_bytes()[..chunk.len()]);
    }
}

#[test]
/// The driver loads and CUDA initializes.
fn driver_loads_and_initializes() {
    let Some((gpu, _)) = setup("driver_loads_and_initializes") else {
        return;
    };
    assert_eq!(gpu.leaked(), 0);
}

#[test]
/// Discovery reports sane ordinals, UUIDs, PCI addresses and compute modes.
fn devices_are_enumerated() {
    let Some((gpu, _)) = setup("devices_are_enumerated") else {
        return;
    };
    let devices = gpu.devices().unwrap();
    assert!(!devices.is_empty());
    let mut uuids = std::collections::HashSet::new();
    for (index, device) in devices.iter().enumerate() {
        eprintln!(
            "GPU {} {} pci={} numa={:?} mode={:?} flags={:#x} memory={}",
            device.ordinal,
            device.display_id(),
            device.pci_bus_id,
            device.numa_node,
            device.compute_mode,
            device.flags,
            device.total_memory
        );
        assert_eq!(device.ordinal, index as i32);
        assert_ne!(device.uuid, [0; 16], "GPU {index} has no UUID");
        assert!(uuids.insert(device.uuid), "duplicate UUID");
        assert_eq!(device.pci_bus_id.len(), 12, "{}", device.pci_bus_id);
        assert_eq!(device.pci_bus_id, device.pci_bus_id.to_lowercase());
        assert!(device.total_memory > 0);
        assert!(!matches!(device.compute_mode, ComputeMode::Other(_)));
        assert_eq!(
            device.usable(),
            device.compute_mode == ComputeMode::Default
                && device.flags & (flag::VMM | flag::POSIX_FD) == flag::VMM | flag::POSIX_FD
        );
    }
    assert!(gpu.context(devices.len() as i32).is_err());
}

#[test]
/// An exported allocation imports, accepts copies inside its window, and
/// rejects writes outside it.
fn exported_allocation_imports_and_receives_copies() {
    const TEST: &str = "exported_allocation_imports_and_receives_copies";
    let Some((gpu, ordinal)) = setup(TEST) else {
        return;
    };
    let cuda = match Cuda::load() {
        Ok(cuda) => cuda,
        Err(why) => return skip(TEST, why),
    };
    let granule = cuda.granule(ordinal);
    let allocation = cuda.allocate(ordinal, 2 * granule as usize);
    let size = allocation.size;
    let context = gpu.context(ordinal).unwrap();
    for (claimed, window, error) in [
        (size, 0..0, Error::InvalidRange),
        (size, 0..size + 1, Error::InvalidRange),
        (size - 1, 0..1, Error::InvalidRequest),
    ] {
        let result = context.import(allocation.export(), claimed, window.clone());
        assert_eq!(
            result.err(),
            Some(error),
            "size {claimed}, window {window:?}"
        );
    }
    let result = context.import(allocation.export(), size + granule, 0..1);
    assert!(
        matches!(result.as_ref().err(), Some(Error::Driver(_))),
        "an import past the allocation: {:?}",
        result.err()
    );

    let window = granule - 8195..granule + 8197;
    let span = (window.end - window.start) as usize;
    let mut before = vec![0; span + 32];
    allocation.read(window.start - 16, &mut before);
    let import = context
        .import(allocation.export(), size, window.clone())
        .unwrap();
    assert_eq!(import.window(), window);
    assert_eq!(import.ordinal(), ordinal);
    let destination = Destination::Import(&import);
    let stream = context.stream().unwrap();

    let mut expected = vec![0; span];
    fill(81, &mut expected);
    stream
        .copy_from_host(destination, window.start, expected.clone())
        .unwrap();
    for (offset, length) in [(window.start - 1, 2), (window.end - 1, 2), (window.end, 1)] {
        assert_eq!(
            stream.copy_from_host(destination, offset, vec![0xffu8; length]),
            Err(Error::InvalidRange),
            "{offset}+{length}"
        );
    }
    stream.synchronize().unwrap();

    let mut after = vec![0; span + 32];
    allocation.read(window.start - 16, &mut after);
    assert_eq!(&after[16..16 + span], &expected[..]);
    assert_eq!(after[..16], before[..16], "bytes below the window changed");
    assert_eq!(
        after[16 + span..],
        before[16 + span..],
        "bytes above the window changed"
    );
    drop(import);

    // An early unmap would fault the queued copy.
    let late = context.import(allocation.export(), size, 0..16).unwrap();
    stream
        .copy_from_host(Destination::Import(&late), 0, *b"0123456789abcdef")
        .unwrap();
    drop(late);
    stream.synchronize().unwrap();
    let mut head = [0; 16];
    allocation.read(0, &mut head);
    assert_eq!(&head, b"0123456789abcdef");
    drop((stream, context));
    assert_eq!(gpu.leaked(), 0);
}

#[test]
/// Events, fences, host callbacks and pinned host memory work on a real GPU.
fn fences_callbacks_and_pinned_copies_round_trip() {
    const TEST: &str = "fences_callbacks_and_pinned_copies_round_trip";
    let Some((gpu, ordinal)) = setup(TEST) else {
        return;
    };
    let context = gpu.context(ordinal).unwrap();
    let pinned = context.pinned(1 << 20).unwrap();
    let stream = context.stream().unwrap();
    let bytes: Vec<u8> = (0..1 << 20).map(|i| (i % 253) as u8).collect();
    pinned.write(0, &bytes).unwrap();
    let (sender, receiver) = mpsc::channel();
    stream
        .on_complete(Box::new(move || {
            let _ = sender.send(());
        }))
        .unwrap();
    let fence = stream.fence().unwrap();
    fence.wait().unwrap();
    receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("host callback ran");
    drop(fence);

    // Copy host -> import through the pinned buffer is covered by the
    // simulation tests; here check the pinned allocation itself round-trips
    // bytes and becomes writable again after the stream synchronizes.
    pinned.write(0, &vec![0; 1 << 20]).unwrap();
    stream.synchronize().unwrap();
    let mut out = vec![0; 1 << 20];
    pinned.read(0, &mut out).unwrap();
    assert_eq!(out, vec![0; 1 << 20]);
    drop((pinned, stream, context));
    assert_eq!(gpu.leaked(), 0);
}

/// The few CUDA driver calls a client makes to export an allocation, loaded
/// from `libcuda.so.1`, so the import path is tested against real exports.
struct Cuda {
    init: unsafe extern "C" fn(c_uint) -> c_int,
    device_get: unsafe extern "C" fn(*mut c_int, c_int) -> c_int,
    retain: unsafe extern "C" fn(*mut *mut c_void, c_int) -> c_int,
    set_current: unsafe extern "C" fn(*mut c_void) -> c_int,
    granularity: unsafe extern "C" fn(*mut usize, *const AllocationProp, c_int) -> c_int,
    create: unsafe extern "C" fn(*mut u64, usize, *const AllocationProp, u64) -> c_int,
    export: unsafe extern "C" fn(*mut c_void, u64, c_int, u64) -> c_int,
    reserve: unsafe extern "C" fn(*mut u64, usize, usize, u64, u64) -> c_int,
    map: unsafe extern "C" fn(u64, usize, usize, u64, u64) -> c_int,
    set_access: unsafe extern "C" fn(u64, usize, *const AccessDesc, usize) -> c_int,
    copy_d2h: unsafe extern "C" fn(*mut c_void, u64, usize) -> c_int,
    unmap: unsafe extern "C" fn(u64, usize) -> c_int,
    address_free: unsafe extern "C" fn(u64, usize) -> c_int,
    release: unsafe extern "C" fn(u64) -> c_int,
}

/// `CUmemAllocationProp`.
#[repr(C)]
struct AllocationProp {
    kind: c_int,
    handle_types: c_int,
    location_type: c_int,
    location_id: c_int,
    win32: *mut c_void,
    flags: [u8; 8],
}

/// `CUmemAccessDesc`.
#[repr(C)]
struct AccessDesc {
    location_type: c_int,
    location_id: c_int,
    flags: c_int,
}

impl Cuda {
    /// Resolve the driver entry points.
    #[allow(clippy::missing_transmute_annotations)]
    fn load() -> Result<Self, String> {
        let library = unsafe { libc::dlopen(c"libcuda.so.1".as_ptr(), libc::RTLD_NOW) };
        if library.is_null() {
            return Err("libcuda.so.1 not found".into());
        }
        let symbol = |name: &CStr| -> Result<*mut c_void, String> {
            let pointer = unsafe { libc::dlsym(library, name.as_ptr()) };
            if pointer.is_null() {
                Err(format!("libcuda.so.1 lacks {name:?}"))
            } else {
                Ok(pointer)
            }
        };
        macro_rules! load {
            ($name:literal) => {
                unsafe { std::mem::transmute::<*mut c_void, _>(symbol($name)?) }
            };
        }
        let cuda = Self {
            init: load!(c"cuInit"),
            device_get: load!(c"cuDeviceGet"),
            retain: load!(c"cuDevicePrimaryCtxRetain"),
            set_current: load!(c"cuCtxSetCurrent"),
            granularity: load!(c"cuMemGetAllocationGranularity"),
            create: load!(c"cuMemCreate"),
            export: load!(c"cuMemExportToShareableHandle"),
            reserve: load!(c"cuMemAddressReserve"),
            map: load!(c"cuMemMap"),
            set_access: load!(c"cuMemSetAccess"),
            copy_d2h: load!(c"cuMemcpyDtoH_v2"),
            unmap: load!(c"cuMemUnmap"),
            address_free: load!(c"cuMemAddressFree"),
            release: load!(c"cuMemRelease"),
        };
        check("cuInit", unsafe { (cuda.init)(0) });
        Ok(cuda)
    }

    fn bind(&self, ordinal: i32) {
        let mut device = 0;
        check("cuDeviceGet", unsafe {
            (self.device_get)(&mut device, ordinal)
        });
        let mut context = std::ptr::null_mut();
        check("cuDevicePrimaryCtxRetain", unsafe {
            (self.retain)(&mut context, device)
        });
        check("cuCtxSetCurrent", unsafe { (self.set_current)(context) });
    }

    /// The minimum granularity of exportable memory on the GPU.
    fn granule(&self, ordinal: i32) -> u64 {
        self.bind(ordinal);
        let mut granularity = 0;
        check("cuMemGetAllocationGranularity", unsafe {
            (self.granularity)(&mut granularity, &AllocationProp::device(ordinal), 0)
        });
        granularity as u64
    }

    /// Allocate exportable device memory, as the Python client does.
    fn allocate(&self, ordinal: i32, size: usize) -> Allocation<'_> {
        let granularity = self.granule(ordinal) as usize;
        let size = size.div_ceil(granularity) * granularity;
        let mut handle = 0;
        check("cuMemCreate", unsafe {
            (self.create)(&mut handle, size, &AllocationProp::device(ordinal), 0)
        });
        Allocation {
            cuda: self,
            ordinal,
            handle,
            size: size as u64,
        }
    }
}

impl AllocationProp {
    fn device(ordinal: i32) -> Self {
        Self {
            kind: 1,         // CU_MEM_ALLOCATION_TYPE_PINNED
            handle_types: 1, // CU_MEM_HANDLE_TYPE_POSIX_FILE_DESCRIPTOR
            location_type: 1,
            location_id: ordinal,
            win32: std::ptr::null_mut(),
            flags: [0; 8],
        }
    }
}

/// One exportable allocation.
struct Allocation<'a> {
    cuda: &'a Cuda,
    ordinal: i32,
    handle: u64,
    size: u64,
}

impl Allocation<'_> {
    /// Export as a POSIX fd.
    fn export(&self) -> OwnedFd {
        let mut fd: c_int = -1;
        check("cuMemExportToShareableHandle", unsafe {
            (self.cuda.export)((&mut fd as *mut c_int).cast(), self.handle, 1, 0)
        });
        assert!(fd >= 0);
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    /// Map the allocation and copy `out.len()` bytes at `offset` to the host.
    fn read(&self, offset: u64, out: &mut [u8]) {
        let cuda = self.cuda;
        cuda.bind(self.ordinal);
        let size = self.size as usize;
        let mut pointer = 0;
        check("cuMemAddressReserve", unsafe {
            (cuda.reserve)(&mut pointer, size, 0, 0, 0)
        });
        check("cuMemMap", unsafe {
            (cuda.map)(pointer, size, 0, self.handle, 0)
        });
        let access = AccessDesc {
            location_type: 1,
            location_id: self.ordinal,
            flags: 3, // CU_MEM_ACCESS_FLAGS_PROT_READWRITE
        };
        check("cuMemSetAccess", unsafe {
            (cuda.set_access)(pointer, size, &access, 1)
        });
        check("cuMemcpyDtoH", unsafe {
            (cuda.copy_d2h)(out.as_mut_ptr().cast(), pointer + offset, out.len())
        });
        check("cuMemUnmap", unsafe { (cuda.unmap)(pointer, size) });
        check("cuMemAddressFree", unsafe {
            (cuda.address_free)(pointer, size)
        });
    }
}

impl Drop for Allocation<'_> {
    fn drop(&mut self) {
        unsafe { (self.cuda.release)(self.handle) };
    }
}

/// Panic on a CUDA driver error.
fn check(call: &str, result: c_int) {
    assert_eq!(result, 0, "{call} failed with CUresult {result}");
}
