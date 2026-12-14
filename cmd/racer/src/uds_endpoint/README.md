# uds_endpoint

Private Linux filesystem-ownership module in `racer` (`src/uds_endpoint`). It
uses only `libc` and the `racer-io` simulation. It does not depend on an
application model, runtime, protocol, reactor, or service-activation policy. It
owns Unix stream socket names, not application readiness or admission.

## Platform and trust boundary

Linux with procfs mounted at `/proc` is required. Operations use descriptor-relative
`openat`/`linkat`/`unlinkat`, `O_PATH`, `O_NOFOLLOW`, `flock`, and `renameat2`
with `RENAME_NOREPLACE`. The filesystem must support socket hard links and
atomic rename. Missing capabilities are errors, not fallbacks to unsafe pathname
operations. No additional privileges are needed for owned paths.

Cooperating effective-UID owners must serialize directory mutation and respect
the persistent lock. A hostile process with the same UID or root is outside the
boundary: Linux has no compare-inode-and-unlink syscall. Inode checks prevent
accidental deletion of already-replaced names, not adversarial races between a
check and a mutation. Ancestor renames do not redirect retained directory handles.

## Layout and ownership API

`Layout::new(lock, canonical, temporary_name)` returns `io::Result<Layout>`.
All configured names must be normal single components (nonempty, not `.`/`..`,
no slash or NUL, at most 255 bytes). The lock and canonical names must be
distinct and must not satisfy the temporary-name predicate. Bind and recovery
check each dynamic temporary name. A filesystem-valid name can still exceed
Linux's Unix socket address limit.

- `open_directory(absolute_path, mode)` walks from `/`, opening every component
  without following symlinks and creating missing directories. Relative paths and
  explicit `.`/`..` components are rejected before creation. `child_directory`
  accepts exactly one normal component. Creation modes are subject to umask.
- `restrict_directory(directory, remove)` only removes permission bits on an
  effective-user-owned directory; non-permission bits in `remove` are ignored.
  It verifies inode, UID, GID, and resulting mode. Linux can also clear setgid.
- `EndpointOwner::acquire(directory, layout)` requires an effective-user-owned
  directory without group/world write access. The persistent lock must be a
  single-link regular file owned by the effective UID, with no execute, special,
  group, or other permission bits. Restrictive owner permissions, including
  mode 000, are repaired to 0600 on the pinned inode before nonblocking exclusive
  `flock`. The lock is never unlinked. `validate` checks directory and lock
  identity and their permissions.
- `BoundSocket::bind(Rc<EndpointOwner>, temporary)` binds the staged temporary
  name, pins the socket, sets mode 0600, and makes the listener nonblocking.
  `accept`, `AsFd`/`AsRawFd`, `identity`, and `basename` expose listener state.
- `BoundSocket::publish(previous)` atomically renames the staged socket over the
  canonical name. With a previous listener it requires both listeners in the
  same directory and the previous inode at the canonical name. Without one, it
  requires the canonical name to be absent and uses `RENAME_NOREPLACE`.
  Publication is per endpoint: a failure leaves that endpoint on its previous
  listener and does not roll back other endpoints.
- `set_mode(mode)` accepts only 000 through 0777 and changes the retained socket
  inode through procfs, never a replacement path. It validates the owner first.
- `file_path`, `same_inode`, and `pin_socket` support pinned-inode operations.
  Descriptor paths remain usable only while the descriptor is retained;
  `pin_socket` rejects non-sockets, foreign ownership, and identity changes.

Final socket drop removes only matching inode names, retaining the owner until
cleanup finishes. Cleanup is best effort. Explicit owner drop unlocks the
persistent lock, including when an inherited or test-only cloned descriptor
aliases it. Callers must not continue operating an inherited listener after its
owner unlocks.

## Crash and recovery ordering

Recovery runs while acquiring the lock:

1. Enumerate the canonical name and every recognized temporary name. Validate
   that each is an effective-user-owned socket before repairing or removing
   anything. Unrelated names are ignored; foreign sockets fail closed.
2. Pin and revalidate each socket against the namespace snapshot one at a time,
   keeping descriptor use bounded independently of the number of stale sockets.
   If a validated socket lacks owner-write permission, add that bit to its
   pinned inode. Probe every socket with a nonblocking connection through its
   pinned procfs path. Only `ECONNREFUSED` proves staleness; success or a busy
   connection means live, and permission or other syscall errors are not treated
   as stale. A successful probe can enqueue a connection that immediately
   closes on the live listener.
3. Revalidate the owner, remove the matching canonical name first, then staged
   temporary names. The persistent lock remains.

Recovery removes stale owned endpoints; it does not restore an application's
previous generation. These guarantees concern process failure, not power-loss
durability: there is no fsync-backed durable journal.

## Publication limits

Stage each bind and final mode before publication, retaining `Rc` owners. Each
rename is atomic, but multi-endpoint publication is not globally atomic: readers
can observe intermediate states. A failed publish keeps that endpoint's previous
listener and does not roll back already-published endpoints. Application
control-state commit, cancellation, retirement, readiness, and when to drop old
listeners remain the caller's responsibility.

**Rename does not migrate the listen backlog.** Connections queued on the old
listener stay there; new connections to canonical reach the new listener.
Already accepted streams also remain independent. Callers must retain/drain or
deliberately retire the old listener according to their service policy.

## Validation

Run from `cmd/racer`. No new dependencies or privileged test setup are needed.
The ownership integration fixture uses Cargo's `CARGO_TARGET_TMPDIR`; cleanup
avoids a second panic during unwinding. Crash and umask cases run in isolated
subprocesses, not through process-wide umask changes or fork inside parallel
test workers.

```sh
timeout --signal=TERM --kill-after=10s 300s env CARGO_BUILD_JOBS=2 cargo test -p racer --lib uds_endpoint
timeout --signal=TERM --kill-after=10s 300s env CARGO_BUILD_JOBS=2 cargo test -p racer --test uds_endpoint_ownership
timeout --signal=TERM --kill-after=10s 300s env CARGO_BUILD_JOBS=2 cargo clippy -p racer --all-targets --all-features -- -D warnings
timeout --signal=TERM --kill-after=10s 300s cargo fmt --all --check
```

The ignored crash-state and descriptor-limit driver tests are invoked by their
parent integration tests with private fixture arguments; do not run them
directly. `EndpointOwner::clone_lock_for_test` exists only under `cfg(test)`
and exposes only a cloned lock descriptor for lifecycle tests. It does not
substitute a filesystem model for production syscalls.