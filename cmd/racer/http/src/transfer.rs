//! Body delivery engine: immutable backing retained through owned sends.

pub mod delivery {
    //! Immutable-body delivery.
    //! [`send_direct`] delivers page-backed bytes held by a [`DirectOwner`], which
    //! retains immutable backing, the socket-accepted cursor, and stable owning send
    //! views. The HTTP context's reactor submits owned sends. No executor or
    //! application policy is selected here.
    //!
    //! On backpressure, an owned send retains the complete `(owner, connection)`
    //! tuple through its completion fence. Later sends reconstruct unsent bytes from
    //! immutable views.
    //!
    //! Interrupted operations yield and retry. Accepted progress resets the stall
    //! clock; turns yield after 256 KiB or 32 successful calls, with 1 MiB maximum
    //! sends. [`Observer`] selects checked scopes and observes direct bytes and
    //! before/after-send boundaries without releasing owned resources.
    //!
    //! Callers validate identity, framing, and the socket, call `begin_io` before the
    //! first poll, and consume HTTP framing after success. Authorization, deadline
    //! arithmetic, telemetry, reservation release, and exchange finalization stay with
    //! the caller. This engine neither authorizes bytes nor finishes exchanges.

    use crate::connection::{ConnectionLease, Context, Result};
    use racer_io::ring::SendBuffer;
    use std::{io, task::Poll, time::Instant};

    /// Caller policy and observation at the same boundaries as the send mechanism.
    /// Callbacks may reject a send but must not release any completion-owned resource.
    pub trait Observer<C: Context> {
        /// Select and check the next send scope, using last socket progress.
        fn scope(&self, stalled_at: Instant) -> Result<C, C::Scope>;

        /// Observe bytes accepted by a direct or runtime-owned send.
        fn direct_bytes(&self, _count: usize) {}

        /// Observe every accepted byte, through a direct or owned send. Called
        /// once per cursor advance.
        fn delivered_bytes(&self, _count: usize) {}

        /// Observe the next owned send and total unaccepted bytes.
        fn before_send(&self, _count: usize, _remaining: usize) {}

        /// Check a completed owned send before advancing the accepted cursor.
        fn after_send(&self, _count: usize, _accepted: usize) -> Result<C, ()> {
            Ok(())
        }
    }

    /// Immutable bytes, their socket-accepted cursor, and stable owning views.
    pub trait DirectOwner<C: Context>: 'static {
        /// Stable backing retained through each runtime completion fence.
        type View: SendBuffer;
        /// Bytes not yet accepted by the socket.
        fn bytes(&self) -> &[u8];
        /// Advance the accepted cursor after a checked positive completion.
        fn advance(&mut self, count: usize);
        /// Own a stable range at the accepted cursor.
        fn view(&self, count: usize) -> Result<C, Self::View>;
    }

    /// Send immutable bytes directly, retaining both owners across backpressure.
    pub async fn send_direct<C, O, H>(
        reactor: &C::Reactor,
        mut owner: O,
        mut connection: ConnectionLease<C>,
        observer: &H,
    ) -> Result<C, (O, ConnectionLease<C>)>
    where
        C: Context,
        O: DirectOwner<C>,
        H: Observer<C>,
    {
        if connection.is_userspace_tls() {
            // The socket carries ciphertext; raw sends would bypass TLS.
            return Err(racer_io::Error::Unavailable.into());
        }
        let mut stalled_at = reactor.ctx().clock.now();
        let mut budget = 0;
        let mut calls = 0;
        while !owner.bytes().is_empty() {
            let scope = observer.scope(stalled_at)?;
            let count = owner.bytes().len().min(SEND_BYTES);
            // try_send uses MSG_NOSIGNAL; no process-wide SIGPIPE disposition or
            // per-chunk signal mask is required. The synchronous call borrows the
            // owner; an asynchronous send retains its view and both full owners.
            let sent = match connection.socket().try_send(&owner.bytes()[..count]) {
                Ok(sent) => sent,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    yield_once().await;
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let view = owner.view(count)?;
                    if view.send_bytes()?.len() != count {
                        return Err(racer_io::Error::Io.into());
                    }
                    observer.before_send(count, owner.bytes().len());
                    let completion = reactor
                        .send(connection.socket(), view, (owner, connection), &scope)
                        .await?;
                    (owner, connection) = completion.lease;
                    observer.after_send(count, completion.bytes)?;
                    completion.bytes
                }
                Err(_) => return Err(racer_io::Error::Io.into()),
            };
            if sent == 0 || sent > count {
                return Err(racer_io::Error::Io.into());
            }
            observer.direct_bytes(sent);
            owner.advance(sent);
            observer.delivered_bytes(sent);
            stalled_at = reactor.ctx().clock.now();
            budget += sent;
            calls += 1;
            if (budget >= TURN_BYTES || calls >= TURN_CALLS) && !owner.bytes().is_empty() {
                yield_once().await;
                budget = 0;
                calls = 0;
            }
        }
        Ok((owner, connection))
    }

    /// Maximum bytes offered to one send.
    const SEND_BYTES: usize = 1024 * 1024;

    /// Accepted bytes allowed before yielding a cooperative turn.
    const TURN_BYTES: usize = 256 * 1024;

    /// Successful calls allowed before yielding a cooperative turn.
    const TURN_CALLS: usize = 32;

    /// Give the caller's executor one cooperative scheduling opportunity.
    async fn yield_once() {
        let mut yielded = false;
        std::future::poll_fn(|cx| {
            if std::mem::replace(&mut yielded, true) {
                Poll::Ready(())
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await
    }

    /// Delivery cursor, callback, fairness, and completion-ownership regressions.
    #[cfg(test)]
    mod tests {
        use super::super::fixtures::{Failure, Key, TestScope};
        use super::*;
        use crate::Error;
        use racer_io::scoped::Reactor;
        use std::{
            cell::{Cell, RefCell},
            future::Future,
            io::Read,
            os::unix::net::UnixStream,
            rc::Rc,
            task::Waker,
            time::Duration,
        };

        /// Permissive context with reference-counted connection admission.
        struct Caller;

        impl Context for Caller {
            type Error = Failure;

            type Scope = TestScope;

            type Reactor = Rc<Reactor<TestScope>>;

            type Charge = ();

            type Slot = Rc<()>;

            type Opaque = ();

            type State = ();

            type Endpoint = Key;

            /// Admit scratch without a byte quota.
            fn charge(&self, _: usize) -> Result<Self, ()> {
                Ok(())
            }

            /// Reserve a slot whose lifetime can be observed through a weak reference.
            fn outbound_slot(&self) -> Result<Self, Rc<()>> {
                Ok(Rc::new(()))
            }

            /// Keep fixture admission open.
            fn stopped(&self) -> bool {
                false
            }
        }

        /// Immutable body owner with a socket-accepted cursor.
        struct Reader {
            bytes: Rc<Vec<u8>>,

            sent: usize,
        }

        /// Owning immutable byte range retained through a runtime send.
        struct View {
            bytes: Rc<Vec<u8>>,

            range: std::ops::Range<usize>,
        }

        // SAFETY: the immutable Rc backing is retained and cannot be mutated through this view.
        unsafe impl SendBuffer for View {
            /// Borrow the immutable send range while retaining its backing owner.
            fn send_bytes(&self) -> racer_io::Result<&[u8]> {
                Ok(&self.bytes[self.range.clone()])
            }
        }

        impl DirectOwner<Caller> for Reader {
            type View = View;
            fn bytes(&self) -> &[u8] {
                &self.bytes[self.sent..]
            }
            fn advance(&mut self, count: usize) {
                self.sent += count;
            }
            fn view(&self, count: usize) -> Result<Caller, View> {
                Ok(View {
                    bytes: self.bytes.clone(),
                    range: self.sent..self.sent + count,
                })
            }
        }

        #[test]
        fn direct_delivery_large_chunks_preserve_bytes() {
            let reactor = Rc::new(Reactor::new(16, &racer_io::Env::host()));
            let (connection, mut peer, _) = connection();
            let bytes = Rc::new(vec![91; 16 * 1024 * 1024]);
            let expected = bytes.len();
            let reader = std::thread::spawn(move || {
                let mut received = Vec::new();
                peer.read_to_end(&mut received).unwrap();
                assert_eq!(received, vec![91; expected]);
            });
            let observer = Observe::default();
            let owner = Reader { bytes, sent: 0 };
            let (owner, connection) = drive(
                &reactor,
                send_direct(&reactor, owner, connection, &observer),
            )
            .unwrap();
            assert_eq!(owner.sent, expected);
            assert_eq!(observer.delivered.get(), expected);
            let events = observer.events.borrow();
            assert!(events.iter().all(|(_, count)| *count <= SEND_BYTES));
            assert_eq!(expected.div_ceil(SEND_BYTES), 16);
            drop(connection);
            reader.join().unwrap();
        }

        #[test]
        fn direct_delivery_empty_and_rejected_scope_send_nothing() {
            for empty in [false, true] {
                let reactor = Rc::new(Reactor::new(16, &racer_io::Env::host()));
                let (connection, _peer, slot) = connection();
                let observer = Observe::default();
                observer.scope_error.set(true);
                let owner = Reader {
                    bytes: Rc::new(vec![1; usize::from(!empty)]),
                    sent: 0,
                };
                let result = drive(
                    &reactor,
                    send_direct(&reactor, owner, connection, &observer),
                );
                assert_eq!(result.is_ok(), empty);
                assert!(observer.events.borrow().is_empty());
                assert_eq!(observer.times.borrow().len(), usize::from(!empty));
                drop(result);
                assert!(slot.upgrade().is_none());
                assert_eq!(reactor.in_flight(), 0);
            }
        }

        #[test]
        fn direct_abandonment_retains_view_and_connection_until_fence() {
            let reactor = Rc::new(Reactor::new(16, &racer_io::Env::host()));
            reactor.init().unwrap();
            let (connection, _peer, slot) = connection();
            while connection.socket().try_send(&[0; 8192]).is_ok() {}
            let bytes = Rc::new(vec![7; SEND_BYTES + 1]);
            let weak = Rc::downgrade(&bytes);
            let owner = Reader { bytes, sent: 0 };
            let observer = Observe::default();
            let mut work = Box::pin(send_direct(&reactor, owner, connection, &observer));
            assert!(
                work.as_mut()
                    .poll(&mut std::task::Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            assert_eq!(*observer.events.borrow(), [("before", SEND_BYTES)]);
            assert_eq!(weak.strong_count(), 2);
            assert_eq!(reactor.in_flight(), 1);
            drop(work);
            assert!(slot.upgrade().is_some());
            assert_eq!(weak.strong_count(), 2);
            drive(&reactor, reactor.drain()).unwrap();
            assert!(weak.upgrade().is_none());
            assert!(slot.upgrade().is_none());
        }

        /// A rejected owned-send completion fails without advancing the cursor.
        #[test]
        fn direct_completion_rejection_does_not_advance() {
            let reactor = Rc::new(Reactor::new(16, &racer_io::Env::host()));
            reactor.init().unwrap();
            let (connection, mut peer, slot) = connection();
            while connection.socket().try_send(&[0; 8192]).is_ok() {}
            let observer = Observe::default();
            observer.reject.set(true);
            let owner = Reader {
                bytes: Rc::new(vec![5; 64]),
                sent: 0,
            };
            let mut work = Box::pin(send_direct(&reactor, owner, connection, &observer));
            assert!(
                work.as_mut()
                    .poll(&mut std::task::Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            assert_eq!(*observer.events.borrow(), [("before", 64)]);
            // Drain the peer only after the owned send is in flight.
            let reader = std::thread::spawn(move || {
                let mut received = Vec::new();
                let _ = peer.read_to_end(&mut received);
            });
            let result = drive(&reactor, work);
            assert!(matches!(result, Err(Failure::Http(Error::Malformed))));
            assert_eq!(*observer.events.borrow(), [("before", 64), ("after", 64)]);
            assert_eq!(observer.delivered.get(), 0);
            assert!(slot.upgrade().is_none());
            assert_eq!(reactor.in_flight(), 0);
            reader.join().unwrap();
        }

        /// Record callback order and inject scope or completion rejection.
        #[derive(Default)]
        struct Observe {
            events: RefCell<Vec<(&'static str, usize)>>,

            delivered: Cell<usize>,

            reject: Cell<bool>,

            scope_error: Cell<bool>,

            times: RefCell<Vec<Instant>>,
        }

        impl Observer<Caller> for Observe {
            /// Record the progress clock and optionally reject the next send scope.
            fn scope(&self, stalled_at: Instant) -> Result<Caller, TestScope> {
                self.times.borrow_mut().push(stalled_at);
                if self.scope_error.get() {
                    return Err(racer_io::Error::DeadlineExceeded.into());
                }
                Ok(TestScope)
            }

            /// Record bytes accepted by a direct or owned send.
            fn direct_bytes(&self, count: usize) {
                self.events.borrow_mut().push(("direct", count));
            }

            /// Total every accepted byte.
            fn delivered_bytes(&self, count: usize) {
                self.delivered.set(self.delivered.get() + count);
            }

            /// Record the owned send before its submission.
            fn before_send(&self, count: usize, _: usize) {
                self.events.borrow_mut().push(("before", count));
            }

            /// Record completion and optionally reject it before cursor advancement.
            fn after_send(&self, _: usize, count: usize) -> Result<Caller, ()> {
                self.events.borrow_mut().push(("after", count));
                if self.reject.get() {
                    return Err(Error::Malformed.into());
                }
                Ok(())
            }
        }

        /// Reserve a socket pair with bounded peer reads and observable slot lifetime.
        fn connection() -> (ConnectionLease<Caller>, UnixStream, std::rc::Weak<()>) {
            let (socket, peer) = UnixStream::pair().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let slot = Rc::new(());
            let weak = Rc::downgrade(&slot);
            (
                ConnectionLease::from_reserved(socket.into(), slot, ()).unwrap(),
                peer,
                weak,
            )
        }

        /// Poll a future and its reactor under the delivery watchdog.
        fn drive<T>(reactor: &Reactor<TestScope>, future: impl Future<Output = T>) -> T {
            let mut future = std::pin::pin!(future);
            let mut cx = std::task::Context::from_waker(Waker::noop());
            let until = Instant::now() + Duration::from_secs(2);
            loop {
                if let Poll::Ready(result) = future.as_mut().poll(&mut cx) {
                    return result;
                }
                assert!(Instant::now() < until, "delivery watchdog");
                reactor.poll_budgeted(32).unwrap();
            }
        }
    }
}

/// Transport primitives for the delivery engine fixtures.
#[cfg(test)]
mod fixtures {
    use crate::{Error, connection::Endpoint};
    use racer_io::{Scope, ring::SocketAddress};

    /// Keep HTTP and runtime failures distinct in assertions.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(super) enum Failure {
        /// An HTTP framing or syntax failure.
        Http(Error),

        /// A runtime transport or admission failure.
        Runtime(racer_io::Error),
    }

    impl From<Error> for Failure {
        /// Preserve an HTTP failure without reclassification.
        fn from(e: Error) -> Self {
            Self::Http(e)
        }
    }

    impl From<racer_io::Error> for Failure {
        /// Preserve a runtime failure without reclassification.
        fn from(e: racer_io::Error) -> Self {
            Self::Runtime(e)
        }
    }

    /// Always-live scope bounded by each engine fixture's watchdog.
    #[derive(Clone)]
    pub(super) struct TestScope;

    impl Scope for TestScope {
        type Error = Failure;

        /// Keep fixture operations live while the driver runs.
        fn check(&self) -> std::result::Result<(), Failure> {
            Ok(())
        }
    }

    /// Single endpoint key for local socket fixtures.
    #[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
    pub(super) struct Key;

    impl Endpoint<Failure> for Key {
        /// Supply a loopback address without resolving names.
        fn address(&self) -> std::result::Result<SocketAddress, Failure> {
            Ok(SocketAddress::Inet("127.0.0.1:9".parse().unwrap()))
        }
    }
}
