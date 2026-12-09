//! `POST /v1/gpu-copies` over the client socket on real GPUs: the listener
//! and the helper's executors copying between two exported client
//! allocations. Gated as the helper's own hardware tests are.
use super::*;
use crate::gpu::hardware::{assert_copied, assert_nothing_held, open_descriptors, pattern, rig};

#[test]
/// Each GPU pair a copy can use answers 200 done with exactly the window
/// copied, and repeated requests keep no descriptors.
fn gpu_copy_route_copies_between_real_allocations() {
    const TEST: &str = "gpu_copy_route_copies_between_real_allocations";
    const ROUNDS: usize = 8;
    let Some(rig) = rig(TEST) else {
        return;
    };
    let env = racer_io::Env::host();
    let fixture = gpu_fixture(&env, &ready(&rig.helper));
    let granule = rig.granule();
    let size = 2 * granule;
    let window = (64, granule + 4096, granule - 8192);
    let source_bytes = pattern(0x6b, size as usize);
    let guard = pattern(0xb6, size as usize);
    for (source_ordinal, destination_ordinal) in rig.copy_pairs() {
        let what = format!("{source_ordinal}->{destination_ordinal}");
        let mut descriptors = None;
        for _ in 0..=ROUNDS {
            let source = rig.allocate_on(source_ordinal, size);
            let destination = rig.allocate_on(destination_ordinal, size);
            source.write(0, &source_bytes);
            destination.write(0, &guard);
            let (source_fd, destination_fd) = (source.export(), destination.export());
            let (from, to, length) = window;
            let (status, state) = exchange_copy(
                &fixture,
                &copy_request((source.size(), from), (destination.size(), to), length),
                &[source_fd.as_raw_fd(), destination_fd.as_raw_fd()],
            );
            drop((source_fd, destination_fd));
            assert_eq!((status, state.as_str()), (200, "done"), "{what}");
            settle(&fixture);
            assert_copied(&what, &destination, &guard, &source_bytes, window);
            assert_nothing_held(&rig.helper);
            // The first round may open driver descriptors for good.
            let open = open_descriptors();
            assert_eq!(*descriptors.get_or_insert(open), open, "{what}");
        }
    }
    assert_eq!(counted(&fixture, GpuCopyOutcome::Unknown), 0);
    assert_no_body_leases(&fixture);
}
