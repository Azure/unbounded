//! The small C ABI the native and simulated backends implement.
//!
//! [`Api`] is a table of `extern "C"` functions, like the shim this crate
//! used to load. The native backend calls the CUDA driver through `cudarc`;
//! the simulation supplies the same table from host memory. Handles are
//! opaque pointers owned by the backend.
//!
//! `import_grant(import, context)` lets `context`'s GPU read an import's
//! mapping. `peer_access(context, peer, out)` writes 1 when `context`'s GPU
//! can read memory on `peer`'s GPU. `copy_d2d(stream, destination,
//! destination_offset, source, source_offset, length)` queues a copy between
//! two imports.

use crate::{Error, Result};

use std::ffi::{c_int, c_void};

/// Result codes shared by both backends.
pub(crate) mod code {
    use std::ffi::c_int;

    pub const OK: c_int = 0;
    pub const EINVAL: c_int = -1;
    pub const ERANGE: c_int = -2;
    pub const EUNAVAILABLE: c_int = -3;
    pub const EDEVICE: c_int = -4;
    pub const EDRIVER: c_int = -5;
    pub const ENOMEM: c_int = -6;
    pub const EBUSY: c_int = -9;
    pub const ELEAKED: c_int = -10;
}

/// Device capability bits.
pub mod flag {
    /// Virtual memory management (import and map).
    pub const VMM: u32 = 1;
    /// POSIX fd shareable handles.
    pub const POSIX_FD: u32 = 2;
}

/// One discovered device, in the backend's own numbering.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct RawDevice {
    pub uuid: [u8; 16],
    pub pci_bus_id: [u8; 32],
    pub ordinal: i32,
    pub numa_node: i32,
    pub compute_mode: i32,
    pub flags: u32,
    pub total_memory: u64,
}

impl Default for RawDevice {
    fn default() -> Self {
        Self {
            uuid: [0; 16],
            pci_bus_id: [0; 32],
            ordinal: 0,
            numa_node: -1,
            compute_mode: -1,
            flags: 0,
            total_memory: 0,
        }
    }
}

/// Opaque handle out-parameter.
pub(crate) type Out = *mut *mut c_void;

/// A host function a backend runs when queued work completes.
pub(crate) type HostFn = unsafe extern "C" fn(*mut c_void);

macro_rules! api {
    ($($field:ident: $signature:ty),* $(,)?) => {
        /// The backend functions.
        pub(crate) struct Api {
            $(pub(crate) $field: $signature,)*
        }
    };
}

api! {
    init: unsafe extern "C" fn() -> c_int,
    last_driver_error: unsafe extern "C" fn() -> i32,
    discover: unsafe extern "C" fn(*mut RawDevice, u32) -> c_int,
    context: unsafe extern "C" fn(i32, Out) -> c_int,
    context_free: unsafe extern "C" fn(*mut c_void) -> c_int,
    stream: unsafe extern "C" fn(*mut c_void, Out) -> c_int,
    stream_sync: unsafe extern "C" fn(*mut c_void) -> c_int,
    stream_free: unsafe extern "C" fn(*mut c_void) -> c_int,
    import: unsafe extern "C" fn(*mut c_void, c_int, u64, Out) -> c_int,
    import_free: unsafe extern "C" fn(*mut c_void) -> c_int,
    import_grant: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    peer_access: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_int) -> c_int,
    copy_d2d: unsafe extern "C" fn(*mut c_void, *mut c_void, u64, *mut c_void, u64, u64) -> c_int,
    event: unsafe extern "C" fn(*mut c_void, Out) -> c_int,
    event_free: unsafe extern "C" fn(*mut c_void) -> c_int,
    event_record: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    event_query: unsafe extern "C" fn(*mut c_void) -> c_int,
    event_sync: unsafe extern "C" fn(*mut c_void) -> c_int,
    launch_host: unsafe extern "C" fn(*mut c_void, HostFn, *mut c_void) -> c_int,
}

impl Api {
    /// Initialize the native backend. Missing CUDA is an ordinary
    /// [`Error::Unavailable`], not a panic.
    pub(crate) fn load() -> Result<Self> {
        #[cfg(all(feature = "native", target_os = "linux"))]
        {
            crate::native::api()
        }
        #[cfg(not(all(feature = "native", target_os = "linux")))]
        {
            Err(Error::Unavailable)
        }
    }
}

/// Map a raw result code to an error, keeping the driver status.
pub(crate) fn check(code: c_int, driver_error: i32) -> Result<()> {
    match code {
        code::OK => Ok(()),
        code::EINVAL => Err(Error::InvalidRequest),
        code::ERANGE => Err(Error::InvalidRange),
        code::EUNAVAILABLE => Err(Error::Unavailable),
        code::EDEVICE => Err(Error::WrongDevice),
        code::EDRIVER => Err(Error::Driver(driver_error)),
        code::ENOMEM => Err(Error::OutOfMemory),
        code::EBUSY => Err(Error::Busy),
        code::ELEAKED => Err(Error::Leaked),
        _ => Err(Error::Unavailable),
    }
}
