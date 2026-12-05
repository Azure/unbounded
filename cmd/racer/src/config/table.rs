//! Every environment variable Racer accepts. See [`super::spec`] for the engine.
//!
//! The administrator settings come first, then the Pod wiring the operator
//! and kubelet set, then hidden overrides for tests and benchmarks.

use super::spec::Default::Unset;
use super::spec::Default::Value;
use super::spec::Kind;
use super::spec::Owner;
use super::spec::Scope;
use super::spec::TextKind;
use super::spec::Tier;
use super::spec::Unit;
use super::spec::Var;

const MIB: u64 = 1024 * 1024;
/// Largest node-wide byte budget.
pub(super) const MAX_BYTES: u64 = 64 * 1024 * MIB;
/// Largest index-like entry count.
pub(super) const MAX_ENTRIES: u64 = 1_048_576;
/// A stored record: one page, its AEAD tag, and the largest record header.
pub(super) const RECORD_BYTES: u64 =
    crate::model::PAGE_BYTES + 16 + crate::store::MAX_HEADER_BYTES as u64;
pub(super) const DUPLICATE_BYTES: u64 = crate::read::candidates::DUPLICATE_BYTES as u64;
const GPU_UNIT: u64 = super::GPU_STAGING_UNIT;

const fn uint(min: u64, max: u64, unit: Unit) -> Kind {
    Kind::Unsigned {
        min,
        max,
        step: 1,
        unit,
    }
}

const COUNT: Unit = Unit::None;
const BYTES: Unit = Unit::Bytes;
const MS: Unit = Unit::Millis;
const SECS: Unit = Unit::Seconds;

const fn text(kind: TextKind) -> Kind {
    Kind::Text(kind)
}

/// A hidden dataplane variable. See [`Tier::Hidden`].
const fn var(
    name: &'static str,
    kind: Kind,
    default: super::spec::Default,
    doc: &'static str,
) -> Var {
    Var {
        name,
        kind,
        default,
        scope: Scope::Node,
        owner: Owner::Dataplane,
        tier: Tier::Hidden,
        doc,
    }
}

const fn setting(mut v: Var) -> Var {
    v.tier = Tier::Setting;
    v
}

const fn wiring(mut v: Var) -> Var {
    v.owner = Owner::Authority;
    v.tier = Tier::Wiring;
    v
}

const fn per_worker(mut v: Var) -> Var {
    v.scope = Scope::PerWorker;
    v
}

const fn control(mut v: Var) -> Var {
    v.owner = Owner::Authority;
    v
}

/// A budget the node's I/O workers share. Set, it is a node-wide total divided
/// among the workers. Unset, the per-worker default in
/// [`racer_core::admission::Limits`] is multiplied by the planned worker
/// count, and startup may lower it to fit node memory or the open-file limit.
const fn shared(name: &'static str, kind: Kind, doc: &'static str) -> Var {
    var(name, kind, Unset("sized per I/O worker"), doc)
}

/// Shared budgets, in [`racer_core::admission::Limits`] field order.
pub(super) const SHARED_BUDGETS: [&str; 15] = [
    "RACER_PLAINTEXT_BYTES",
    "RACER_CIPHERTEXT_BYTES",
    "RACER_DIRTY_BYTES",
    "RACER_REGISTERED_BYTES",
    "RACER_REQUEST_CONTEXT_BYTES",
    "RACER_FLIGHTS",
    "RACER_QUEUE_ENTRIES",
    "RACER_CLIENT_CONNECTIONS",
    "RACER_PEER_CONNECTIONS",
    "RACER_OUTBOUND_CONNECTIONS",
    "RACER_PLACEMENT_CACHE_BYTES",
    "RACER_CACHED_PATHS",
    "RACER_PATH_CACHE_BYTES",
    "RACER_METADATA_ENTRIES",
    "RACER_RELAY_TRANSFERS",
];

/// Names earlier releases accepted that nothing reads now. The dataplane logs
/// and ignores them, so a stale `racer-settings` cannot stop a Pod from
/// starting, and the operator drops them.
pub(super) const RETIRED: &[&str] = &[
    "RACER_SHARES",
    "RACER_RDMA_BREAKER",
    "RACER_RDMA_BREAKER_COOLDOWN_MS",
    "RACER_RDMA_BREAKER_MAX_COOLDOWN_MS",
    "RACER_RDMA_CM_PORT",
    "RACER_RETAINED_SEGMENT_PERCENT",
    "RACER_RANGE_SPILL_PAGES",
    "RACER_OPAQUE_RELAY",
    "RACER_PEER_RECEIVE_MAX",
    "RACER_PEER_RECEIVE_QUEUE_MAX",
    "RACER_PEER_RECEIVE_WAIT_MS",
    "RACER_PAGE_BYTES",
    "RACER_PLAINTEXT_BYTES_PER_WORKER",
    "RACER_CIPHERTEXT_BYTES_PER_WORKER",
    "RACER_DIRTY_BYTES_PER_WORKER",
    "RACER_REGISTERED_BYTES_PER_WORKER",
    "RACER_REQUEST_CONTEXT_BYTES_PER_WORKER",
    "RACER_FLIGHTS_PER_WORKER",
    "RACER_QUEUE_ENTRIES_PER_WORKER",
    "RACER_CLIENT_CONNECTIONS_PER_WORKER",
    "RACER_PEER_CONNECTIONS_PER_WORKER",
    "RACER_OUTBOUND_CONNECTIONS_PER_WORKER",
    "RACER_PIPES",
    "RACER_PIPES_PER_WORKER",
    "RACER_PLACEMENT_CACHE_BYTES_PER_WORKER",
    "RACER_CACHED_PATHS_PER_WORKER",
    "RACER_PATH_CACHE_BYTES_PER_WORKER",
    "RACER_METADATA_ENTRIES_PER_WORKER",
    "RACER_RELAY_TRANSFERS_PER_WORKER",
];

/// Every accepted variable.
pub static TABLE: &[Var] = &[
    // Administrator settings.
    setting(var(
        "RACER_MAX_THREADS",
        uint(2, u64::MAX, COUNT),
        Unset("no cap"),
        "Total I/O, crypto, RDMA owner (when RDMA is enabled), and managed control threads. Managed deployments need at least 4, or 3 when `RACER_ENABLE_RDMA` is `false`. Kernel io_uring workers are not counted.",
    )),
    setting(var(
        "RACER_DISK_PERCENT",
        uint(1, 95, Unit::Percent),
        Unset("automatic"),
        "Percentage of the slab directory's filesystem the file-mode cache may use, reduced so the filesystem stays at most 95% full. Unset sizes it automatically: a filesystem mounted at the slab directory itself may fill to 95%; on any other filesystem the cache takes at most 50% and keeps it at most 75% full, below the kubelet's default image garbage collection (85%) and eviction (90%) thresholds. A restart keeps the current slab size while it fits, unless the new size is at least 25% larger. Ignored in device mode.",
    )),
    setting(var(
        "RACER_ENABLE_RDMA",
        Kind::Enum(&["auto", "true", "false"]),
        Value("auto"),
        "`auto` uses native RDMA when built in and ports exist at startup; `true` reserves RDMA resources even without ports, for hotplug; `false` turns it off.",
    )),
    setting(var(
        "RACER_ENABLE_GPU",
        Kind::Enum(&["auto", "true", "false"]),
        Value("auto"),
        "`auto` turns GPU reads on at the first `gpu-read` if a usable GPU is found; `true` sets GPUs up at startup and fails without one; `false` turns them off.",
    )),
    setting(control(var(
        "RACER_CONTROL_SEATS",
        text(TextKind::Other),
        Value("auto"),
        "`auto` runs 2 seats up to 64 members, 3 up to 2,304, then `ceil(sqrt(members) / 16)` up to 16, and shrinks only once 25% more members would still need fewer; a decimal from 1 to 16 fixes the count.",
    ))),
    Var {
        name: "RACER_NVIDIA",
        kind: Kind::Enum(&["off", "env", "cdi"]),
        default: Unset("`env`"),
        scope: Scope::Node,
        owner: Owner::Operator,
        tier: Tier::Setting,
        doc: "How the operator asks the container runtime for NVIDIA driver libraries. Read by the operator from `racer-settings`; the dataplane ignores it.",
    },
    setting(var(
        "RACER_PPROF_ENABLED",
        Kind::Bool,
        Value("false"),
        "Serve CPU profiles on the diagnostics listener.",
    )),
    setting(var(
        "RACER_WRITE_WINDOW_PAGES",
        uint(1, 64, COUNT),
        Value("8"),
        "Pages one write keeps in flight to their owners.",
    )),
    setting(var(
        "RACER_WRITE_LEASE_SECS",
        uint(5, 3600, SECS),
        Value("60"),
        "Write session lease; the writer renews it every third of the lease, and an expired session is aborted.",
    )),
    setting(var(
        "RACER_WRITE_GROUP_COMMIT_MICROS",
        uint(0, 100_000, Unit::Micros),
        Value("500"),
        "Longest wait to batch written pages into one durability barrier; `0` syncs each page alone.",
    )),
    setting(var(
        "RACER_WRITE_JOURNAL_BYTES",
        uint(MIB, 1 << 34, BYTES),
        Value("67108864"),
        "Write journal size per I/O worker that triggers compaction.",
    )),
    setting(var(
        "RACER_WRITE_ORPHAN_SECS",
        uint(60, 604_800, SECS),
        Value("3600"),
        "Age after which a held written page whose session no page-zero member knows is released.",
    )),
    setting(var(
        "RACER_WRITE_HOLDER_GRACE_SECS",
        uint(0, 86_400, SECS),
        Value("300"),
        "How long a holder of an un-uploaded written page may be missing from its pool before the coordinator drops it and re-replicates; a page whose every holder is missing waits for one to return instead of failing.",
    )),
    setting(var(
        "RACER_WRITE_ALIAS_SECS",
        uint(3600, 2_592_000, SECS),
        Value("604800"),
        "Reserved for mapping an uploaded object's origin version to its Racer version; not used yet.",
    )),
    setting(var(
        "RACER_WRITE_UPLOAD_ATTEMPTS",
        uint(1, 100, COUNT),
        Value("10"),
        "Upload tries per written object before it is marked `failed`.",
    )),
    // Pod wiring.
    wiring(var(
        "RACER_NAMESPACE",
        text(TextKind::Name),
        Unset("standalone mode"),
        "Pod namespace. Setting it selects managed mode and starts embedded cluster control.",
    )),
    wiring(var(
        "RACER_POD_NAME",
        text(TextKind::Name),
        Unset("required in managed mode"),
        "Pod name.",
    )),
    wiring(var(
        "RACER_POD_UID",
        text(TextKind::Uuid),
        Unset("required in managed mode"),
        "Pod UID.",
    )),
    wiring(var(
        "RACER_NODE_NAME",
        text(TextKind::Other),
        Unset("required in managed mode"),
        "Kubernetes Node name.",
    )),
    wiring(var(
        "RACER_POD_IP",
        text(TextKind::Ip),
        Unset("required in managed mode"),
        "Primary Pod IP (`status.podIP`).",
    )),
    wiring(var(
        "RACER_POD_IPS",
        text(TextKind::IpList),
        Unset("single stack"),
        "Every Pod IP (`status.podIPs`), led by `RACER_POD_IP`, at most one per family. The webhook also serves the other family.",
    )),
    wiring(var(
        "RACER_OBJECT_IMAGE",
        text(TextKind::Image),
        Unset("webhook serving off"),
        "Image injected as the object sidecar.",
    )),
    wiring(var(
        "KUBERNETES_SERVICE_HOST",
        text(TextKind::Other),
        Unset("required in managed mode"),
        "Kubernetes API host, set by the kubelet.",
    )),
    wiring(var(
        "KUBERNETES_SERVICE_PORT",
        uint(1, 65_535, COUNT),
        Value("443"),
        "Kubernetes API port, set by the kubelet.",
    )),
    // Hidden test and benchmark overrides.
    var(
        "RACER_CLUSTER_ID",
        text(TextKind::Uuid),
        Unset("managed mode adopts the elected cluster"),
        "Standalone cluster UUID. Set together with `RACER_CONTROL_ENDPOINT`; managed deployments set neither.",
    ),
    var(
        "RACER_CONTROL_ENDPOINT",
        text(TextKind::Url),
        Unset("managed mode"),
        "Standalone controller URL. Set together with `RACER_CLUSTER_ID`.",
    ),
    var(
        "RACER_CONTROL_TRUST_BUNDLE",
        text(TextKind::Path),
        Value("/etc/racer/trust/ca.crt"),
        "CA bundle that verifies the standalone controller.",
    ),
    var(
        "RACER_CONTROL_TOKEN",
        text(TextKind::Path),
        Unset(
            "`/var/run/racer-token/token` in managed mode, `/var/run/secrets/racer-control/token` in standalone mode",
        ),
        "Projected token with the `racer-control` audience, presented to the controller and to control seats.",
    ),
    var(
        "RACER_IDENTITY_DIRECTORY",
        text(TextKind::Path),
        Value("/var/lib/racer/identity/private"),
        "Node-private persistent keys. Must not overlap any other configured path.",
    ),
    var(
        "RACER_IO_WORKERS",
        uint(1, 65_536, COUNT),
        Unset("automatic"),
        "Exact I/O worker count. Requires `RACER_CRYPTO_HELPERS`; their sum, plus one RDMA owner thread when RDMA is enabled, must fit `RACER_MAX_THREADS`. Workers and helpers are spread over the NUMA nodes of the RDMA NICs in proportion to their usable CPUs, with each helper on the node of the workers it serves.",
    ),
    var(
        "RACER_CRYPTO_HELPERS",
        uint(1, 65_536, COUNT),
        Unset("automatic"),
        "Exact crypto helper count, at most `RACER_IO_WORKERS`. Requires `RACER_IO_WORKERS`.",
    ),
    var(
        "RACER_ALLOW_SMT",
        Kind::Bool,
        Value("false"),
        "`true` sizes from logical CPUs instead of one eligible CPU per physical core.",
    ),
    var(
        "RACER_RDMA_PAGE_TIMEOUT_MS",
        uint(1, 60_000, MS),
        Value("5000"),
        "Longest one page's RDMA grant or write may take before the page goes over HTTP in the same exchange.",
    ),
    var(
        "RACER_MEMORY_PRESSURE",
        Kind::Bool,
        Value("true"),
        "cgroup v2 memory-pressure monitoring and reclaim.",
    ),
    var(
        "RACER_GPU_STAGING_BYTES",
        Kind::Unsigned {
            min: GPU_UNIT,
            max: u64::MAX,
            step: GPU_UNIT,
            unit: BYTES,
        },
        Value("268435456"),
        "Ciphertext staging memory per GPU. Below about 34 MiB the GPU does not decrypt and the CPU does.",
    ),
    var(
        "RACER_GPU_LANDING_BYTES",
        Kind::Unsigned {
            min: 0,
            max: u64::MAX,
            step: GPU_UNIT,
            unit: BYTES,
        },
        Value("268435456"),
        "GPU memory per GPU that peers' NICs write GPU-read pages into over RDMA; `0` turns landing off.",
    ),
    var(
        "RACER_GPU_PCI_P2PDMA",
        Kind::Enum(&["auto", "true", "false"]),
        Value("auto"),
        "`true` asks cuFile to read local NVMe into GPU memory over PCI P2PDMA instead of `nvidia-fs`; `auto` does so when `RACER_DEVICE_DIRECTORY` has no `nvidia-fs*` device. Needs cuFile 1.13 (CUDA 12.8) or later.",
    ),
    var(
        "RACER_GPU_PEER",
        Kind::Enum(&["auto", "off"]),
        Value("auto"),
        "`auto` lets one GPU copy another GPU's encrypted page over NVLink or PCIe peer-to-peer where the driver allows it; `off` moves such pages through host memory.",
    ),
    var(
        "RACER_SLAB_DIRECTORY",
        text(TextKind::Path),
        Value("/var/lib/racer/slabs"),
        "Slab files and checkpoints; still required and writable in device mode.",
    ),
    var(
        "RACER_DEVICE_DIRECTORY",
        text(TextKind::Path),
        Value("/host/dev"),
        "Device root whose `disk/by-id` directory is scanned for raw devices.",
    ),
    var(
        "RACER_DEVICE_BUSY_WAIT_SECS",
        uint(0, 3600, SECS),
        Value("120"),
        "Startup bound for retrying selected devices whose exclusive open is busy (`EBUSY`); `0` skips busy devices immediately.",
    ),
    per_worker(var(
        "RACER_SLAB_BYTES_PER_WORKER",
        uint(1, i64::MAX as u64, BYTES),
        Unset("sized from the filesystem"),
        "File-backed slab size of each I/O worker; a multiple of `RACER_SEGMENT_BYTES`. Does not limit device-mode capacity.",
    )),
    var(
        "RACER_SEGMENT_BYTES",
        uint(RECORD_BYTES, i64::MAX as u64, BYTES),
        Unset("from the slab size; 1 GiB in device mode"),
        "Segment size; must fit one page plus storage overhead. Unset picks 64 MiB for slabs under 2 GiB, 256 MiB under 32 GiB, and 1 GiB above.",
    ),
    per_worker(var(
        "RACER_FREE_SEGMENT_RESERVE_PER_WORKER",
        uint(1, MAX_ENTRIES - 1, COUNT),
        Value("2"),
        "Reserved free segments in each I/O worker, fewer than that worker's segments.",
    )),
    var(
        "RACER_DISK_PAGE_ENTRIES",
        uint(1, MAX_ENTRIES, COUNT),
        Unset("sized from disk capacity"),
        "Node-wide disk page-index budget. Unset fits full pages in each worker's segments after reserves, at least 65536 node-wide and at most 1,000,000 per worker. Set, it is used as is in file mode and as a floor in device mode.",
    ),
    var(
        "RACER_CHECKPOINT_BYTES",
        uint(1, 512 * MIB, BYTES),
        Unset("sized from disk capacity"),
        "Checkpoint working-set budget. Unset fits a full cache's checkpoint, at least 64 MiB and at most 4 GiB. Set, it is used as is in file mode and as a floor in device mode.",
    ),
    var(
        "RACER_ADMISSION_MODE",
        Kind::Enum(&["disabled", "second-sight"]),
        Value("second-sight"),
        "Disk retention policy. Does not change request admission.",
    ),
    var(
        "RACER_ADMISSION_HISTORY_BYTES",
        uint(32, 512 * MIB, BYTES),
        Value("4194304"),
        "Bloom history, divided among I/O workers; each needs at least 32 bytes.",
    ),
    var(
        "RACER_ADMISSION_PERIOD_SECS",
        uint(1, 86_400, SECS),
        Value("60"),
        "History rotation period.",
    ),
    var(
        "RACER_WAITERS_PER_FLIGHT",
        uint(1, 4096, COUNT),
        Value("64"),
        "Readers that may wait on one single-flight fetch. Flights times waiters is at most 1,048,576.",
    ),
    per_worker(var(
        "RACER_NEIGHBOR_CONNECTIONS_PER_WORKER",
        uint(1, 1024, COUNT),
        Value("8"),
        "Busy connections each I/O worker keeps to one neighbor; at most the worker's outbound connections.",
    )),
    var(
        "RACER_RANGE_WINDOW_PAGES",
        uint(1, 64, COUNT),
        Value("4"),
        "Pages each read fetches ahead of delivery, in any order.",
    ),
    var(
        "RACER_HEADER_BYTES",
        uint(1024, 32 * 1024, BYTES),
        Value("32768"),
        "Largest accepted HTTP header block.",
    ),
    per_worker(var(
        "RACER_ACTIVE_PATH_SEARCHES_PER_WORKER",
        uint(1, 64, COUNT),
        Value("8"),
        "Distinct unfinished path searches in each I/O worker.",
    )),
    var(
        "RACER_RETAINED_SNAPSHOTS",
        uint(2, 64, COUNT),
        Value("2"),
        "Retained topology snapshots.",
    ),
    shared(
        "RACER_PLAINTEXT_BYTES",
        uint(1, MAX_BYTES, BYTES),
        "Plaintext admission budget for in-flight decrypts and pages held by range reads. Each worker's share must fit one page more than `RACER_RANGE_WINDOW_PAGES`.",
    ),
    shared(
        "RACER_CIPHERTEXT_BYTES",
        uint(1, MAX_BYTES, BYTES),
        "Ciphertext admission budget, including the memory cache. Each worker's share must fit the range window plus one stored record.",
    ),
    shared(
        "RACER_DIRTY_BYTES",
        uint(crate::model::PAGE_BYTES + 16, MAX_BYTES, BYTES),
        "Budget for pages waiting to be written to disk.",
    ),
    shared(
        "RACER_REGISTERED_BYTES",
        uint(1, MAX_BYTES, BYTES),
        "Most memory the native RDMA page-buffer pool may register, used only when RDMA is enabled; then at least one page plus 16 bytes. One native thread owns the whole pool, so it is never divided. Unset, the scaled default is capped at 8 GiB.",
    ),
    shared(
        "RACER_REQUEST_CONTEXT_BYTES",
        uint(128 * 1024, MAX_BYTES, BYTES),
        "Request-context budget.",
    ),
    shared(
        "RACER_FLIGHTS",
        uint(1, 65_536, COUNT),
        "Concurrent single-flight page fetches.",
    ),
    shared(
        "RACER_QUEUE_ENTRIES",
        uint(2, 65_536, COUNT),
        "Queued I/O operations.",
    ),
    shared(
        "RACER_CLIENT_CONNECTIONS",
        uint(1, 65_536, COUNT),
        "Client and control connections. A quarter of each worker's share, at most three, is kept for control connections.",
    ),
    shared(
        "RACER_PEER_CONNECTIONS",
        uint(1, 65_536, COUNT),
        "Inbound peer connections. When every worker's share is in use the listener answers new connections with the unsigned overload head and closes them.",
    ),
    shared(
        "RACER_OUTBOUND_CONNECTIONS",
        uint(1, 65_536, COUNT),
        "Outbound peer and origin connections, busy or idle. One slot per worker is kept for origin metadata when the share is at least two.",
    ),
    shared(
        "RACER_PLACEMENT_CACHE_BYTES",
        uint(crate::topology::RANKING_BYTES as u64, 512 * MIB, BYTES),
        "Cached page placement rankings.",
    ),
    shared(
        "RACER_CACHED_PATHS",
        uint(1, MAX_ENTRIES, COUNT),
        "Cached topology paths.",
    ),
    shared(
        "RACER_PATH_CACHE_BYTES",
        uint(1, 512 * MIB, BYTES),
        "Memory for cached topology paths.",
    ),
    shared(
        "RACER_METADATA_ENTRIES",
        uint(1, MAX_ENTRIES, COUNT),
        "Object metadata catalog entries.",
    ),
    shared(
        "RACER_RELAY_TRANSFERS",
        uint(1, 65_536, COUNT),
        "Concurrent relayed transfers.",
    ),
    var(
        "RACER_PEER_LISTEN",
        text(TextKind::Address),
        Unset("`[RACER_POD_IP]:8082` in managed mode, `0.0.0.0:7443` otherwise"),
        "Peer listener. A bracketed IPv4 address, as Kubernetes expands `[$(POD_IP)]`, is accepted. Its port is the peer port published to members.",
    ),
    var(
        "RACER_DIAGNOSTICS_LISTEN",
        text(TextKind::Address),
        Unset("`[RACER_POD_IP]:9090` in managed mode, `127.0.0.1:9090` otherwise"),
        "Diagnostics listener; must differ from the peer listener.",
    ),
    var(
        "RACER_PEER_TCP_NODELAY",
        Kind::Bool,
        Value("true"),
        "TCP_NODELAY on peer sockets. `false` only reproduces the old socket behavior.",
    ),
    var(
        "RACER_PEER_INFLIGHT_MAX",
        uint(1, 65_536, COUNT),
        Value("4096"),
        "Peer exchanges in flight.",
    ),
    var(
        "RACER_PEER_PER_NEIGHBOR_MAX",
        uint(1, 65_536, COUNT),
        Value("512"),
        "Peer exchanges in flight to one neighbor; at most `RACER_PEER_INFLIGHT_MAX`.",
    ),
    var(
        "RACER_PEER_ADMISSION_RECOVERY_MS",
        uint(1, 60_000, MS),
        Value("1000"),
        "Longest time between one-slot recoveries of a reduced peer-exchange limit; it also recovers one slot per `limit` verified completions.",
    ),
    var(
        "RACER_PAGE_HEDGE_DELAY_MS",
        uint(1, 30_000, MS),
        Value("100"),
        "Delay before a hedged second page request.",
    ),
    var(
        "RACER_PAGE_HEDGE_SLOTS",
        uint(0, 32, COUNT),
        Value("1"),
        "Concurrent hedged page requests; `0` turns hedging off.",
    ),
    var(
        "RACER_PAGE_HEDGE_BYTES",
        uint(0, 32 * DUPLICATE_BYTES, BYTES),
        Value("33554448"),
        "Memory for hedged duplicates; with hedging on, at least one duplicate (two pages plus 16 bytes).",
    ),
    var(
        "RACER_REPLICA_SELECTION",
        Kind::Enum(&["primary", "spread"]),
        Value("spread"),
        "Which owner a non-owner asks first. `spread`: direct neighbors first, then a per-node hash spreads pages across owners. `primary`: the first-ranked owner.",
    ),
    per_worker(var(
        "RACER_CACHE_ORIGIN_CONNECTIONS_PER_WORKER",
        uint(1, 1024, COUNT),
        Value("32"),
        "Origin connections per cache in each I/O worker, independent of peer connections; at most the client connections. When unset it is lowered to fit them. Also caps connections to each Azure Blob endpoint, which caches in one storage account share.",
    )),
    var(
        "RACER_ORIGIN_TRUST_BUNDLE",
        text(TextKind::Path),
        Value(http1::tls::DEFAULT_TRUST_BUNDLE),
        "CA bundle for HTTPS origins and the Entra authority, loaded once at startup; if it cannot be loaded, HTTPS origins fail until restart. Empty selects the default.",
    ),
    var(
        "RACER_AZURE_AUTHORITY_HOST",
        text(TextKind::Url),
        Value(crate::origin::azure_auth::DEFAULT_AUTHORITY_HOST),
        "Microsoft Entra authority, ending in `/`. Empty selects the default.",
    ),
    var(
        "RACER_AZURE_FEDERATED_TOKEN_FILE",
        text(TextKind::Path),
        Value(super::AZURE_FEDERATED_TOKEN_FILE),
        "Projected token exchanged for Entra tokens when an origin uses `workloadIdentity`.",
    ),
    var(
        "RACER_PREFETCH_MAX_BODY_BYTES",
        uint(4096, 64 * MIB, BYTES),
        Value("4194304"),
        "`PUT` body limit.",
    ),
    var(
        "RACER_PREFETCH_MAX_REFS",
        uint(1, MAX_ENTRIES, COUNT),
        Value("16384"),
        "Refs per `PUT`.",
    ),
    var(
        "RACER_PREFETCH_MAX_TICKETS",
        uint(1, 65_536, COUNT),
        Value("1024"),
        "Live and finished tickets, all caches.",
    ),
    var(
        "RACER_PREFETCH_MAX_TTL_SECS",
        uint(1, 86_400, SECS),
        Value("3600"),
        "TTL limit.",
    ),
    var(
        "RACER_PREFETCH_TICKET_RETENTION_SECS",
        uint(0, 86_400, SECS),
        Value("300"),
        "How long finished tickets stay visible.",
    ),
    var(
        "RACER_PREFETCH_MAX_WAIT_SECS",
        uint(1, 600, SECS),
        Value("60"),
        "`wait` limit.",
    ),
    var(
        "RACER_PREFETCH_DEFAULT_PENDING_BYTES",
        uint(16 * MIB, 1 << 50, BYTES),
        Value("1073741824"),
        "Per-ticket in-flight bound when `max_pending_bytes` is 0; at most `RACER_PREFETCH_MAX_PENDING_BYTES`.",
    ),
    var(
        "RACER_PREFETCH_MAX_PENDING_BYTES",
        uint(16 * MIB, 1 << 50, BYTES),
        Value("17179869184"),
        "Limit on `max_pending_bytes`.",
    ),
    var(
        "RACER_PREFETCH_NODE_PENDING_BYTES",
        uint(16 * MIB, 1 << 52, BYTES),
        Value("68719476736"),
        "Queued and in-flight prefetch bytes; checked on each `PUT` that creates or changes a ticket; over it is `429`.",
    ),
    var(
        "RACER_PREFETCH_CONCURRENT_FILLS",
        uint(1, 1024, COUNT),
        Value("16"),
        "Concurrent prefetch fills per owner.",
    ),
    var(
        "RACER_PREFETCH_ORIGIN_BYTES_PER_SEC",
        uint(0, 1 << 40, Unit::BytesPerSecond),
        Value("0"),
        "Prefetch origin read rate per owner; `0` turns the limit off.",
    ),
    var(
        "RACER_PREFETCH_MAX_ATTEMPTS",
        uint(1, 32, COUNT),
        Value("5"),
        "Tries per page.",
    ),
    var(
        "RACER_REQUEST_TIMEOUT_MS",
        uint(1, 86_400_000, MS),
        Value("30000"),
        "Data request deadline.",
    ),
    var(
        "RACER_PEER_ATTEMPT_TIMEOUT_MS",
        uint(1, 86_400_000, MS),
        Value("30000"),
        "Local cap on one peer exchange; never sent to peers.",
    ),
    var(
        "RACER_READER_STALL_TIMEOUT_MS",
        uint(1, 86_400_000, MS),
        Value("10000"),
        "Longest a reader may stall; at most `RACER_REQUEST_TIMEOUT_MS`.",
    ),
    var(
        "RACER_SHUTDOWN_TIMEOUT_MS",
        uint(1, 3_600_000, MS),
        Value("30000"),
        "Drain deadline at shutdown.",
    ),
    var(
        "RACER_SEND_TAG_PAIR",
        text(TextKind::Other),
        Unset("off"),
        "`sender,receiver` node UUIDs whose peer sends get a sampled AEAD tag check for diagnosis.",
    ),
    control(var(
        "RACER_CONTROL_LISTEN",
        text(TextKind::Address),
        Unset("`[RACER_POD_IP]:8443`"),
        "Control seat listener. `:port` binds every IPv4 address.",
    )),
    control(var(
        "RACER_WEBHOOK_LISTEN",
        text(TextKind::Address),
        Unset("`[RACER_POD_IP]:9443`"),
        "Object sidecar admission webhook listener. `:port` binds every IPv4 address.",
    )),
    control(var(
        "RACER_RETAINED_PAGE_KEYS",
        uint(1, racer_wire::control::MAX_RETAINED_PAGE_KEYS as u64, COUNT),
        Value("7"),
        "Readable page keys per cache: the active key plus older decrypt keys. Read by the authority. Lowering it never drops keys at once: extra decrypt keys are dropped at the next key rotation. Caches with writes enabled always keep at least 2 (the active key and the previous one), so written pages can be rekeyed within one rotation interval.",
    )),
    control(var(
        "RACER_KUBE_API_CA",
        text(TextKind::Path),
        Value("/var/run/secrets/kubernetes.io/serviceaccount/ca.crt"),
        "Kubernetes API CA bundle.",
    )),
    control(var(
        "RACER_KUBE_API_TOKEN",
        text(TextKind::Path),
        Value("/var/run/secrets/kubernetes.io/serviceaccount/token"),
        "Default-audience token, used only for the Kubernetes API.",
    )),
    control(var(
        "RACER_DAEMONSET",
        text(TextKind::Name),
        Value("racer"),
        "Dataplane DaemonSet name.",
    )),
    control(var(
        "RACER_SERVICE_ACCOUNT",
        text(TextKind::Name),
        Value("racer"),
        "Dataplane ServiceAccount name.",
    )),
];
