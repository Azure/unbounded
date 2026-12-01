//! Owner-turn dispatch preserves the exact offload completion contract.

use super::*;
use crate::telemetry::{Event::*, Failures, Metrics};
use crate::test_support::WakeCounter;
use std::time::Duration;

struct Fixture {
    env: racer_io::Env,
    clock: racer_io::SimClock,
    client: CryptoClient,
    engine: PageCryptoEngine,
    admission: Rc<flow_control::Quotas<AdmissionPolicy>>,
    keys: Keyring,
    metrics: Metrics,
    failures: Failures,
    scope: RequestScope,
}

impl Fixture {
    fn direct_input(
        &self,
        length: usize,
        node: Option<u16>,
        corrupt: bool,
        full: bool,
    ) -> (CryptoInput, std::fs::File) {
        use std::io::Write;
        use std::os::fd::FromRawFd;
        let CryptoInput::Decrypt { ciphertext, .. } =
            self.input(length, if corrupt { "aead" } else { "ok" })
        else {
            unreachable!()
        };
        let descriptor = ciphertext.envelope().clone();
        let metadata = ObjectMetadata {
            version: descriptor.page.version.clone(),
            length: length as u64,
            content_type: None,
            expires_at: ExpiresAt::from_system_time(self.env.ctx.clock.wall_now()).unwrap(),
        };
        let page = Box::new(crate::read::sealed::SealedPage {
            metadata: metadata.clone(),
            aad: page_aad(&descriptor).unwrap(),
            key: racer_crypto::xaes_derive(
                &crate::test_support::test_vector([7; 32]),
                &descriptor.nonce.0,
            ),
            envelope: descriptor,
            source: crate::read::sealed::SealedSource::Host(crate::memory::UnverifiedPage {
                copy: crate::memory::CiphertextCopy {
                    metadata,
                    ciphertext,
                },
                disk_token: None,
            }),
            fused_store: None,
        });
        // SAFETY: this test owns the fresh descriptor and seals it before mapping.
        let fd = unsafe {
            libc::memfd_create(
                c"racer-inline".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        assert!(fd >= 0);
        // SAFETY: fd is a fresh, checked descriptor owned only by this test.
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        file.write_all(&[0xa5; 4096]).unwrap();
        // SAFETY: seal the descriptor owned above, without retaining its raw fd.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) },
            0
        );
        let requested = if full { length as u64 } else { 1 };
        let mapping = crate::client::direct::HostMapping::new(
            &file,
            racer_wire::object::client::Destination {
                offset: 0,
                length: requested,
            },
        )
        .unwrap();
        let job = Box::new(crate::client::direct::DecryptInto {
            page,
            range: 0..requested,
            mapping: Arc::new(mapping),
            destination: 0,
            stored: None,
            node,
            numa: None,
        });
        (CryptoInput::DecryptInto(job), file)
    }

    fn new(capacity: usize) -> Self {
        let clock = racer_io::SimClock::new(519);
        let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
        let keys = crate::test_support::security::keys(&env);
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let (io, port) = pair(WorkerId(0), 9, NonZeroUsize::new(capacity).unwrap());
        let client = CryptoClient::new(io);
        let engine = PageCryptoEngine::new(CryptoRuntime {
            port,
            ctx: env.ctx.clone(),
        });
        let metrics = Metrics::default();
        let failures = Failures::with_clock(env.ctx.clock.clone());
        client.set_metrics(metrics.clone());
        client.set_failure_observer(failures.observer(WorkerId(0)));
        let scope = RequestScope::on(
            &env.ctx.clock,
            RequestId([9; 16]),
            env.ctx.now() + Duration::from_secs(5),
        )
        .unwrap();
        Self {
            env,
            clock,
            client,
            engine,
            admission,
            keys,
            metrics,
            failures,
            scope,
        }
    }

    fn key(&self) -> KeyLease {
        self.keys
            .active(&envelope().page.version.object.cache, KeyPurpose::Page)
            .unwrap()
    }

    fn input(&self, length: usize, fault: &str) -> CryptoInput {
        let mut descriptor = envelope();
        descriptor.plaintext_length = length as u32;
        descriptor.ciphertext_length = (length + TAG_LEN) as u32;
        let clear = vec![0x51; length];
        let mut bytes = vec![0; length + TAG_LEN];
        racer_crypto::seal(
            &crate::test_support::test_vector([7; 32]),
            &descriptor.nonce.0,
            &page_aad(&descriptor).unwrap(),
            &clear,
            &mut bytes,
        )
        .unwrap();
        match fault {
            "aead" => bytes[0] ^= 1,
            "missing" => descriptor.key_id = KeyId([99; 16]),
            _ => {}
        }
        let cache = &descriptor.page.version.object.cache;
        let mut ciphertext = BufferPool::new(self.admission.clone())
            .ciphertext(
                self.admission
                    .reserve(Some(cache), ResourceClass::Ciphertext, bytes.len())
                    .unwrap(),
                descriptor.clone(),
                bytes,
            )
            .unwrap();
        if fault == "structural" {
            Arc::get_mut(&mut ciphertext.inner)
                .unwrap()
                .envelope
                .ciphertext_length += 1;
        }
        let plaintext =
            crate::memory::fixture_plaintext(&self.admission, Some(cache), &vec![0xa5; length]);
        CryptoInput::Decrypt {
            ciphertext,
            plaintext,
        }
    }

    fn helper(&mut self, budget: usize) {
        self.engine
            .poll_budgeted(&mut Context::from_waker(Waker::noop()), budget)
            .unwrap();
    }
}

#[test]
fn idle_decrypt_keeps_quota_key_identity_and_reap_fence_without_helper_wake() {
    let f = Fixture::new(1);
    let count = Arc::new(WakeCounter::default());
    f.engine.register_driver(&Waker::from(count.clone()));
    let mut cx = Context::from_waker(Waker::noop());
    let input = f.input(5, "ok");
    let CryptoInput::Decrypt { ciphertext, .. } = &input else {
        unreachable!()
    };
    let original = ciphertext.bytes().as_ptr();
    let turn = f.client.begin_turn();
    let mut future = f.client.execute(input, f.key(), &f.scope);
    assert!(future.as_mut().poll(&mut cx).is_pending());
    assert_eq!(
        count.count(),
        0,
        "notification waits for the owner decision"
    );
    turn.finish(true, &f.env.ctx).unwrap();
    assert_eq!(count.count(), 0, "inline completion needs no helper turn");
    assert_eq!(
        f.metrics.count(CryptoDecryptInline),
        0,
        "observe only at reap"
    );
    assert!(future.as_mut().poll(&mut cx).is_pending());
    assert_eq!(f.client.outstanding(), 1);
    assert_ne!(f.admission.used(ResourceClass::Plaintext), 0);
    f.client.poll_budgeted(0).unwrap();
    assert_eq!(f.metrics.count(CryptoDecryptStarted), 0);
    f.client.poll_budgeted(1).unwrap();
    assert_eq!(f.metrics.count(CryptoDecryptInline), 1);
    assert_eq!(f.metrics.count(CryptoDecryptOffloaded), 0);
    assert_eq!(
        f.client.outstanding(),
        1,
        "unconsumed completion owns the credit"
    );
    let Poll::Ready(Ok(CryptoOutput::Decrypted(clear, cipher))) = future.as_mut().poll(&mut cx)
    else {
        panic!("decrypted")
    };
    assert_eq!(clear.bytes(), &[0x51; 5]);
    assert_eq!(cipher.bytes().as_ptr(), original);
    assert_eq!(f.client.outstanding(), 0);
    assert_ne!(
        f.admission.used(ResourceClass::Plaintext),
        0,
        "output owns quota"
    );
    drop((clear, cipher, future));
    assert_eq!(f.admission.used(ResourceClass::Plaintext), 0);
    assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
    f.client.poll_budgeted(4).unwrap();
    assert_eq!(f.metrics.count(CryptoDecryptStarted), 1);
}

#[test]
fn owner_backlog_large_page_and_multiple_accepted_jobs_stay_offloaded() {
    for mode in ["busy", "large", "backlog"] {
        let mut f = Fixture::new(2);
        let count = Arc::new(WakeCounter::default());
        f.engine.register_driver(&Waker::from(count.clone()));
        let mut cx = Context::from_waker(Waker::noop());
        let length = if mode == "large" {
            INLINE_DECRYPT_BYTES as usize + 1
        } else {
            5
        };
        let turn = f.client.begin_turn();
        let mut first = f.client.execute(f.input(length, "ok"), f.key(), &f.scope);
        assert!(first.as_mut().poll(&mut cx).is_pending());
        let mut second =
            (mode == "backlog").then(|| f.client.execute(f.input(5, "ok"), f.key(), &f.scope));
        if let Some(second) = &mut second {
            assert!(second.as_mut().poll(&mut cx).is_pending());
        }
        turn.finish(mode != "busy", &f.env.ctx).unwrap();
        assert_eq!(
            count.count(),
            1,
            "one notification for the owner turn: {mode}"
        );
        assert_eq!(f.metrics.count(CryptoDecryptStarted), 0);
        drop((first, second));
        f.helper(4);
        f.client.poll_budgeted(4).unwrap();
        assert_eq!(f.metrics.count(CryptoDecryptInline), 0, "{mode}");
        assert_eq!(
            f.metrics.count(CryptoDecryptOffloaded),
            if mode == "backlog" { 2 } else { 1 }
        );
        assert_eq!(f.client.outstanding(), 0);
    }
}

#[test]
fn inline_failures_and_abandoned_results_keep_existing_integrity_telemetry() {
    for inline in [false, true] {
        for fault in ["aead", "structural", "missing", "cancel", "deadline"] {
            for abandon in [false, true] {
                let mut f = Fixture::new(1);
                let mut cx = Context::from_waker(Waker::noop());
                let turn = f.client.begin_turn();
                let mut future = Some(f.client.execute(f.input(5, fault), f.key(), &f.scope));
                assert!(future.as_mut().unwrap().as_mut().poll(&mut cx).is_pending());
                let expected = match fault {
                    "cancel" => {
                        f.scope.cancel().unwrap();
                        Error::Canceled
                    }
                    "deadline" => {
                        f.clock.advance(Duration::from_secs(5));
                        Error::DeadlineExceeded
                    }
                    "missing" => Error::MissingKey,
                    _ => Error::CorruptRecord,
                };
                if abandon {
                    drop(future.take());
                }
                turn.finish(inline, &f.env.ctx).unwrap();
                if !inline {
                    f.engine.poll_budgeted(&mut cx, 1).unwrap();
                }
                assert_eq!(
                    f.client.outstanding(),
                    1,
                    "accepted owners survive until reap"
                );
                f.client.poll_budgeted(1).unwrap();
                if let Some(mut future) = future {
                    assert!(
                        matches!(future.as_mut().poll(&mut cx), Poll::Ready(Err(error)) if error == expected),
                        "{fault}"
                    );
                }
                assert_eq!(f.client.outstanding(), 0);
                assert_eq!(f.admission.used(ResourceClass::Plaintext), 0);
                assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
                assert_eq!(f.metrics.count(CryptoDecryptStarted), 1);
                assert_eq!(f.metrics.count(CryptoDecryptFailure), 1);
                assert_eq!(f.metrics.count(CryptoDecryptInline), u64::from(inline));
                assert_eq!(f.metrics.count(CryptoDecryptOffloaded), u64::from(!inline));
                assert_eq!(
                    f.metrics.count(CryptoDecryptAeadRejected),
                    u64::from(fault == "aead")
                );
                assert_eq!(
                    f.metrics.count(
                        crate::telemetry::DecryptReason::new(
                            expected,
                            (fault == "aead").then_some(IntegrityRejection::Aead)
                        )
                        .event()
                    ),
                    1
                );
                let mut text = String::new();
                f.failures.write_decrypt(&mut text).unwrap();
                assert!(text.contains("total=1 retained=1"), "{text}");
                text.clear();
                f.failures.write_aead(&mut text).unwrap();
                assert!(
                    text.contains(if fault == "aead" {
                        "total=1 retained=1"
                    } else {
                        "total=0 retained=0"
                    }),
                    "{text}"
                );
                f.client.poll_budgeted(1).unwrap();
                assert_eq!(f.metrics.count(CryptoDecryptFailure), 1);
            }
        }
    }
}

#[test]
fn inline_failed_input_retains_exact_storage_and_wipes_partial_plaintext() {
    let f = Fixture::new(1);
    let mut cx = Context::from_waker(Waker::noop());
    let input = f.input(5, "aead");
    let CryptoInput::Decrypt {
        ciphertext,
        plaintext,
    } = &input
    else {
        unreachable!()
    };
    let (cipher, plain) = (ciphertext.bytes().as_ptr(), plaintext.as_ptr());
    let original = ciphertext.bytes().to_vec();
    let Poll::Ready(Ok(permit)) = f.client.port.poll_reserve(
        &mut cx,
        CryptoId {
            worker: WorkerId(0),
            generation: 9,
            sequence: 99,
        },
    ) else {
        panic!("permit")
    };
    let turn = f.client.begin_turn();
    assert!(
        f.client
            .port
            .try_submit(permit.job(input, f.key(), f.scope.clone()))
            .is_ok()
    );
    f.client.notify.set(Some(CryptoId {
        worker: WorkerId(0),
        generation: 9,
        sequence: 99,
    }));
    turn.finish(true, &f.env.ctx).unwrap();
    let Poll::Ready(Ok(Some(completion))) = f.client.port.poll_completion(&mut cx) else {
        panic!("completion")
    };
    assert_eq!(completion.id().sequence, 99);
    assert_eq!(completion._key.as_ref().unwrap().id(), f.key().id());
    let CryptoOutcome::Failed {
        input: CryptoInput::Decrypt {
            ciphertext,
            plaintext,
        },
        error,
    } = &completion.outcome
    else {
        panic!("original input")
    };
    assert_eq!(*error, Error::CorruptRecord);
    assert_eq!(ciphertext.bytes().as_ptr(), cipher);
    assert_eq!(ciphertext.bytes(), original);
    assert_eq!(plaintext.as_ptr(), plain);
    assert_eq!(&plaintext[..], &[0; 5]);
    assert_eq!(f.client.outstanding(), 1);
    drop(completion);
    assert_eq!(f.client.outstanding(), 0);
}

#[test]
fn accepted_inline_completion_still_obeys_late_cancellation_and_drain() {
    for abandon in [false, true] {
        let f = Fixture::new(1);
        let mut cx = Context::from_waker(Waker::noop());
        let turn = f.client.begin_turn();
        let mut future = Some(f.client.execute(f.input(5, "ok"), f.key(), &f.scope));
        assert!(future.as_mut().unwrap().as_mut().poll(&mut cx).is_pending());
        turn.finish(true, &f.env.ctx).unwrap();
        f.scope.cancel().unwrap();
        if abandon {
            drop(future.take());
        }
        let drain_scope =
            RequestScope::on(&f.env.ctx.clock, RequestId([8; 16]), f.scope.deadline.0).unwrap();
        drain_scope.cancel().unwrap();
        let mut drain = f.client.drain(&drain_scope);
        assert!(matches!(drain.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
        if let Some(mut future) = future {
            assert!(matches!(
                future.as_mut().poll(&mut cx),
                Poll::Ready(Err(Error::Canceled))
            ));
        }
        assert_eq!(f.client.outstanding(), 0);
        assert_eq!(
            f.metrics.count(CryptoDecryptSuccess),
            1,
            "execution succeeded before delivery cancellation"
        );
        assert_eq!(f.metrics.count(CryptoDecryptInline), 1);
    }
}

#[test]
fn turn_drop_and_unwind_release_helper_wake_and_worker_loss_fences_owners() {
    for unwind in [false, true] {
        let f = Fixture::new(1);
        let count = Arc::new(WakeCounter::default());
        f.engine.register_driver(&Waker::from(count.clone()));
        let mut cx = Context::from_waker(Waker::noop());
        let mut future = f.client.execute(f.input(5, "ok"), f.key(), &f.scope);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _turn = f.client.begin_turn();
            assert!(future.as_mut().poll(&mut cx).is_pending());
            assert_eq!(count.count(), 0);
            if unwind {
                panic!("service failure");
            }
        }));
        assert_eq!(result.is_err(), unwind);
        assert!(!f.client.batching.get());
        assert_eq!(count.count(), 1);
        drop(f.engine);
        f.client.poll_budgeted(1).unwrap();
        assert!(matches!(
            future.as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::Unavailable))
        ));
        assert_eq!(f.client.outstanding(), 0);
        assert_eq!(
            f.metrics.count(CryptoDecryptStarted),
            0,
            "worker loss is not execution"
        );
        assert_eq!(f.admission.used(ResourceClass::Plaintext), 0);
    }
}

#[test]
fn helper_claim_or_contended_lane_never_blocks_io_or_executes_twice() {
    for mode in ["claimed", "contended"] {
        let mut f = Fixture::new(1);
        let mut cx = Context::from_waker(Waker::noop());
        let turn = f.client.begin_turn();
        let mut future = f.client.execute(f.input(5, "ok"), f.key(), &f.scope);
        assert!(future.as_mut().poll(&mut cx).is_pending());
        if mode == "claimed" {
            // A running helper may take a quietly published job before I/O
            // decides. Its completion remains the sole owner of the permit.
            f.engine.poll_budgeted(&mut cx, 1).unwrap();
            turn.finish(true, &f.env.ctx).unwrap();
        } else {
            let (share, lane) = f.client.port.inline.get().unwrap();
            let lock = share.slot(*lane);
            turn.finish(true, &f.env.ctx).unwrap();
            drop(lock);
            f.engine.poll_budgeted(&mut cx, 1).unwrap();
        }
        f.client.poll_budgeted(1).unwrap();
        assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
        f.engine.poll_budgeted(&mut cx, 1).unwrap();
        f.client.poll_budgeted(1).unwrap();
        assert_eq!(f.metrics.count(CryptoDecryptStarted), 1, "{mode}");
        assert_eq!(f.metrics.count(CryptoDecryptInline), 0);
        assert_eq!(f.metrics.count(CryptoDecryptOffloaded), 1);
        assert_eq!(f.client.outstanding(), 0);
    }
}

#[test]
fn nondecrypt_jobs_and_large_front_jobs_remain_drainable_by_helpers() {
    for mode in ["tag", "large"] {
        let mut f = Fixture::new(1);
        let mut cx = Context::from_waker(Waker::noop());
        let input = f.input(
            if mode == "large" {
                INLINE_DECRYPT_BYTES as usize + 1
            } else {
                5
            },
            "ok",
        );
        let input = if mode == "tag" {
            let CryptoInput::Decrypt { ciphertext, .. } = input else {
                unreachable!()
            };
            CryptoInput::VerifyTag { ciphertext }
        } else {
            input
        };
        let turn = f.client.begin_turn();
        let mut future = f.client.execute(input, f.key(), &f.scope);
        assert!(future.as_mut().poll(&mut cx).is_pending());
        turn.finish(true, &f.env.ctx).unwrap();
        f.client.close_submissions().unwrap();
        f.engine.poll_budgeted(&mut cx, 2).unwrap();
        assert!(
            f.engine.is_drained(),
            "front job must not be hidden from closure"
        );
        f.client.poll_budgeted(1).unwrap();
        assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
        assert!(matches!(
            f.client.drain(&f.scope).as_mut().poll(&mut cx),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(f.client.outstanding(), 0);
        assert_eq!(f.metrics.count(CryptoDecryptInline), 0);
        assert_eq!(
            f.metrics.count(CryptoDecryptOffloaded),
            u64::from(mode == "large")
        );
    }
}

#[test]
fn idle_helpers_reuse_recent_helper_and_expand_only_one_wake_at_a_time() {
    let share = CryptoShare::new(4);
    let counts = std::array::from_fn::<_, 4, _>(|_| Arc::new(WakeCounter::default()));
    let wakers = counts.each_ref().map(|count| Waker::from(count.clone()));
    for (lane, waker) in wakers.iter().enumerate() {
        share.set_idle(lane, waker);
    }
    share.wake_idle(0);
    assert_eq!(counts.each_ref().map(|count| count.count()), [0, 0, 0, 1]);
    share.set_idle(3, &wakers[3]);
    share.wake_idle(0);
    assert_eq!(counts.each_ref().map(|count| count.count()), [0, 0, 0, 2]);
    share.wake_idle(0);
    assert_eq!(counts.each_ref().map(|count| count.count()), [0, 0, 1, 2]);
    share.wake_idle(0);
    share.wake_idle(0);
    assert_eq!(
        counts.each_ref().map(|count| count.count()),
        [0, 1, 1, 2],
        "never wake the submitting lane or broadcast"
    );
}

#[test]
fn direct_ranges_bound_the_whole_authenticated_page_and_keep_numa_and_failure_semantics() {
    use std::os::unix::fs::FileExt;
    for mode in [
        "small",
        "large_partial",
        "numa",
        "aead_partial",
        "aead_full",
        "cancel",
    ] {
        let mut f = Fixture::new(1);
        let length = if mode == "large_partial" {
            INLINE_DECRYPT_BYTES as usize + 1
        } else {
            5
        };
        let (input, file) = f.direct_input(
            length,
            (mode == "numa").then_some(0),
            mode.starts_with("aead"),
            mode == "aead_full",
        );
        let mut cx = Context::from_waker(Waker::noop());
        let turn = f.client.begin_turn();
        let mut future = f.client.execute_inner(input, None, &f.scope, None);
        assert!(future.as_mut().poll(&mut cx).is_pending());
        if mode == "cancel" {
            f.scope.cancel().unwrap();
        }
        turn.finish(true, &f.env.ctx).unwrap();
        let inline = !matches!(mode, "large_partial" | "numa");
        if !inline {
            f.engine.poll_budgeted(&mut cx, 1).unwrap();
        }
        f.client.poll_budgeted(1).unwrap();
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(Err(Error::CorruptRecord)) => assert!(mode.starts_with("aead")),
            Poll::Ready(Err(Error::Canceled)) => assert_eq!(mode, "cancel"),
            Poll::Ready(Ok(CryptoOutput::DecryptedInto(job))) => {
                assert!(matches!(mode, "small" | "large_partial" | "numa"));
                assert_eq!(job.len(), 1);
            }
            _ => panic!("direct result: {mode}"),
        }
        let mut byte = [0; 1];
        file.read_exact_at(&mut byte, 0).unwrap();
        assert_eq!(
            byte[0],
            match mode {
                "aead_full" => 0,
                "aead_partial" | "cancel" => 0xa5,
                _ => 0x51,
            },
            "{mode}"
        );
        assert_eq!(f.metrics.count(CryptoDecryptInline), u64::from(inline));
        assert_eq!(f.metrics.count(CryptoDecryptOffloaded), u64::from(!inline));
        assert_eq!(
            f.metrics.count(CryptoDecryptAeadRejected),
            u64::from(mode.starts_with("aead"))
        );
        assert_eq!(f.client.outstanding(), 0);
    }
}

thread_local! {
    static COMPLETION_WAKE: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
}

struct CompletionWake;
impl std::task::Wake for CompletionWake {
    fn wake(self: Arc<Self>) {
        // Take the hook before calling it: the submitted child may wake again.
        let hook = COMPLETION_WAKE.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }
}

#[test]
fn inline_completion_callback_cannot_erase_a_reentrant_submission_wake() {
    let mut f = Fixture::new(2);
    let (first_input, first_key) = (f.input(5, "ok"), f.key());
    let (next_input, next_key, next_scope) = (f.input(5, "ok"), f.key(), f.scope.clone());
    let client = Rc::new(f.client);
    let helper = Arc::new(WakeCounter::default());
    f.engine.register_driver(&Waker::from(helper.clone()));
    let next_client = client.clone();
    let next: Operation<'static, ()> = Box::pin(async move {
        next_client
            .execute(next_input, next_key, &next_scope)
            .await
            .map(|_| ())
    });
    let next = Rc::new(RefCell::new(next));
    let callback_next = next.clone();
    COMPLETION_WAKE.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            assert!(
                callback_next
                    .borrow_mut()
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
        }))
    });
    client.register_driver(&Waker::from(Arc::new(CompletionWake)));
    let mut cx = Context::from_waker(Waker::noop());
    let turn = client.begin_turn();
    let mut first = client.execute(first_input, first_key, &f.scope);
    assert!(first.as_mut().poll(&mut cx).is_pending());
    assert_eq!(client.outstanding(), 1);
    turn.finish(true, &f.env.ctx).unwrap();
    assert_eq!(
        client.outstanding(),
        2,
        "completion callback submitted a child"
    );
    assert_eq!(
        helper.count(),
        1,
        "the reentrant job still needs a helper wake"
    );
    f.engine.poll_budgeted(&mut cx, 1).unwrap();
    client.poll_budgeted(2).unwrap();
    assert!(matches!(first.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    assert!(matches!(
        next.borrow_mut().as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(f.metrics.count(CryptoDecryptInline), 1);
    assert_eq!(f.metrics.count(CryptoDecryptOffloaded), 1);
    assert_eq!(client.outstanding(), 0);
}
