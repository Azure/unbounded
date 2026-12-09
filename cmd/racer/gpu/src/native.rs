//! CUDA driver backend, loaded at runtime through `cudarc`.
//!
//! No CUDA library or header is needed at build time. `cudarc` with
//! `dynamic-loading` resolves `libcuda.so.1` on first use; a missing library
//! or driver is reported as [`Error::Unavailable`] by [`api`].

use super::ffi::{Api, HostFn, Out, RawDevice, code, flag};
use crate::Error;
use cudarc::driver::sys;
use std::cell::Cell;
use std::ffi::{c_int, c_void};
use std::ptr;

thread_local! {
    static LAST_ERROR: Cell<i32> = const { Cell::new(0) };
}

fn driver_code() -> c_int {
    code::EDRIVER
}

/// Run `f`, converting a CUDA result into an ABI code.
fn cu(result: sys::CUresult) -> std::result::Result<(), c_int> {
    if result == sys::CUresult::CUDA_SUCCESS {
        return Ok(());
    }
    LAST_ERROR.with(|slot| slot.set(result as i32));
    Err(driver_code())
}

/// A CUDA primary context and the device it belongs to.
struct NativeContext {
    context: sys::CUcontext,
    device: sys::CUdevice,
    ordinal: i32,
    uuid: [u8; 16],
}

/// A non-blocking stream on a context.
struct NativeStream {
    context: *mut NativeContext,
    stream: sys::CUstream,
}

/// An imported client allocation.
struct NativeImport {
    base: sys::CUdeviceptr,
    size: u64,
    /// Ordinal of the GPU the allocation lives on.
    ordinal: i32,
    handle: sys::CUmemGenericAllocationHandle,
    mapped: bool,
    reserved: bool,
    has_handle: bool,
}

/// Run `f` with `context` current on this thread.
///
/// # Safety
///
/// `context` must point at a live [`NativeContext`]. Several threads may call
/// this at once for the same context, so the callback gets a shared reference
/// and must only read the wrapper; its fields never change after creation.
unsafe fn in_context<T>(
    context: *mut c_void,
    f: impl FnOnce(&NativeContext) -> std::result::Result<T, c_int>,
) -> std::result::Result<T, c_int> {
    let context = unsafe { &*context.cast::<NativeContext>() };
    cu(unsafe { sys::cuCtxPushCurrent_v2(context.context) })?;
    let result = f(context);
    let mut previous = ptr::null_mut();
    let _ = unsafe { sys::cuCtxPopCurrent_v2(&mut previous) };
    result
}

unsafe extern "C" fn init() -> c_int {
    // Dynamic loading panics when libcuda is absent. The dataplane treats a
    // missing driver as an ordinary unavailable backend.
    match std::panic::catch_unwind(|| cu(unsafe { sys::cuInit(0) })) {
        Ok(Ok(())) => code::OK,
        Ok(Err(code)) => code,
        Err(_) => code::EUNAVAILABLE,
    }
}

unsafe extern "C" fn last_driver_error() -> i32 {
    LAST_ERROR.with(Cell::get)
}

/// NUMA node from sysfs for a lowercase PCI address, if known.
fn sysfs_numa(pci: &str) -> Option<u32> {
    let text = std::fs::read_to_string(format!("/sys/bus/pci/devices/{pci}/numa_node")).ok()?;
    let node: i32 = text.trim().parse().ok()?;
    u32::try_from(node).ok()
}

/// Describe device `ordinal`. Failures leave the fields that make it
/// unusable, as the old C shim did.
unsafe fn describe(ordinal: i32, out: &mut RawDevice) {
    *out = RawDevice {
        ordinal,
        ..RawDevice::default()
    };
    let mut device = 0;
    if cu(unsafe { sys::cuDeviceGet(&mut device, ordinal) }).is_err() {
        return;
    }
    let mut uuid = sys::CUuuid_st { bytes: [0; 16] };
    let mut pci = [0 as std::ffi::c_char; 32];
    let mut total = 0usize;
    if cu(unsafe { sys::cuDeviceGetUuid(&mut uuid, device) }).is_err()
        || cu(unsafe { sys::cuDeviceGetPCIBusId(pci.as_mut_ptr(), pci.len() as c_int, device) })
            .is_err()
        || cu(unsafe { sys::cuDeviceTotalMem_v2(&mut total, device) }).is_err()
    {
        return;
    }
    out.uuid = uuid.bytes.map(|byte| byte as u8);
    out.total_memory = total as u64;
    let end = pci.iter().position(|&byte| byte == 0).unwrap_or(pci.len());
    let mut address: String = pci[..end]
        .iter()
        .map(|&byte| (byte as u8 as char).to_ascii_lowercase())
        .collect();
    address.truncate(31);
    let bytes = address.as_bytes();
    out.pci_bus_id[..bytes.len()].copy_from_slice(bytes);
    out.numa_node = sysfs_numa(&address).map_or(-1, |node| node as i32);
    for (attribute, bit) in [
        (
            sys::CUdevice_attribute_enum::CU_DEVICE_ATTRIBUTE_VIRTUAL_ADDRESS_MANAGEMENT_SUPPORTED,
            flag::VMM,
        ),
        (
            sys::CUdevice_attribute_enum::CU_DEVICE_ATTRIBUTE_HANDLE_TYPE_POSIX_FILE_DESCRIPTOR_SUPPORTED,
            flag::POSIX_FD,
        ),
    ] {
        let mut value = 0;
        if cu(unsafe { sys::cuDeviceGetAttribute(&mut value, attribute, device) }).is_ok()
            && value != 0
        {
            out.flags |= bit;
        }
    }
    let mut mode = 0;
    if cu(unsafe {
        sys::cuDeviceGetAttribute(
            &mut mode,
            sys::CUdevice_attribute_enum::CU_DEVICE_ATTRIBUTE_COMPUTE_MODE,
            device,
        )
    })
    .is_ok()
    {
        out.compute_mode = mode;
    }
}

unsafe extern "C" fn discover(out: *mut RawDevice, capacity: u32) -> c_int {
    if out.is_null() {
        return code::EINVAL;
    }
    let mut count = 0;
    if let Err(code) = cu(unsafe { sys::cuDeviceGetCount(&mut count) }) {
        return code;
    }
    for ordinal in 0..count {
        if ordinal as u32 >= capacity {
            break;
        }
        unsafe { describe(ordinal, &mut *out.add(ordinal as usize)) };
    }
    count
}

unsafe extern "C" fn context(ordinal: i32, out: Out) -> c_int {
    if out.is_null() || ordinal < 0 {
        return code::EINVAL;
    }
    let mut device = 0;
    if let Err(code) = cu(unsafe { sys::cuDeviceGet(&mut device, ordinal) }) {
        return code;
    }
    let mut raw = ptr::null_mut();
    if let Err(code) = cu(unsafe { sys::cuDevicePrimaryCtxRetain(&mut raw, device) }) {
        return code;
    }
    let mut uuid = sys::CUuuid_st { bytes: [0; 16] };
    let uuid = if cu(unsafe { sys::cuDeviceGetUuid(&mut uuid, device) }).is_ok() {
        uuid.bytes.map(|byte| byte as u8)
    } else {
        [0; 16]
    };
    let context = Box::new(NativeContext {
        context: raw,
        device,
        ordinal,
        uuid,
    });
    unsafe { *out = Box::into_raw(context).cast() };
    code::OK
}

unsafe extern "C" fn context_free(context: *mut c_void) -> c_int {
    if context.is_null() {
        return code::EINVAL;
    }
    let context = unsafe { Box::from_raw(context.cast::<NativeContext>()) };
    match cu(unsafe { sys::cuDevicePrimaryCtxRelease_v2(context.device) }) {
        Ok(()) => code::OK,
        Err(code) => {
            std::mem::forget(context);
            code
        }
    }
}

unsafe extern "C" fn stream(context: *mut c_void, out: Out) -> c_int {
    if context.is_null() || out.is_null() {
        return code::EINVAL;
    }
    match unsafe {
        in_context(context, |_| {
            let mut stream = ptr::null_mut();
            cu(sys::cuStreamCreate(
                &mut stream,
                sys::CUstream_flags_enum::CU_STREAM_NON_BLOCKING as u32,
            ))?;
            Ok(stream)
        })
    } {
        Ok(stream) => {
            let stream = Box::new(NativeStream {
                context: context.cast(),
                stream,
            });
            unsafe { *out = Box::into_raw(stream).cast() };
            code::OK
        }
        Err(code) => code,
    }
}

unsafe extern "C" fn stream_sync(stream: *mut c_void) -> c_int {
    let Some(stream) = (unsafe { stream.cast::<NativeStream>().as_ref() }) else {
        return code::EINVAL;
    };
    match unsafe {
        in_context(stream.context.cast(), |_| {
            cu(sys::cuStreamSynchronize(stream.stream))
        })
    } {
        Ok(()) => code::OK,
        Err(code) => code,
    }
}

unsafe extern "C" fn stream_free(stream: *mut c_void) -> c_int {
    if stream.is_null() {
        return code::EINVAL;
    }
    let stream = unsafe { Box::from_raw(stream.cast::<NativeStream>()) };
    match unsafe {
        in_context(stream.context.cast(), |_| {
            cu(sys::cuStreamSynchronize(stream.stream))?;
            cu(sys::cuStreamDestroy_v2(stream.stream))
        })
    } {
        Ok(()) => code::OK,
        Err(code) => {
            std::mem::forget(stream);
            code
        }
    }
}

/// Release the parts of an import that were acquired. `Ok(())` means the
/// wrapper may free the rest.
unsafe fn import_release(import: &mut NativeImport) -> std::result::Result<(), c_int> {
    if import.mapped {
        cu(unsafe { sys::cuMemUnmap(import.base, import.size as usize) })?;
        import.mapped = false;
    }
    if import.reserved {
        cu(unsafe { sys::cuMemAddressFree(import.base, import.size as usize) })?;
        import.reserved = false;
    }
    if import.has_handle {
        cu(unsafe { sys::cuMemRelease(import.handle) })?;
        import.has_handle = false;
    }
    Ok(())
}

unsafe extern "C" fn import(context: *mut c_void, fd: c_int, size: u64, out: Out) -> c_int {
    if context.is_null() || out.is_null() || fd < 0 || size == 0 {
        return code::EINVAL;
    }
    let mut import = NativeImport {
        base: 0,
        size,
        ordinal: -1,
        handle: 0,
        mapped: false,
        reserved: false,
        has_handle: false,
    };
    // The driver does not take ownership of a POSIX descriptor: the handle
    // it returns references the allocation, and the caller closes `fd`
    // either way, as NVIDIA's memMapIPCDrv sample does after importing.
    let result = unsafe {
        in_context(context, |context| {
            import.ordinal = context.ordinal;
            let mut handle = 0;
            cu(sys::cuMemImportFromShareableHandle(
                &mut handle,
                fd as usize as *mut c_void,
                sys::CUmemAllocationHandleType::CU_MEM_HANDLE_TYPE_POSIX_FILE_DESCRIPTOR,
            ))?;
            import.handle = handle;
            import.has_handle = true;

            let mut properties = std::mem::zeroed::<sys::CUmemAllocationProp>();
            cu(sys::cuMemGetAllocationPropertiesFromHandle(
                &mut properties,
                handle,
            ))?;
            if properties.location.type_ != sys::CUmemLocationType::CU_MEM_LOCATION_TYPE_DEVICE {
                return Err(code::EDEVICE);
            }
            // The exporter's device numbering can differ from this process's.
            // Compare physical GPUs by UUID, as the old shim did.
            let mut device = 0;
            if cu(sys::cuDeviceGet(&mut device, properties.location.id)).is_err() {
                return Err(code::EDEVICE);
            }
            let mut uuid = sys::CUuuid_st { bytes: [0; 16] };
            if cu(sys::cuDeviceGetUuid(&mut uuid, device)).is_err()
                || uuid.bytes.map(|byte| byte as u8) != context.uuid
            {
                return Err(code::EDEVICE);
            }
            let mut granularity = 0usize;
            cu(sys::cuMemGetAllocationGranularity(
                &mut granularity,
                &properties,
                sys::CUmemAllocationGranularity_flags::CU_MEM_ALLOC_GRANULARITY_MINIMUM,
            ))?;
            if granularity == 0 || !size.is_multiple_of(granularity as u64) {
                return Err(code::EINVAL);
            }
            cu(sys::cuMemAddressReserve(
                &mut import.base,
                size as usize,
                0,
                0,
                0,
            ))?;
            import.reserved = true;
            cu(sys::cuMemMap(import.base, size as usize, 0, handle, 0))?;
            import.mapped = true;
            let access = sys::CUmemAccessDesc_st {
                location: sys::CUmemLocation_st {
                    type_: sys::CUmemLocationType::CU_MEM_LOCATION_TYPE_DEVICE,
                    id: context.ordinal,
                },
                flags: sys::CUmemAccess_flags::CU_MEM_ACCESS_FLAGS_PROT_READWRITE,
            };
            cu(sys::cuMemSetAccess(import.base, size as usize, &access, 1))?;
            Ok(())
        })
    };
    match result {
        Ok(()) => {
            let import = Box::new(import);
            unsafe { *out = Box::into_raw(import).cast() };
            code::OK
        }
        Err(code) => match unsafe { import_release(&mut import) } {
            Ok(()) => code,
            Err(_) => code::ELEAKED,
        },
    }
}

unsafe extern "C" fn import_free(import: *mut c_void) -> c_int {
    if import.is_null() {
        return code::EINVAL;
    }
    let mut import = unsafe { Box::from_raw(import.cast::<NativeImport>()) };
    match unsafe { import_release(&mut import) } {
        Ok(()) => code::OK,
        Err(code) => {
            std::mem::forget(import);
            code
        }
    }
}

/// Whether `[offset, offset + length)` is a nonempty range inside `size`.
fn within(size: u64, offset: u64, length: u64) -> bool {
    length != 0 && offset <= size && length <= size - offset
}

unsafe extern "C" fn import_grant(import: *mut c_void, reader: *mut c_void) -> c_int {
    let Some(import) = (unsafe { import.cast::<NativeImport>().as_ref() }) else {
        return code::EINVAL;
    };
    if reader.is_null() || !import.mapped {
        return code::EINVAL;
    }
    // Access is per device on a process-wide mapping. Name the owner again
    // with its read-write access so the grant can only add a reader.
    match unsafe {
        in_context(reader, |reader| {
            if reader.ordinal == import.ordinal {
                return Ok(());
            }
            let access = [
                sys::CUmemAccessDesc_st {
                    location: sys::CUmemLocation_st {
                        type_: sys::CUmemLocationType::CU_MEM_LOCATION_TYPE_DEVICE,
                        id: import.ordinal,
                    },
                    flags: sys::CUmemAccess_flags::CU_MEM_ACCESS_FLAGS_PROT_READWRITE,
                },
                sys::CUmemAccessDesc_st {
                    location: sys::CUmemLocation_st {
                        type_: sys::CUmemLocationType::CU_MEM_LOCATION_TYPE_DEVICE,
                        id: reader.ordinal,
                    },
                    flags: sys::CUmemAccess_flags::CU_MEM_ACCESS_FLAGS_PROT_READ,
                },
            ];
            cu(sys::cuMemSetAccess(
                import.base,
                import.size as usize,
                access.as_ptr(),
                access.len(),
            ))
        })
    } {
        Ok(()) => code::OK,
        Err(code) => code,
    }
}

unsafe extern "C" fn peer_access(
    context: *mut c_void,
    peer: *mut c_void,
    out: *mut c_int,
) -> c_int {
    let (Some(context), Some(peer)) = (
        unsafe { context.cast::<NativeContext>().as_ref() },
        unsafe { peer.cast::<NativeContext>().as_ref() },
    ) else {
        return code::EINVAL;
    };
    if out.is_null() {
        return code::EINVAL;
    }
    if context.device == peer.device {
        unsafe { *out = 1 };
        return code::OK;
    }
    let mut access = 0;
    match cu(unsafe { sys::cuDeviceCanAccessPeer(&mut access, context.device, peer.device) }) {
        Ok(()) => {
            unsafe { *out = access };
            code::OK
        }
        Err(code) => code,
    }
}

unsafe extern "C" fn copy_d2d(
    stream: *mut c_void,
    destination: *mut c_void,
    destination_offset: u64,
    source: *mut c_void,
    source_offset: u64,
    length: u64,
) -> c_int {
    let Some(stream) = (unsafe { stream.cast::<NativeStream>().as_ref() }) else {
        return code::EINVAL;
    };
    let (Some(destination), Some(source)) = (
        unsafe { destination.cast::<NativeImport>().as_ref() },
        unsafe { source.cast::<NativeImport>().as_ref() },
    ) else {
        return code::EINVAL;
    };
    if !within(destination.size, destination_offset, length)
        || !within(source.size, source_offset, length)
    {
        return code::ERANGE;
    }
    // Both mappings share the process's unified address space, so a
    // device-to-device copy on the destination's stream reads the source
    // directly once its GPU was granted access.
    match unsafe {
        in_context(stream.context.cast(), |_| {
            cu(sys::cuMemcpyDtoDAsync_v2(
                destination.base + destination_offset,
                source.base + source_offset,
                length as usize,
                stream.stream,
            ))
        })
    } {
        Ok(()) => code::OK,
        Err(code) => code,
    }
}

unsafe extern "C" fn event(context: *mut c_void, out: Out) -> c_int {
    if context.is_null() || out.is_null() {
        return code::EINVAL;
    }
    match unsafe {
        in_context(context, |_| {
            let mut event = ptr::null_mut();
            cu(sys::cuEventCreate(
                &mut event,
                sys::CUevent_flags_enum::CU_EVENT_DISABLE_TIMING as u32,
            ))?;
            Ok(event)
        })
    } {
        Ok(event) => {
            unsafe { *out = event.cast() };
            code::OK
        }
        Err(code) => code,
    }
}

unsafe extern "C" fn event_free(event: *mut c_void) -> c_int {
    if event.is_null() {
        return code::EINVAL;
    }
    match cu(unsafe { sys::cuEventSynchronize(event.cast()) })
        .and_then(|()| cu(unsafe { sys::cuEventDestroy_v2(event.cast()) }))
    {
        Ok(()) => code::OK,
        Err(code) => code,
    }
}

unsafe extern "C" fn event_record(event: *mut c_void, stream: *mut c_void) -> c_int {
    let Some(stream) = (unsafe { stream.cast::<NativeStream>().as_ref() }) else {
        return code::EINVAL;
    };
    match unsafe {
        in_context(stream.context.cast(), |_| {
            cu(sys::cuEventRecord(event.cast(), stream.stream))
        })
    } {
        Ok(()) => code::OK,
        Err(code) => code,
    }
}

unsafe extern "C" fn event_query(event: *mut c_void) -> c_int {
    if event.is_null() {
        return code::EINVAL;
    }
    let result = unsafe { sys::cuEventQuery(event.cast()) };
    if result == sys::CUresult::CUDA_ERROR_NOT_READY {
        return code::EBUSY;
    }
    match cu(result) {
        Ok(()) => code::OK,
        Err(code) => code,
    }
}

unsafe extern "C" fn event_sync(event: *mut c_void) -> c_int {
    if event.is_null() {
        return code::EINVAL;
    }
    match cu(unsafe { sys::cuEventSynchronize(event.cast()) }) {
        Ok(()) => code::OK,
        Err(code) => code,
    }
}

unsafe extern "C" fn launch_host(
    stream: *mut c_void,
    callback: HostFn,
    data: *mut c_void,
) -> c_int {
    let Some(stream) = (unsafe { stream.cast::<NativeStream>().as_ref() }) else {
        return code::EINVAL;
    };
    match unsafe {
        in_context(stream.context.cast(), |_| {
            cu(sys::cuLaunchHostFunc(stream.stream, Some(callback), data))
        })
    } {
        Ok(()) => code::OK,
        Err(code) => code,
    }
}

/// Whether `libcuda.so.1` can be loaded. Checking first keeps cudarc's
/// dynamic loader from panicking on a node with no driver.
fn driver_present() -> bool {
    let library =
        unsafe { libc::dlopen(c"libcuda.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if library.is_null() {
        return false;
    }
    unsafe { libc::dlclose(library) };
    true
}

/// Build the native table after initializing CUDA.
pub(crate) fn api() -> crate::Result<Api> {
    if !driver_present() {
        return Err(Error::Unavailable);
    }
    match unsafe { init() } {
        code::OK => Ok(Api {
            init,
            last_driver_error,
            discover,
            context,
            context_free,
            stream,
            stream_sync,
            stream_free,
            import,
            import_free,
            import_grant,
            peer_access,
            copy_d2d,
            event,
            event_free,
            event_record,
            event_query,
            event_sync,
            launch_host,
        }),
        _ => Err(Error::Unavailable),
    }
}

// The native table is process-wide and every entry is an `extern "C"`
// function, so it is safe to share.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}
