//! The GPU helper on real GPUs, through the CUDA driver.
//!
//! Covers importing an exported client allocation and copying CPU-verified
//! plaintext into it. Gated by `RACER_GPU_TESTS`: without it every test
//! returns early; `require` makes a missing driver or GPU a failure.
use super::*;
use std::ffi::{CStr, c_int, c_uint, c_void};
use std::os::fd::FromRawFd;

/// What a fresh allocation holds, so stray writes show.
pub(crate) const FILL: u8 = 0xa5;

/// Whether hardware is mandatory for this run.
fn required() -> bool {
    std::env::var("RACER_GPU_TESTS").as_deref() == Ok("require")
}

/// Skip, or fail when hardware is required.
pub(crate) fn skip(test: &str, why: impl std::fmt::Display) {
    assert!(!required(), "{test}: RACER_GPU_TESTS=require but {why}");
    eprintln!("SKIP {test}: {why}");
}

/// A helper on every usable GPU and the driver calls a client uses to export
/// an allocation.
pub(crate) struct Rig {
    pub(crate) helper: Arc<GpuHelper>,
    pub(crate) gpu: racer_gpu::Gpu,
    pub(crate) device: DeviceInfo,
    cuda: Cuda,
    ordinal: i32,
}

impl Rig {
    /// The first GPU the helper uses.
    pub(crate) fn ordinal(&self) -> i32 {
        self.ordinal
    }

    /// Allocate exportable GPU memory, as the Python client does.
    pub(crate) fn allocate(&self, size: u64) -> Allocation<'_> {
        self.cuda.allocate(self.ordinal, size as usize)
    }
}

/// Load the native backend and start a required-mode helper, or skip.
pub(crate) fn rig(test: &str) -> Option<Rig> {
    match std::env::var("RACER_GPU_TESTS").as_deref() {
        Ok("1") | Ok("require") => {}
        _ => {
            eprintln!("SKIP {test}: set RACER_GPU_TESTS=1 to run GPU hardware tests");
            return None;
        }
    }
    let gpu = match racer_gpu::Gpu::load() {
        Ok(gpu) => gpu,
        Err(error) => {
            skip(test, format_args!("no GPU backend ({error})"));
            return None;
        }
    };
    let device = match gpu.usable_devices() {
        Ok(devices) if !devices.is_empty() => devices[0].clone(),
        Ok(_) => {
            skip(test, "no usable GPU");
            return None;
        }
        Err(error) => {
            skip(test, format_args!("device discovery failed ({error})"));
            return None;
        }
    };
    let cuda = match Cuda::load() {
        Ok(cuda) => cuda,
        Err(why) => {
            skip(test, why);
            return None;
        }
    };
    let helper = GpuHelper::start_with_options(
        GpuMode::Required,
        GpuOptions::default(),
        Box::new(racer_gpu::Gpu::load),
    )
    .expect("the helper starts on a usable GPU")
    .expect("required mode starts the helper");
    Some(Rig {
        helper,
        gpu,
        device,
        cuda,
        ordinal: 0,
    })
    .map(|mut rig| {
        rig.ordinal = rig.device.ordinal;
        rig
    })
}

/// Wait for GPU requests to release, bounded.
pub(crate) fn assert_nothing_held(helper: &Arc<GpuHelper>) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while helper.open_requests() != 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(helper.open_requests(), 0);
    assert_eq!(helper.leaked(), 0);
}

/// Assert `actual` equals `expected`, printing both on failure.
pub(crate) fn assert_bytes(what: &str, actual: &[u8], expected: &[u8]) {
    assert!(
        actual == expected,
        "{what}: {} bytes differ",
        actual
            .iter()
            .zip(expected)
            .filter(|(actual, expected)| actual != expected)
            .count()
    );
}

/// The GPU telemetry renders the helper's core series.
pub(crate) fn assert_telemetry(helper: &Arc<GpuHelper>) {
    let telemetry = crate::gpu_telemetry::GpuTelemetry::default();
    telemetry.attach_helper(helper.clone());
    let mut text = String::new();
    telemetry.write(&mut text).unwrap();
    assert!(text.contains("racer_gpu_enabled 1\n"), "{text}");
    assert!(text.contains("racer_gpu_read_pages_total "), "{text}");
}

#[test]
/// CPU-verified plaintext is copied into an exported allocation at the
/// requested offset, and the bytes around it are untouched.
fn plaintext_copies_into_an_imported_allocation() {
    const TEST: &str = "plaintext_copies_into_an_imported_allocation";
    let Some(rig) = rig(TEST) else {
        return;
    };
    let length = 70_001;
    let at = 4096;
    let mut expected = vec![FILL; length + 2 * at];
    let plaintext: Vec<u8> = (0..length).map(|i| (i % 251) as u8).collect();
    expected[at..at + length].copy_from_slice(&plaintext);
    let allocation = rig.allocate(expected.len() as u64);
    let size = allocation.size();
    let fd = allocation.export();
    crate::gpu::testing::write_bytes(
        &rig.helper,
        1,
        rig.ordinal(),
        fd,
        size,
        at as u64,
        &plaintext,
    )
    .unwrap();
    assert_bytes(TEST, &allocation.read(0, expected.len()), &expected);
    assert_nothing_held(&rig.helper);
    assert_telemetry(&rig.helper);
    drop(allocation);
    assert_eq!(rig.gpu.leaked(), 0);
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
    #[allow(clippy::missing_transmute_annotations)]
    fn load() -> std::result::Result<Self, String> {
        let library = unsafe { libc::dlopen(c"libcuda.so.1".as_ptr(), libc::RTLD_NOW) };
        if library.is_null() {
            return Err("libcuda.so.1 not found".into());
        }
        let symbol = |name: &CStr| -> std::result::Result<*mut c_void, String> {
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

    fn granule(&self, ordinal: i32) -> u64 {
        self.bind(ordinal);
        let mut granularity = 0;
        check("cuMemGetAllocationGranularity", unsafe {
            (self.granularity)(&mut granularity, &AllocationProp::device(ordinal), 0)
        });
        granularity as u64
    }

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
pub(crate) struct Allocation<'a> {
    cuda: &'a Cuda,
    ordinal: i32,
    handle: u64,
    size: u64,
}

impl Allocation<'_> {
    /// Export as a POSIX fd.
    pub(crate) fn export(&self) -> OwnedFd {
        let mut fd: c_int = -1;
        check("cuMemExportToShareableHandle", unsafe {
            (self.cuda.export)((&mut fd as *mut c_int).cast(), self.handle, 1, 0)
        });
        assert!(fd >= 0);
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    /// Allocation size in bytes.
    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    /// Map the allocation and copy `out.len()` bytes at `offset` to the host.
    pub(crate) fn read(&self, offset: u64, length: usize) -> Vec<u8> {
        let mut out = vec![0; length];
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
            flags: 3,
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
        out
    }
}

impl Drop for Allocation<'_> {
    fn drop(&mut self) {
        unsafe { (self.cuda.release)(self.handle) };
    }
}

fn check(call: &str, result: c_int) {
    assert_eq!(result, 0, "{call} failed with CUresult {result}");
}
