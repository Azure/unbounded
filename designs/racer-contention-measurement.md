# Racer scheduling measurement

Status: diagnostic procedure, not a measured performance result. No production
workload was available during development. Kernel tracing was not available in
the development environment. This does not justify splitting disk reads or
changing io-wq limits.

## Read-only sampling

Run on the node in the Racer process's PID/proc namespace, with an account that
already has permission to read that process's proc files. Python 3.9 or newer on
Linux is sufficient; no packages, service changes, root, or sysctl changes are
required by the helper. A restricted proc mount can still deny access. Select
the actual Racer process leader PID, not the container runtime or a worker TID.

```sh
RACER_PID=12345
python3 hack/scripts/racer-contention.py "$RACER_PID" --duration 30 --interval 1 > tmp/racer-contention.json
```

The helper only reads `stat`, `status`, and task directory entries under the
selected proc process. It never signals or attaches to Racer, opens disks, reads
environment variables, exports command lines, or changes kernel settings. It
does not validate the executable: selecting the correct process is the caller's
responsibility. Proc reads still consume CPU and can perturb a busy node; keep
the interval and workload consistent when comparing runs.

Output is JSON. A fatal process/permission/identity error has exit code 1 and
`status: "error"`; argument errors have exit code 2. A completed collection has
exit code 0, with `status: "partial"` if it observed churn, counter resets,
unreadable thread samples, or no matched thread intervals. `status: "ok"` means
only that no such gaps were observed, not that no short-lived threads existed.

### Counter and coverage semantics

- `observed_context_switches` sums voluntary and involuntary counter deltas
  across identical `(TID, start_time_ticks)` pairs in adjacent snapshots.
  `threads` provides the same counters per observed identity, including the
  process leader. `/proc/PID/status` alone is **not** a whole-process switch sum.
- The process directory stays pinned for the whole collection. Thread
  directories stay pinned during their reads. Process identity is checked before
  and after each scan, and thread identity before and after each status read.
  Process exit or replacement ends the measurement rather than following a
  replacement PID. Thread births, deaths, and TID reuse never import a thread's
  lifetime counter as an interval delta.
- A decrease in either switch counter discards both deltas for that thread
  interval and rebaselines at the next snapshot. An unreadable sample breaks
  adjacency: the helper does not bridge it using an older counter.
- `coverage` lists observed appearances/disappearances, reset intervals, matched
  intervals, and thread sample errors. Appearances/disappearances can be either
  actual churn or missing samples. A thread seen only once has no delta row.
- Snapshots are not atomic. Threads that start and exit between snapshots are
  invisible; switches before the first or after the last matched observation of
  a thread are omitted. The observed sum is not an exact whole-process total.
  Even a stable observed population cannot prove that the window was complete.
- Rates divide the observed sum by actual monotonic elapsed time between the
  first and last successful snapshots, not the requested duration. Per-thread
  rates also use that full window, not only the thread's matched intervals.
  Scan overhead can extend the window. An error after successful snapshots
  preserves observed deltas, marked as an incomplete measurement.
- Voluntary/involuntary switches do not measure scheduling delay, migrations,
  wakeup counts, CPU usage, or the reason for kernel offload. Those quantities
  must not be inferred from these counters alone.

For normalization, `--page-delta N` accepts an externally measured, nonnegative
page **delta for this same window**, not a cumulative Prometheus counter, byte
count, or request count. It reports `observed_switches * 1000000 / N`. The helper
does not scrape Racer or align an external counter window automatically. Only
supply a delta when that alignment is established by the workload driver. Omit
it otherwise. Missing/zero deltas and interrupted/error windows yield `null`,
not zero, for per-million-page values. Record the exact page counter definition
and labels with the experiment; different page-source counters can count
different stages of the same workload.

The default is 30 seconds with one-second intervals. Inputs are bounded to 0.1
through 3600 seconds, at most 3600 intervals, 16384 tasks per scan, 65536 retained
identities, and 64 KiB per proc file. Counter errors and bound failures are
reported, not silently truncated.

## Separate, explicitly authorized tracing

The JSON always reports eventfd writes, io-wq switches/causes, and runqueue delay
as unavailable. It never counts arbitrary `kworker` or `iou-wrk` names as Racer
work. Kernel task names and parentage alone do not establish which Racer
request or ring owns work, nor why the kernel offloaded it.

If the node operator separately approves kernel tracing and existing permissions
allow it, the following is an **untested, kernel-dependent** bpftrace example
for eventfd file-operation attempts and return values in Racer's process context:

```sh
bpftrace -e '
kprobe:eventfd_write /pid == $1/ { @attempts = count(); @entered[tid] = 1; }
kretprobe:eventfd_write /@entered[tid]/ {
  @returns[retval] = count(); delete(@entered[tid]);
}
interval:s:30 { exit(); }
' "$RACER_PID"
```

Do not run this by escalating privileges, relaxing sysctls/seccomp, mounting
tracefs, or modifying node configuration as part of this procedure. Missing
symbols, denied access, probe attachment errors, and lost events mean the metric
is unavailable, not zero. Stop if Racer exits; this numeric-PID trace does not
protect against PID reuse. Keep trace output separate from helper JSON and do
not normalize it against a different window. Tracing itself adds overhead.

An `eventfd_write` return of 8 counts a successful eight-byte write through that
kernel function. Attempts can fail and are not successful wakes. This filter
does not cover eventfd signaling executed in other kernel contexts and does not
identify a lane, call site, or wake recipient. Racer has eventfds beyond lane
wakes, including profiling completion (`cmd/racer/src/profiling.rs:168-176`,
`203-218`). Lane `WakeHandle::wake` coalesces notifications before calling write
(`cmd/racer/io/src/ring/mod.rs:244-259`), so even a valid eventfd write count is
not a wake-call count or an explanation of contention.

For io-wq attribution, first inspect the running kernel's available io_uring and
scheduler tracepoint schemas with the node operator. Correlate ring/request
identity from Racer submission through enqueue and worker execution before
attributing worker scheduling. Count dropped events and correlate completion
and errors. Tracepoint availability and fields vary by kernel; a generic recipe
cannot promise this evidence. Distinguish evidence of offload from evidence of
its cause. An opcode or an async flag alone does not establish a filesystem,
device, or kernel reason. Until a correlated trace supports an explanation,
record the reason as unknown.

## Validation

```sh
python3 -B -m unittest discover -s hack/scripts -p test_racer_contention.py -v
```

Tests cover proc parsing, pinned PID directories, process exit/reuse, thread
churn, missing counters/permissions, counter resets, bounds, actual elapsed time,
page normalization, and a read-only smoke measurement of the test process.
They do not validate production contention or the optional tracing example.
