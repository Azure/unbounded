//! `gpu-read` end to end over the client socket on a real GPU: the listener,
//! the read worker, and the helper's executor, writing CPU-decrypted pages
//! into an exported client allocation. Gated as [`crate::gpu::hardware`].
use super::*;
use crate::gpu::hardware::Allocation;
use crate::gpu::hardware::FILL;
use crate::gpu::hardware::Rig;
use crate::gpu::hardware::assert_bytes;
use crate::gpu::hardware::assert_nothing_held;
use crate::gpu::hardware::rig;

/// Bytes before the destination, left as they were.
const AT: u64 = 64;

/// The head, frames, and allocation a GPU read returns.
type ReadResult<'a> = (String, Vec<(u8, u64, u64, u32)>, Allocation<'a>);

/// Read `range` of the object into a fresh allocation at [`AT`], naming
/// the GPU by UUID as the client does. Returns the head, frames, and
/// allocation.
fn read<'a>(
    fixture: &Fixture,
    rig: &'a Rig,
    range: Option<(u64, u64)>,
    length: u64,
) -> ReadResult<'a> {
    let allocation = rig.allocate(AT + length);
    let mut header = range.map_or(String::new(), |(start, end)| {
        format!("Range: bytes={start}-{end}\r\n")
    });
    header.push_str(&format!("Racer-Gpu-Uuid: {}\r\n", rig.device.display_id()));
    let fd = allocation.export();
    let output = exchange(
        fixture,
        &direct_request("gpu-read", &fields(&header, AT, length, allocation.size())),
        &[fd.as_raw_fd()],
    );
    drop(fd);
    let (head, body) = split(&output);
    let frames = frames(body);
    settle(fixture);
    (head, frames, allocation)
}

/// `expected` landed at [`AT`] of `allocation`, and nothing else changed.
fn assert_landed(what: &str, allocation: &Allocation<'_>, expected: &[u8]) {
    let mut image = vec![FILL; allocation.size() as usize];
    image[AT as usize..AT as usize + expected.len()].copy_from_slice(expected);
    assert_bytes(what, &allocation.read(0, image.len()), &image);
}

#[test]
/// Cold reads, memory ciphertext hits, and disk pages all reach the GPU
/// after the CPU verifies and decrypts them. No GPU decrypt counter moves.
fn gpu_read_lands_origin_memory_and_disk_pages() {
    const TEST: &str = "gpu_read_lands_origin_memory_and_disk_pages";
    let Some(rig) = rig(TEST) else {
        return;
    };
    let env = racer_io::Env::host();
    let length = 2 * PAGE_BYTES as usize + 4099;
    let data = body(length);
    let fixture = gpu_fixture(&env, data.clone(), &rig.helper);
    let worker = worker(&fixture);
    let counters = rig.helper.counters();
    worker.retain(true);
    worker.open_disk();
    let whole = [
        (1, 0, 0, PAGE_BYTES as u32),
        (1, 1, PAGE_BYTES, PAGE_BYTES as u32),
        (1, 2, 2 * PAGE_BYTES, 4099),
        (2, 3, length as u64, 0),
    ];

    // Cold: fetched from the origin.
    let pages = counter(&counters.plaintext);
    let (head, frames, allocation) = read(&fixture, &rig, None, length as u64);
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains("racer-delivery: gpu\r\n"), "{head}");
    assert_eq!(frames, whole);
    assert_landed("cold read", &allocation, &data);
    assert_eq!(counter(&counters.plaintext) - pages, 3);

    // The cache keeps ciphertext only: the CPU decrypts part of a page.
    let cpu = worker.cpu_decrypts();
    let (head, frames, allocation) = read(&fixture, &rig, Some((10, 99)), 90);
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert_eq!(frames, [(1, 0, 10, 90), (2, 1, 90, 0)]);
    assert_landed("memory hit", &allocation, &data[10..100]);
    assert_eq!(worker.cpu_decrypts(), cpu + 1);

    // Only on disk now: still CPU decrypt, then copy.
    let copies: Vec<_> = (0..3)
        .map(|number| {
            worker
                .memory()
                .ciphertext(&page_id(number))
                .unwrap()
                .unwrap()
        })
        .collect();
    worker.memory().remove_cache(&definition().id).unwrap();
    for copy in copies {
        worker.persist(copy);
    }
    let cpu = worker.cpu_decrypts();
    let (head, frames, allocation) = read(&fixture, &rig, None, length as u64);
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert_eq!(frames, whole);
    assert_landed("disk read", &allocation, &data);
    assert_eq!(worker.cpu_decrypts(), cpu + 3);

    assert_nothing_held(&rig.helper);
}
