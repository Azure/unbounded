//! Filesystem operations under a caller [`Scope`]. Each composite runs the
//! reactor's own filesystem operation as one scoped operation, so every
//! submission carries the scope and its completion fences.
use super::{Buffer, PATH_BYTES, ReadBuffer, Replacement, ReplacementError};
use crate::{
    Error, Operation, Result, Scope,
    scoped::{Reactor, SubmissionKind, descriptor::Descriptor},
};
#[cfg(test)]
use std::task::{Context, Poll};
#[cfg(test)]
use std::time::Duration;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use std::{ffi::CString, num::NonZeroUsize};
#[allow(unused_imports)]
use std::{
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    },
    path::PathBuf,
};

pub use secure::SecureFiles;

/// The filesystem operation traits, for `use ...::prelude::*`.
pub mod prelude {
    pub use super::{Files, ReplaceFiles, SecureFiles};
}

/// Descriptor filesystem operations sharing the reactor's completion fences.
pub trait Files<S: Scope> {
    /// Allocate zero-initialized, quota-owning storage sized for one I/O submission.
    fn file_buffer(&self, length: usize) -> Result<Buffer>;

    /// Copy caller bytes into stable, zeroizing storage charged to this reactor.
    fn file_bytes(&self, bytes: &[u8]) -> Result<Buffer>;

    /// Read from offset zero through EOF, probing one byte beyond `limit`.
    /// Output reserves and charges the full caller-selected limit up front.
    /// Callers validate type, permissions, and service ceilings before calling.
    fn file_read_bounded<'a>(
        &'a self,
        fd: Rc<Descriptor>,
        limit: usize,
        chunk: NonZeroUsize,
        scope: &'a S,
    ) -> Operation<'a, ReadBuffer, S::Error>;

    /// Open a pathname relative to `dir` (or the working directory). Created
    /// files are owner-only (0600, reduced by umask). O_PATH accepts only
    /// DIRECTORY/NOFOLLOW/CLOEXEC, without forced NONBLOCK. Linux's 4096-byte
    /// path limit includes NUL; filesystem NAME_MAX still applies.
    fn file_open<'a>(
        &'a self,
        dir: Option<Rc<Descriptor>>,
        path: CString,
        flags: i32,
        resolve: u64,
        scope: &'a S,
    ) -> Operation<'a, Rc<Descriptor>, S::Error>;

    /// Read basic metadata through an owned descriptor.
    fn file_stat<'a>(
        &'a self,
        fd: Rc<Descriptor>,
        scope: &'a S,
    ) -> Operation<'a, libc::statx, S::Error>;

    /// Sync a file or directory while retaining its descriptor through the CQE fence.
    fn file_sync<'a>(&'a self, fd: Rc<Descriptor>, scope: &'a S) -> Operation<'a, (), S::Error>;

    /// Rename within a pinned directory; cancellation is not proof it did not execute.
    /// Callers own name validation, namespace serialization, and durability policy.
    fn file_rename<'a>(
        &'a self,
        dir: Rc<Descriptor>,
        from: CString,
        to: CString,
        scope: &'a S,
    ) -> Operation<'a, (), S::Error>;

    /// Unlink relative to a pinned parent without an implicit directory sync.
    fn file_unlink<'a>(
        &'a self,
        dir: Rc<Descriptor>,
        name: CString,
        scope: &'a S,
    ) -> Operation<'a, (), S::Error>;
}

impl<S: Scope> Files<S> for Reactor<S> {
    /// Allocate zero-initialized, quota-owning storage sized for one I/O submission.
    fn file_buffer(&self, length: usize) -> Result<Buffer> {
        Buffer::new(length)
    }

    /// Copy caller bytes into stable, zeroizing storage charged to this reactor.
    fn file_bytes(&self, bytes: &[u8]) -> Result<Buffer> {
        let mut buffer = self.file_buffer(bytes.len())?;
        buffer.data.copy_from_slice(bytes);
        Ok(buffer)
    }

    /// Read from offset zero through EOF, probing one byte beyond `limit`.
    /// Output reserves and charges the full caller-selected limit up front.
    /// Callers validate type, permissions, and service ceilings before calling.
    fn file_read_bounded<'a>(
        &'a self,
        fd: Rc<Descriptor>,
        limit: usize,
        chunk: NonZeroUsize,
        scope: &'a S,
    ) -> Operation<'a, ReadBuffer, S::Error> {
        self.run(scope, None, SubmissionKind::OtherIo, move |io, ctx| {
            let (io, ctx) = (io.clone(), ctx.clone());
            async move { io.read_bounded(fd, limit, chunk, &ctx).await }
        })
    }

    /// Open a pathname relative to `dir` (or the working directory). Created
    /// files are owner-only (0600, reduced by umask). O_PATH accepts only
    /// DIRECTORY/NOFOLLOW/CLOEXEC, without forced NONBLOCK. Linux's 4096-byte
    /// path limit includes NUL; filesystem NAME_MAX still applies.
    fn file_open<'a>(
        &'a self,
        dir: Option<Rc<Descriptor>>,
        path: CString,
        flags: i32,
        resolve: u64,
        scope: &'a S,
    ) -> Operation<'a, Rc<Descriptor>, S::Error> {
        Box::pin(async move {
            if path.as_bytes().len() > PATH_BYTES {
                return Err(Error::InvalidInput.into());
            }
            open_flags(flags)?;
            let opened = self
                .run_holding(
                    scope,
                    None,
                    SubmissionKind::OtherIo,
                    None,
                    move |io, ctx| {
                        let op = io.open(dir, path, flags, resolve, ctx);
                        async move { op?.await }
                    },
                )
                .await;
            Ok(Rc::new(opened?))
        })
    }

    /// Read basic metadata through an owned descriptor.
    fn file_stat<'a>(
        &'a self,
        fd: Rc<Descriptor>,
        scope: &'a S,
    ) -> Operation<'a, libc::statx, S::Error> {
        Box::pin(async move {
            self.run_holding(
                scope,
                None,
                SubmissionKind::OtherIo,
                None,
                move |io, ctx| io.stat(fd, ctx),
            )
            .await
        })
    }

    /// Sync a file or directory while retaining its descriptor through the CQE fence.
    fn file_sync<'a>(&'a self, fd: Rc<Descriptor>, scope: &'a S) -> Operation<'a, (), S::Error> {
        self.run(scope, None, SubmissionKind::OtherIo, move |io, ctx| {
            io.fsync(fd, false, ctx)
        })
    }

    /// Rename within a pinned directory; cancellation is not proof it did not execute.
    /// Callers own name validation, namespace serialization, and durability policy.
    fn file_rename<'a>(
        &'a self,
        dir: Rc<Descriptor>,
        from: CString,
        to: CString,
        scope: &'a S,
    ) -> Operation<'a, (), S::Error> {
        Box::pin(async move {
            path_check(&[&from, &to])?;
            self.run_holding(
                scope,
                None,
                SubmissionKind::OtherIo,
                None,
                move |io, ctx| {
                    let op = io.rename(dir, from, to, 0, ctx);
                    async move { op?.await }
                },
            )
            .await
        })
    }

    /// Unlink relative to a pinned parent without an implicit directory sync.
    fn file_unlink<'a>(
        &'a self,
        dir: Rc<Descriptor>,
        name: CString,
        scope: &'a S,
    ) -> Operation<'a, (), S::Error> {
        Box::pin(async move {
            path_check(&[&name])?;
            self.run(scope, None, SubmissionKind::OtherIo, move |io, ctx| {
                let op = io.unlink(dir, name, 0, false, ctx);
                async move { op?.await }
            })
            .await
        })
    }
}

/// Validate Linux pathname bounds.
fn path_check(paths: &[&CString]) -> Result<()> {
    if paths.iter().any(|p| p.as_bytes().len() > PATH_BYTES) {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

/// Validate openat2 flag combinations and choose secure creation permissions.
fn open_flags(flags: i32) -> Result<(i32, u64)> {
    if flags & libc::O_PATH != 0 {
        if flags & !(libc::O_PATH | libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW) != 0 {
            return Err(Error::InvalidInput);
        }
        return Ok((flags | libc::O_CLOEXEC, 0));
    }
    let tmpfile = flags & libc::O_TMPFILE == libc::O_TMPFILE;
    if (tmpfile && flags & libc::O_ACCMODE == libc::O_RDONLY)
        || flags & libc::O_ACCMODE == libc::O_ACCMODE
    {
        return Err(Error::InvalidInput);
    }
    Ok((
        flags | libc::O_CLOEXEC,
        if flags & libc::O_CREAT != 0 || tmpfile {
            0o600
        } else {
            0
        },
    ))
}

/// Staged replacement sharing the reactor's completion fences.
pub trait ReplaceFiles<S: Scope> {
    /// Write a fresh empty stage, then atomically rename it. Reused/nonempty stages
    /// are rejected, including for empty input. Failure cleanup remains caller-owned.
    fn file_replace<'a>(
        &'a self,
        replacement: Replacement,
        buffer: Buffer,
        scope: &'a S,
    ) -> Operation<'a, (), ReplacementError<S::Error>>;

    /// Write a fresh stage with reusable, bounded scratch, then publish it.
    /// The input may exceed the scratch limit. Stage creation and failure cleanup
    /// remain caller-owned, just as for [`Self::file_replace`].
    fn file_replace_chunked<'a>(
        &'a self,
        replacement: Replacement,
        bytes: &'a [u8],
        chunk: NonZeroUsize,
        scope: &'a S,
    ) -> Operation<'a, (), ReplacementError<S::Error>>;
}

impl<S: Scope> ReplaceFiles<S> for Reactor<S> {
    fn file_replace<'a>(
        &'a self,
        replacement: Replacement,
        buffer: Buffer,
        scope: &'a S,
    ) -> Operation<'a, (), ReplacementError<S::Error>> {
        Box::pin(self::replacement(self, scope, move |io, ctx| {
            let (io, ctx) = (io.clone(), ctx.clone());
            async move { Ok(io.replace_buffer(replacement, buffer, &ctx).await) }
        }))
    }

    fn file_replace_chunked<'a>(
        &'a self,
        replacement: Replacement,
        bytes: &'a [u8],
        chunk: NonZeroUsize,
        scope: &'a S,
    ) -> Operation<'a, (), ReplacementError<S::Error>> {
        Box::pin(self::replacement(self, scope, move |io, ctx| {
            let (io, ctx) = (io.clone(), ctx.clone());
            async move { Ok(io.replace(replacement, bytes, chunk, &ctx).await) }
        }))
    }
}

/// Run one replacement under `scope`. Within the failed phase, a scope
/// failure takes precedence over the operation's own error.
async fn replacement<'a, S: Scope, F>(
    r: &'a Reactor<S>,
    scope: &'a S,
    make: impl FnOnce(&crate::Reactor, &crate::OpCtx) -> F + 'a,
) -> Result<(), ReplacementError<S::Error>>
where
    F: std::future::Future<Output = Result<std::result::Result<(), ReplacementError>>> + 'a,
{
    let outcome = r
        .run(scope, None, SubmissionKind::OtherIo, make)
        .await
        .map_err(ReplacementError::BeforeRename)?;
    outcome.map_err(|failure| failure.map(|cause| scope.check().err().unwrap_or(cause.into())))
}

pub mod secure {
    //! Descriptor-relative traversal, metadata primitives, and secure policy helpers.
    //! The primitives accept caller-selected bounds and access requirements. Composed
    //! helpers cap files at 1 MiB and optionally require owner-only permissions and
    //! a single link for regular files, using the descriptor's actual backend.
    use super::*;
    use crate::fs::SMALL_FILE_BYTES;
    use std::{ffi::OsStr, path::Path};

    pub use crate::fs::{
        AccessError, AccessRequirements, BENEATH, NO_MAGICLINKS, NO_SYMLINKS, check_access,
        check_regular_size, component, path_name,
    };

    /// Filesystem hosting policy without application request IDs or executors.
    pub trait Host {
        /// Caller cancellation and error boundary.
        type Scope: Scope;

        /// Serving worker's explicitly driven reactor.
        fn reactor(&self) -> &Reactor<Self::Scope>;

        /// Allocate an independent attempt while retaining parent cancellation/deadline.
        fn fresh_scope(
            &self,
            parent: &Self::Scope,
        ) -> Result<Self::Scope, <Self::Scope as Scope>::Error>;

        /// Fence all submissions of the previous attempt, including abandoned futures.
        fn fence<'a>(
            &'a self,
            previous: &'a Self::Scope,
        ) -> Operation<'a, (), <Self::Scope as Scope>::Error>;

        /// Identify only the caller's missing-file error, never cancellation.
        fn is_missing(error: <Self::Scope as Scope>::Error) -> bool;
    }

    impl<H: Host> Host for Rc<H> {
        /// Preserve the underlying host's cancellation and error policy.
        type Scope = H::Scope;

        /// Borrow the same worker-local reactor through shared host ownership.
        fn reactor(&self) -> &Reactor<Self::Scope> {
            (**self).reactor()
        }

        /// Delegate independent attempt allocation without replacing parent policy.
        fn fresh_scope(
            &self,
            parent: &Self::Scope,
        ) -> Result<Self::Scope, <Self::Scope as Scope>::Error> {
            (**self).fresh_scope(parent)
        }

        /// Retain shared host ownership while the previous attempt is fenced.
        fn fence<'a>(
            &'a self,
            previous: &'a Self::Scope,
        ) -> Operation<'a, (), <Self::Scope as Scope>::Error> {
            (**self).fence(previous)
        }

        /// Preserve the host's exact missing-file classification.
        fn is_missing(error: <Self::Scope as Scope>::Error) -> bool {
            H::is_missing(error)
        }
    }

    /// Serializes a namespace owner and retains abandoned attempts until fenced.
    pub struct Attempts<S: Scope> {
        busy: Cell<bool>,

        previous: RefCell<Option<S>>,
    }

    impl<S: Scope> Default for Attempts<S> {
        /// Start an idle namespace owner without a previous attempt to fence.
        fn default() -> Self {
            Self {
                busy: Cell::new(false),
                previous: RefCell::new(None),
            }
        }
    }

    impl<S: Scope> Attempts<S> {
        /// Fence the previous attempt before publishing a fresh submission scope.
        pub async fn begin<H: Host<Scope = S>>(
            &self,
            host: &H,
            parent: &S,
        ) -> Result<(crate::exec::Busy<'_>, S), S::Error> {
            parent.check()?;
            let guard = crate::exec::Busy::try_enter(&self.busy)?;
            let previous = self.previous.borrow().clone();
            if let Some(previous) = previous {
                host.fence(&previous).await?;
            }
            let scope = host.fresh_scope(parent)?;
            *self.previous.borrow_mut() = Some(scope.clone());
            Ok((guard, scope))
        }
    }

    /// Check host metadata for owner-only access using the process's effective UID.
    /// Require one link for regular files. Explicit-owner callers use [`check_access`].
    pub fn check_private(stat: &libc::statx, regular: bool) -> Result<(), AccessError> {
        // SAFETY: geteuid has no memory or lifetime preconditions.
        check_access(
            stat,
            AccessRequirements {
                owner: unsafe { libc::geteuid() },
                forbidden_mode: 0o077,
                links: regular.then_some(1),
            },
        )
    }

    /// Pin a symlink-free directory, optionally creating and checking private access.
    pub async fn directory<S: Scope>(
        r: &Reactor<S>,
        path: &Path,
        create: bool,
        private: bool,
        scope: &S,
    ) -> Result<Rc<Descriptor>, S::Error>
    where
        S::Error: From<AccessError>,
    {
        let fd = r.file_directory(path, create, PATH_BYTES, scope).await?;
        if private {
            let stat = r.file_stat(fd.clone(), scope).await?;
            crate::fs::check_private(&fd, &stat, false)?;
        }
        Ok(fd)
    }

    /// Read a regular file with a 1 MiB ceiling and optional private access checks.
    pub async fn read_file<S: Scope>(
        r: &Reactor<S>,
        fd: Rc<Descriptor>,
        limit: usize,
        private: bool,
        scope: &S,
    ) -> Result<ReadBuffer, S::Error>
    where
        S::Error: From<AccessError>,
    {
        if limit > SMALL_FILE_BYTES {
            return Err(Error::Overloaded.into());
        }
        let stat = r.file_stat(fd.clone(), scope).await?;
        check_regular_size(&stat, limit as u64)?;
        if private {
            crate::fs::check_private(&fd, &stat, true)?;
        }
        r.file_read_bounded(fd, limit, NonZeroUsize::new(16384).unwrap(), scope)
            .await
    }

    /// Read a projected file, permitting normal symlinks but never magic links.
    pub async fn read_path<S: Scope>(
        r: &Reactor<S>,
        path: &Path,
        limit: usize,
        scope: &S,
    ) -> Result<ReadBuffer, S::Error>
    where
        S::Error: From<AccessError>,
    {
        let fd = r
            .file_open(
                None,
                path_name(path.as_os_str(), PATH_BYTES)?,
                libc::O_RDONLY,
                NO_MAGICLINKS,
                scope,
            )
            .await?;
        read_file(r, fd, limit, false, scope).await
    }

    /// Read one direct child without following symlinks or escaping its pinned parent.
    pub async fn read_at<S: Scope>(
        r: &Reactor<S>,
        dir: &Rc<Descriptor>,
        file: &str,
        limit: usize,
        private: bool,
        scope: &S,
    ) -> Result<ReadBuffer, S::Error>
    where
        S::Error: From<AccessError>,
    {
        let fd = r
            .file_open(
                Some(dir.clone()),
                component(file.as_ref(), PATH_BYTES)?,
                libc::O_RDONLY,
                BENEATH | NO_SYMLINKS,
                scope,
            )
            .await?;
        read_file(r, fd, limit, private, scope).await
    }

    /// Durably replace a bounded file, preserving the exact publication failure phase.
    /// The caller exclusively owns the target and its deterministic stage namespace.
    pub async fn atomic_write<S: Scope>(
        r: &Reactor<S>,
        dir: &Rc<Descriptor>,
        target: &str,
        bytes: &[u8],
        scope: &S,
    ) -> Result<(), ReplacementError<S::Error>> {
        replacement(r, scope, move |io, ctx| {
            let (io, ctx) = (io.clone(), ctx.clone());
            async move { Ok(io.atomic_write(dir, target, bytes, &ctx).await) }
        })
        .await
    }

    /// Remove one child and sync its parent, including when the child was absent.
    pub async fn remove<S: Scope>(
        r: &Reactor<S>,
        dir: &Rc<Descriptor>,
        file: &str,
        scope: &S,
    ) -> Result<(), S::Error> {
        r.file_remove_synced(dir.clone(), component(file.as_ref(), PATH_BYTES)?, scope)
            .await
    }

    /// Path-walking filesystem operations sharing the reactor's completion fences.
    pub trait SecureFiles<S: Scope> {
        /// Walk from `/` or `.`, pinning directories and rejecting parent components
        /// and symlinks. Creation uses owner-only mode and syncs each parent even
        /// when its child already exists. Access checks remain caller-owned.
        fn file_directory<'a>(
            &'a self,
            path: &'a Path,
            create: bool,
            path_limit: usize,
            scope: &'a S,
        ) -> Operation<'a, Rc<Descriptor>, S::Error>;

        /// Remove a relative component and sync its parent even if it was absent,
        /// restoring the durability fence after a previously canceled unlink.
        fn file_remove_synced<'a>(
            &'a self,
            directory: Rc<Descriptor>,
            name: CString,
            scope: &'a S,
        ) -> Operation<'a, (), S::Error>;

        /// Remove and fence a stale stage, then exclusively create an owner-only
        /// file without following symlinks. Naming, serialization, publication,
        /// and failure cleanup remain caller-owned.
        fn file_stage<'a>(
            &'a self,
            directory: Rc<Descriptor>,
            temporary: &'a OsStr,
            name_limit: usize,
            scope: &'a S,
        ) -> Operation<'a, Rc<Descriptor>, S::Error>;
    }

    impl<S: Scope> SecureFiles<S> for Reactor<S> {
        fn file_directory<'a>(
            &'a self,
            path: &'a Path,
            create: bool,
            path_limit: usize,
            scope: &'a S,
        ) -> Operation<'a, Rc<Descriptor>, S::Error> {
            Box::pin(async move {
                path_name(path.as_os_str(), path_limit)?;
                self.run(scope, None, SubmissionKind::OtherIo, move |io, ctx| {
                    let (io, ctx) = (io.clone(), ctx.clone());
                    async move { io.open_directory(path, create, false, &ctx).await }
                })
                .await
            })
        }

        fn file_remove_synced<'a>(
            &'a self,
            directory: Rc<Descriptor>,
            name: CString,
            scope: &'a S,
        ) -> Operation<'a, (), S::Error> {
            self.run(scope, None, SubmissionKind::OtherIo, move |io, ctx| {
                let (io, ctx) = (io.clone(), ctx.clone());
                async move { io.remove_synced(directory, name, &ctx).await }
            })
        }

        fn file_stage<'a>(
            &'a self,
            directory: Rc<Descriptor>,
            temporary: &'a OsStr,
            name_limit: usize,
            scope: &'a S,
        ) -> Operation<'a, Rc<Descriptor>, S::Error> {
            Box::pin(async move {
                component(temporary, name_limit)?;
                self.run(scope, None, SubmissionKind::OtherIo, move |io, ctx| {
                    let (io, ctx) = (io.clone(), ctx.clone());
                    async move { io.create_stage(directory, temporary, &ctx).await }
                })
                .await
            })
        }
    }

    #[cfg(test)]
    mod tests {
        //! Pure validation covers malformed names and incomplete metadata snapshots.
        use super::*;

        /// Serialize namespace use and retain failed or abandoned fences for retry.
        #[test]
        fn attempts_retain_previous_scope_until_fence_and_fresh_scope_succeed() {
            /// Identify independent attempts while allowing parent admission failure.
            #[derive(Clone)]
            struct Request(u64, bool);

            impl Scope for Request {
                /// Keep fixture failures in the runtime boundary.
                type Error = Error;

                /// Reject canceled parent requests before any host callbacks.
                fn check(&self) -> Result<()> {
                    if self.1 { Err(Error::Canceled) } else { Ok(()) }
                }
            }

            /// Record fence order and inject pending, failed, and successful host callbacks.
            struct Hosting {
                reactor: Reactor<Request>,

                next: Cell<u64>,

                fences: RefCell<Vec<u64>>,

                ready: Cell<bool>,

                fail_fence: Cell<bool>,

                fail_fresh: Cell<bool>,
            }

            impl Host for Hosting {
                /// Preserve attempt identity in each fenced scope.
                type Scope = Request;

                /// Expose a lazy reactor without allocating a kernel ring.
                fn reactor(&self) -> &Reactor<Request> {
                    &self.reactor
                }

                /// Allocate a new identity only after successful fencing.
                fn fresh_scope(&self, _: &Request) -> Result<Request> {
                    if self.fail_fresh.get() {
                        return Err(Error::Unavailable);
                    }
                    let next = self.next.get() + 1;
                    self.next.set(next);
                    Ok(Request(next, false))
                }

                /// Hold the prior identity until the caller explicitly permits its fence.
                fn fence<'a>(&'a self, previous: &'a Request) -> Operation<'a, ()> {
                    self.fences.borrow_mut().push(previous.0);
                    Box::pin(futures::future::poll_fn(move |_| {
                        if !self.ready.get() {
                            Poll::Pending
                        } else if self.fail_fence.get() {
                            Poll::Ready(Err(Error::Io))
                        } else {
                            Poll::Ready(Ok(()))
                        }
                    }))
                }

                /// Never classify cancellation as missing-file success.
                fn is_missing(error: Error) -> bool {
                    error == Error::NotFound
                }
            }

            let host = Rc::new(Hosting {
                reactor: Reactor::new(4, &crate::Env::host()),
                next: Cell::new(0),
                fences: RefCell::default(),
                ready: Cell::new(false),
                fail_fence: Cell::new(false),
                fail_fresh: Cell::new(false),
            });
            assert!(std::ptr::eq(Host::reactor(&host), &host.reactor));
            assert!(<Rc<Hosting> as Host>::is_missing(Error::NotFound));
            assert!(!<Rc<Hosting> as Host>::is_missing(Error::Canceled));
            let attempts = Attempts::default();
            let parent = Request(0, false);
            let (guard, scope) =
                futures::executor::block_on(attempts.begin(&host, &parent)).unwrap();
            assert_eq!(scope.0, 1);
            assert!(matches!(
                futures::executor::block_on(attempts.begin(&host, &parent)),
                Err(Error::Overloaded)
            ));
            drop(guard);
            let mut pending = Box::pin(attempts.begin(&host, &parent));
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            assert!(pending.as_mut().poll(&mut cx).is_pending());
            assert_eq!(host.next.get(), 1);
            drop(pending);
            host.ready.set(true);
            host.fail_fence.set(true);
            assert!(matches!(
                futures::executor::block_on(attempts.begin(&host, &parent)),
                Err(Error::Io)
            ));
            host.fail_fence.set(false);
            host.fail_fresh.set(true);
            assert!(matches!(
                futures::executor::block_on(attempts.begin(&host, &parent)),
                Err(Error::Unavailable)
            ));
            host.fail_fresh.set(false);
            let (guard, scope) =
                futures::executor::block_on(attempts.begin(&host, &parent)).unwrap();
            assert_eq!(scope.0, 2);
            assert_eq!(&*host.fences.borrow(), &[1, 1, 1, 1]);
            drop(guard);
            assert!(matches!(
                futures::executor::block_on(attempts.begin(&host, &Request(0, true))),
                Err(Error::Canceled)
            ));
            assert_eq!(host.next.get(), 2);
            let (guard, _) = futures::executor::block_on(attempts.begin(&host, &parent)).unwrap();
            assert_eq!(host.fences.borrow().last(), Some(&2));
            drop(guard);
        }

        /// Preserve arbitrary name bytes while rejecting escapes and invalid limits.
        #[test]
        fn names_preserve_bytes_and_reject_invalid_components_and_limits() {
            for name in ["", ".", "..", "/", "/child", "a/b", "a/", "a\0b"] {
                assert_eq!(
                    component(name.as_ref(), 4096),
                    Err(Error::InvalidInput),
                    "{name:?}"
                );
            }
            let name = OsStr::from_bytes(b"\xffchild");
            assert_eq!(component(name, 6).unwrap().as_bytes(), name.as_bytes());
            assert_eq!(component(name, 5), Err(Error::InvalidInput));
            assert_eq!(path_name(OsStr::new(""), 0).unwrap().as_bytes(), b"");
            assert!(path_name(OsStr::new("/a/../b"), 7).is_ok());
            assert_eq!(path_name(OsStr::new("a\0b"), 3), Err(Error::InvalidInput));
        }

        /// Require complete metadata before evaluating the requested access policy.
        #[test]
        fn access_checks_completeness_owner_modes_and_optional_exact_links() {
            let mut stat: libc::statx = unsafe { std::mem::zeroed() };
            stat.stx_mask = libc::STATX_MODE | libc::STATX_UID | libc::STATX_NLINK;
            stat.stx_mode = libc::S_IFREG as u16 | 0o600;
            stat.stx_uid = 123;
            stat.stx_nlink = 1;
            let required = AccessRequirements {
                owner: 123,
                forbidden_mode: 0o077,
                links: Some(1),
            };
            assert_eq!(check_access(&stat, required), Ok(()));
            for bit in [libc::STATX_MODE, libc::STATX_UID, libc::STATX_NLINK] {
                stat.stx_mask ^= bit;
                assert_eq!(
                    check_access(&stat, required),
                    Err(AccessError::MissingMetadata)
                );
                stat.stx_mask ^= bit;
            }
            assert_eq!(
                check_access(
                    &stat,
                    AccessRequirements {
                        owner: 124,
                        ..required
                    }
                ),
                Err(AccessError::PermissionDenied)
            );
            for bit in [0o040, 0o020, 0o010, 0o004, 0o002, 0o001] {
                stat.stx_mode |= bit;
                assert_eq!(
                    check_access(&stat, required),
                    Err(AccessError::PermissionDenied)
                );
                stat.stx_mode &= !bit;
            }
            for links in [0, 2, u32::MAX] {
                stat.stx_nlink = links;
                assert_eq!(
                    check_access(&stat, required),
                    Err(AccessError::PermissionDenied)
                );
                assert_eq!(
                    check_access(
                        &stat,
                        AccessRequirements {
                            links: None,
                            ..required
                        }
                    ),
                    Ok(())
                );
            }
        }

        /// Bound regular-file size and reject wrong types or missing stat fields.
        #[test]
        fn regular_size_checks_empty_exact_oversized_type_and_missing_fields() {
            let mut stat: libc::statx = unsafe { std::mem::zeroed() };
            stat.stx_mask = libc::STATX_TYPE | libc::STATX_SIZE;
            stat.stx_mode = libc::S_IFREG as u16;
            assert_eq!(check_regular_size(&stat, 0), Ok(()));
            stat.stx_size = 10;
            assert_eq!(check_regular_size(&stat, 10), Ok(()));
            assert_eq!(check_regular_size(&stat, 9), Err(Error::InvalidInput));
            for kind in [libc::S_IFDIR, libc::S_IFLNK, libc::S_IFIFO] {
                stat.stx_mode = kind as u16;
                assert_eq!(check_regular_size(&stat, 10), Err(Error::InvalidInput));
            }
            stat.stx_mode = libc::S_IFREG as u16;
            for bit in [libc::STATX_TYPE, libc::STATX_SIZE] {
                stat.stx_mask ^= bit;
                assert_eq!(check_regular_size(&stat, 10), Err(Error::InvalidInput));
                stat.stx_mask ^= bit;
            }
        }
    }
}

#[cfg(test)]
mod secure_tests {
    //! Simulated namespace fault sequences complement host integration coverage.
    use super::*;
    use crate::fs::{
        files::test_support::{drive, poll},
        fixtures::{Admission, Limits, Reactor, scope},
    };
    use crate::sim::{Fault, SimOs};
    use std::{num::NonZeroUsize, path::Path};

    /// Construct the counting reactor used to observe simulated namespace fences.
    fn reactor(sim: &SimOs) -> Reactor {
        Reactor::new(
            Rc::new(Admission::new(Limits {
                queue_entries: NonZeroUsize::new(8).unwrap(),
            })),
            sim,
        )
    }

    /// Keep common namespace backing and charges until abandoned SQEs are fenced.
    #[test]
    fn abandoned_namespace_changes_retain_descriptor_and_admission() {
        for operation in ["mkdir", "unlink", "remove"] {
            let sim = SimOs::new();
            let r = reactor(&sim);
            let request = scope();
            let directory =
                drive(&r, r.file_directory(Path::new("/"), false, 4096, &request)).unwrap();
            let weak = Rc::downgrade(&directory);
            if operation != "mkdir" {
                sim.write_file(Path::new("/entry"), b"old").unwrap();
            }
            sim.inject(
                if operation == "mkdir" {
                    "mkdir"
                } else {
                    "unlink"
                },
                Fault::Delay(10),
            )
            .unwrap();
            let name = CString::new("entry").unwrap();
            let mut future = match operation {
                "unlink" => r.file_unlink(directory, name, &request),
                "mkdir" => r.run(&request, None, SubmissionKind::OtherIo, move |io, ctx| {
                    let op = io.mkdir(directory, name, 0o700, true, ctx);
                    async move { op?.await }
                }),
                _ => r.file_remove_synced(directory, name, &request),
            };
            assert!(poll(&mut future).is_pending());
            drop(future);
            assert_eq!(r.in_flight(), 1);
            assert!(weak.upgrade().is_some());
            drive(&r, r.file_fence(())).unwrap();
            assert_eq!(r.in_flight(), 0);
            assert!(weak.upgrade().is_none());
        }
    }

    /// Validate paths before mutation and reject symlinks during pinned traversal.
    #[test]
    fn traversal_pins_private_directories_and_rejects_parents_symlinks_and_bad_names() {
        let sim = SimOs::new();
        let r = reactor(&sim);
        let request = scope();
        for path in [
            "/must-not-create/../child",
            "/also-absent/child/../../target",
        ] {
            let before = sim.trace().len();
            assert!(matches!(
                drive(&r, r.file_directory(Path::new(path), true, 4096, &request)),
                Err(Error::InvalidConfiguration)
            ));
            assert_eq!(sim.trace().len(), before);
        }
        assert!(sim.metadata(Path::new("/must-not-create")).is_err());
        assert!(sim.metadata(Path::new("/also-absent")).is_err());
        for path in ["/private/child", "private/./child"] {
            let dir = drive(&r, r.file_directory(Path::new(path), true, 4096, &request)).unwrap();
            let stat = drive(&r, r.file_stat(dir, &request)).unwrap();
            assert_eq!(stat.stx_mode as u32, libc::S_IFDIR | 0o700);
        }
        sim.disk().crash().unwrap();
        assert!(sim.metadata(Path::new("/private/child")).is_ok());
        sim.symlink(Path::new("private"), Path::new("/link"))
            .unwrap();
        for (path, limit, error) in [
            ("/link/child", 4096, Error::Os(libc::ELOOP)),
            ("/private/../child", 4096, Error::InvalidConfiguration),
            ("/absent", 4096, Error::NotFound),
            ("/private", 2, Error::InvalidInput),
            ("/bad\0name", 4096, Error::InvalidInput),
        ] {
            assert!(
                matches!(drive(&r, r.file_directory(Path::new(path), false, limit, &request)), Err(actual) if actual == error),
                "{path:?}"
            );
        }
        for path in ["/", ".", ""] {
            assert!(drive(&r, r.file_directory(Path::new(path), false, 4096, &request)).is_ok());
        }
        request.cancel().unwrap();
        assert!(matches!(
            drive(&r, r.file_directory(Path::new("/"), false, 4096, &request)),
            Err(Error::Canceled)
        ));
    }

    /// Sync even existing directories and propagate both mkdir and fsync failures.
    #[test]
    fn existing_directory_creation_reestablishes_fsync_and_propagates_failure() {
        let sim = SimOs::new();
        let r = reactor(&sim);
        sim.create_dir_all(Path::new("/existing")).unwrap();
        sim.inject("fsync", Fault::Errno(libc::EIO)).unwrap();
        assert!(matches!(
            drive(
                &r,
                r.file_directory(Path::new("/existing"), true, 4096, &scope())
            ),
            Err(Error::Os(libc::EIO))
        ));
        drive(
            &r,
            r.file_directory(Path::new("/existing"), true, 4096, &scope()),
        )
        .unwrap();
        sim.disk().crash().unwrap();
        assert!(sim.metadata(Path::new("/existing")).is_ok());
        sim.inject("mkdir", Fault::Errno(libc::EIO)).unwrap();
        assert!(matches!(
            drive(
                &r,
                r.file_directory(Path::new("/new"), true, 4096, &scope())
            ),
            Err(Error::Os(libc::EIO))
        ));
    }

    /// Fence stage cleanup without following links or publishing abandoned work.
    #[test]
    fn stage_removes_only_the_link_and_requires_cleanup_fence_before_exclusive_open() {
        let sim = SimOs::new();
        let r = reactor(&sim);
        let request = scope();
        let dir = drive(&r, r.file_directory(Path::new("/"), false, 4096, &request)).unwrap();
        sim.write_file(Path::new("/target"), b"keep").unwrap();
        sim.symlink(Path::new("target"), Path::new("/stage"))
            .unwrap();
        let stage = drive(
            &r,
            r.file_stage(dir.clone(), "stage".as_ref(), 4096, &request),
        )
        .unwrap();
        let stat = drive(&r, r.file_stat(stage, &request)).unwrap();
        assert_eq!(stat.stx_mode as u32, libc::S_IFREG | 0o600);
        assert_eq!(stat.stx_size, 0);
        assert_eq!(sim.read_file(Path::new("/target")).unwrap(), b"keep");
        assert!(matches!(
            drive(
                &r,
                r.file_stage(dir.clone(), "../target".as_ref(), 4096, &request)
            ),
            Err(Error::InvalidInput)
        ));
        for operation in ["unlink", "fsync", "open"] {
            sim.inject(operation, Fault::Errno(libc::EIO)).unwrap();
            assert!(matches!(
                drive(
                    &r,
                    r.file_stage(dir.clone(), "stage".as_ref(), 4096, &request)
                ),
                Err(Error::Os(libc::EIO))
            ));
            assert_eq!(sim.read_file(Path::new("/target")).unwrap(), b"keep");
        }
        sim.inject("open", Fault::Errno(libc::EEXIST)).unwrap();
        assert!(matches!(
            drive(
                &r,
                r.file_stage(dir.clone(), "stage".as_ref(), 4096, &request)
            ),
            Err(Error::AlreadyExists)
        ));
        sim.inject("fsync", Fault::Errno(libc::EIO)).unwrap();
        assert_eq!(
            drive(
                &r,
                r.file_remove_synced(dir.clone(), CString::new("absent").unwrap(), &request)
            ),
            Err(Error::Os(libc::EIO))
        );
        let mut abandoned = r.file_stage(dir, "stage".as_ref(), 4096, &request);
        sim.inject("unlink", Fault::Delay(10)).unwrap();
        assert!(poll(&mut abandoned).is_pending());
        drop(abandoned);
        drive(&r, r.file_fence(())).unwrap();
        assert_eq!(r.in_flight(), 0);
        assert_eq!(sim.read_file(Path::new("/target")).unwrap(), b"keep");
    }
}

#[cfg(test)]
pub(super) mod test_support {
    //! Bounded explicit driving for filesystem operations with arbitrary errors.
    use super::*;
    use crate::fs::fixtures::Reactor;
    use std::time::Instant;

    /// Poll one reply without implicitly advancing the backend.
    pub(crate) fn poll<T, E>(future: &mut Operation<'_, T, E>) -> Poll<Result<T, E>> {
        future
            .as_mut()
            .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
    }

    /// Drive explicit completion turns, preserving each operation's error type.
    pub(crate) fn drive<T, E>(reactor: &Reactor, mut future: Operation<'_, T, E>) -> Result<T, E> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Poll::Ready(result) = poll(&mut future) {
                return result;
            }
            assert!(Instant::now() < deadline, "reactor failed to make progress");
            reactor.poll_budgeted(8).unwrap();
            reactor.wait(Duration::from_millis(1)).unwrap();
        }
    }
}

#[cfg(test)]
mod memory_tests {
    //! Delayed consumers exercise pointer provenance without kernel access.
    use super::*;
    use crate::ring::IoBuffer;

    /// Keep cursor mutations bounded and fail oversized allocations.
    #[test]
    fn shared_allocation_preserves_cursor_and_fails_oversized() {
        let mut buffer = Buffer::new(4).unwrap();
        assert_eq!(buffer.bytes().unwrap(), &[0; 4]);
        buffer.bytes_mut().unwrap().copy_from_slice(b"data");
        buffer.advance(2).unwrap();
        assert_eq!(buffer.prefix(2).unwrap(), b"ta");
        assert_eq!(buffer.advance(3), Err(Error::Io));
        assert_eq!(buffer.remaining(), 2);
        drop(buffer);
        assert!(matches!(Buffer::new(usize::MAX), Err(Error::Overloaded)));
        assert_eq!(Buffer::new(0).unwrap().remaining(), 0);
    }
}

#[cfg(test)]
mod kernel_tests {
    //! Private Linux flag validation; host behavior lives in host_tests.rs.
    use super::*;

    /// Keep secure flags and Linux pathname bounds independent of service limits.
    #[test]
    fn flags_and_linux_path_bounds_are_not_application_limits() {
        assert_eq!(
            open_flags(libc::O_PATH),
            Ok((libc::O_PATH | libc::O_CLOEXEC, 0))
        );
        assert_eq!(
            open_flags(libc::O_PATH | libc::O_NONBLOCK),
            Err(Error::InvalidInput)
        );
        assert_eq!(
            open_flags(libc::O_PATH | libc::O_CREAT),
            Err(Error::InvalidInput)
        );
        assert_eq!(
            open_flags(libc::O_TMPFILE | libc::O_RDONLY),
            Err(Error::InvalidInput)
        );
        assert_eq!(
            open_flags(libc::O_TMPFILE | libc::O_WRONLY).unwrap().1,
            0o600
        );
        assert_eq!(open_flags(libc::O_CREAT | libc::O_WRONLY).unwrap().1, 0o600);
        assert_eq!(open_flags(libc::O_RDONLY).unwrap().1, 0);
        assert!(secure::path_name(std::ffi::OsStr::new(&"x".repeat(4095)), usize::MAX).is_ok());
        assert_eq!(
            secure::path_name(std::ffi::OsStr::new(&"x".repeat(4096)), usize::MAX),
            Err(Error::InvalidInput)
        );
    }
}
