//! Owner-turn notifications preserve the ordinary helper completion contract.

use super::*;
use crate::telemetry::{Event::*, Failures, Metrics};
use crate::test_support::WakeCounter;
use std::time::Duration;

const PAGE_BYTES: usize = racer_wire::object::PageSize::DEFAULT.bytes();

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
    fn new(capacity: usize) -> Self {
        let clock = racer_io::SimClock::new(519);
        let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
        let keys = crate::test_support::security::keys(&env);
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let (io, port) = pair(WorkerId(0), 9, NonZeroUsize::new(capacity).unwrap());
        let client = CryptoClient::new(io);
        let engine = PageCryptoEngine::new(CryptoRuntime::new(port, env.ctx.clone()));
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
        let mut bytes = vec![0; length + TAG_LEN];
        racer_crypto::seal(
            &crate::test_support::test_vector([7; 32]),
            &descriptor.nonce.0,
            &page_aad(&descriptor).unwrap(),
            &vec![0x51; length],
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
        CryptoInput::Decrypt {
            ciphertext,
            plaintext: crate::memory::fixture_plaintext(
                &self.admission,
                Some(cache),
                &vec![0xa5; length],
            ),
        }
    }

    fn helper(&mut self, budget: usize) {
        self.engine
            .poll_budgeted(&mut Context::from_waker(Waker::noop()), budget)
            .unwrap();
    }

    fn direct_input(&self, full: bool, fault: &str) -> (CryptoInput, std::fs::File) {
        use std::{io::Write, os::fd::FromRawFd};
        let CryptoInput::Decrypt { ciphertext, .. } = self.input(PAGE_BYTES, fault) else {
            unreachable!()
        };
        let descriptor = ciphertext.envelope().clone();
        let metadata = ObjectMetadata {
            version: descriptor.page.version.clone(),
            length: PAGE_BYTES as u64,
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
                c"racer-helper-batching".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        assert!(fd >= 0);
        // SAFETY: fd is a fresh, checked descriptor owned only by this test.
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        let requested = if full { PAGE_BYTES } else { 1 };
        file.write_all(&vec![0xa5; requested.max(4096)]).unwrap();
        // SAFETY: seal the descriptor owned above, without retaining its raw fd.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) },
            0
        );
        let mapping = crate::client::direct::HostMapping::new(
            &file,
            racer_wire::object::client::Destination {
                offset: 0,
                length: requested as u64,
            },
        )
        .unwrap();
        let job = Box::new(crate::client::direct::DecryptInto {
            page,
            range: 0..requested as u64,
            mapping: Arc::new(mapping),
            destination: 0,
            stored: None,
            node: Some(0),
            numa: None,
        });
        (CryptoInput::DecryptInto(job), file)
    }
}

#[test]
fn full_page_encrypt_decrypt_batches_wake_once_and_retain_completion_owners() {
    assert_eq!(PAGE_BYTES, 16 << 20);
    let mut f = Fixture::new(2);
    let helper = Arc::new(WakeCounter::default());
    f.engine.register_driver(&Waker::from(helper.clone()));
    f.engine
        .poll_budgeted(&mut Context::from_waker(&Waker::from(helper.clone())), 1)
        .unwrap();
    drop(f.client.begin_turn());
    assert_eq!(helper.count(), 0, "empty turn needs no helper wake");
    let mut cx = Context::from_waker(Waker::noop());
    let pool = BufferPool::new(f.admission.clone());
    let mut futures = Vec::new();
    let turn = f.client.begin_turn();
    for index in 0..2 {
        let mut page = envelope().page;
        page.number.0 += index;
        let cache = &page.version.object.cache;
        let mut plaintext = pool
            .plaintext(
                f.admission
                    .reserve(Some(cache), ResourceClass::Plaintext, PAGE_BYTES)
                    .unwrap(),
                PAGE_BYTES,
            )
            .unwrap();
        plaintext.bytes_mut().unwrap().fill(index as u8 + 1);
        let ciphertext = crate::memory::fixture_encrypt_output(
            &f.admission,
            f.admission
                .reserve(Some(cache), ResourceClass::Ciphertext, PAGE_BYTES + TAG_LEN)
                .unwrap(),
        );
        let mut future = f.client.execute(
            CryptoInput::Encrypt {
                page_size: racer_wire::object::PageSize::DEFAULT,
                page,
                plaintext,
                ciphertext,
            },
            f.key(),
            &f.scope,
        );
        assert!(future.as_mut().poll(&mut cx).is_pending());
        futures.push(future);
    }
    assert_eq!(helper.count(), 0);
    assert_eq!(f.metrics.count(CryptoEncryptStarted), 0);
    drop(turn);
    assert_eq!(helper.count(), 1, "one helper wake per owner turn");
    f.engine.poll_budgeted(&mut cx, 3).unwrap();
    assert_eq!(f.client.outstanding(), 2);
    assert_eq!(
        f.metrics.count(CryptoEncryptStarted),
        0,
        "reap observes execution"
    );
    f.client.poll_budgeted(2).unwrap();
    let mut ciphers = Vec::new();
    for (index, future) in futures.iter_mut().enumerate() {
        let Poll::Ready(Ok(CryptoOutput::Encrypted(clear, cipher))) = future.as_mut().poll(&mut cx)
        else {
            panic!("encrypted full page")
        };
        assert_eq!(clear.bytes().len(), PAGE_BYTES);
        assert!(clear.bytes().iter().all(|byte| *byte == index as u8 + 1));
        assert_eq!(cipher.bytes().len(), PAGE_BYTES + TAG_LEN);
        ciphers.push(cipher);
    }
    drop(futures);
    assert_eq!(f.client.outstanding(), 0);
    assert_eq!(f.admission.used(ResourceClass::Plaintext), 0);
    assert_eq!(f.metrics.count(CryptoEncryptSuccess), 2);

    let helper_waker = Waker::from(helper.clone());
    f.engine.register_driver(&helper_waker);
    f.engine
        .poll_budgeted(&mut Context::from_waker(&helper_waker), 1)
        .unwrap();
    let wakes = helper.count();
    let pointers: Vec<_> = ciphers
        .iter()
        .map(|cipher| cipher.bytes().as_ptr())
        .collect();
    let turn = f.client.begin_turn();
    let mut futures = Vec::new();
    for ciphertext in ciphers {
        let plaintext = crate::memory::fixture_plaintext(
            &f.admission,
            Some(&ciphertext.envelope().page.version.object.cache),
            &vec![0xa5; PAGE_BYTES],
        );
        let mut future = f.client.execute(
            CryptoInput::Decrypt {
                ciphertext,
                plaintext,
            },
            f.key(),
            &f.scope,
        );
        assert!(future.as_mut().poll(&mut cx).is_pending());
        futures.push(future);
    }
    assert_eq!(helper.count(), wakes, "no per-page helper wakes");
    drop(turn);
    assert_eq!(helper.count(), wakes + 1, "one helper wake per owner turn");
    f.engine.poll_budgeted(&mut cx, 3).unwrap();
    f.client.poll_budgeted(0).unwrap();
    assert_eq!(f.metrics.count(CryptoDecryptStarted), 0);
    f.client.poll_budgeted(2).unwrap();
    assert_eq!(
        f.client.outstanding(),
        2,
        "unconsumed results retain credits"
    );
    for (index, future) in futures.iter_mut().enumerate() {
        let Poll::Ready(Ok(CryptoOutput::Decrypted(clear, cipher))) = future.as_mut().poll(&mut cx)
        else {
            panic!("decrypted full page")
        };
        assert_eq!(clear.bytes().len(), PAGE_BYTES);
        assert!(clear.bytes().iter().all(|byte| *byte == index as u8 + 1));
        assert_eq!(cipher.bytes().as_ptr(), pointers[index]);
    }
    drop(futures);
    assert_eq!(f.metrics.count(CryptoDecryptSuccess), 2);
    assert_eq!(f.metrics.count(CryptoDecryptBytes), 2 * PAGE_BYTES as u64);
    assert_eq!(f.client.outstanding(), 0);
    assert_eq!(f.admission.used(ResourceClass::Plaintext), 0);
    assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
}

#[test]
fn helper_failures_and_abandoned_results_keep_integrity_telemetry() {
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
            drop(turn);
            f.engine.poll_budgeted(&mut cx, 1).unwrap();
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

#[test]
fn helper_failed_input_retains_exact_storage_key_identity_and_wipes_plaintext() {
    let mut f = Fixture::new(1);
    let mut cx = Context::from_waker(Waker::noop());
    let input = f.input(PAGE_BYTES, "aead");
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
    assert!(
        f.client
            .port
            .try_submit(permit.job(input, f.key(), f.scope.clone()))
            .is_ok()
    );
    f.helper(1);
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
    assert!(plaintext.iter().all(|byte| *byte == 0));
    assert_eq!(f.client.outstanding(), 1);
    drop(completion);
    assert_eq!(f.client.outstanding(), 0);
}

#[test]
fn full_page_batch_cancellation_and_drain_keep_accepted_owners() {
    for late in [false, true] {
        let mut f = Fixture::new(2);
        let mut cx = Context::from_waker(Waker::noop());
        let turn = f.client.begin_turn();
        let mut retained = f
            .client
            .execute(f.input(PAGE_BYTES, "ok"), f.key(), &f.scope);
        let mut abandoned = f
            .client
            .execute(f.input(PAGE_BYTES, "ok"), f.key(), &f.scope);
        assert!(retained.as_mut().poll(&mut cx).is_pending());
        assert!(abandoned.as_mut().poll(&mut cx).is_pending());
        drop(abandoned);
        drop(turn);
        if late {
            f.engine.poll_budgeted(&mut cx, 2).unwrap();
        }
        f.scope.cancel().unwrap();
        f.client.close_submissions().unwrap();
        let drain_scope =
            RequestScope::on(&f.env.ctx.clock, RequestId([8; 16]), f.scope.deadline.0).unwrap();
        drain_scope.cancel().unwrap();
        let mut drain = f.client.drain(&drain_scope);
        assert_eq!(
            f.client.outstanding(),
            2,
            "cancellation alone releases no accepted owner"
        );
        if late {
            assert!(matches!(drain.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
        } else {
            assert!(drain.as_mut().poll(&mut cx).is_pending());
            assert_eq!(f.client.outstanding(), 2);
        }
        f.engine.poll_budgeted(&mut cx, 3).unwrap();
        assert!(f.engine.is_drained());
        if !late {
            assert!(matches!(drain.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
        }
        assert!(matches!(
            retained.as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::Canceled))
        ));
        assert_eq!(f.client.outstanding(), 0);
        assert_eq!(f.metrics.count(CryptoDecryptStarted), 2);
        assert_eq!(
            f.metrics.count(CryptoDecryptSuccess),
            if late { 2 } else { 0 }
        );
        assert_eq!(
            f.metrics.count(CryptoDecryptFailure),
            if late { 0 } else { 2 }
        );
        assert_eq!(f.admission.used(ResourceClass::Plaintext), 0);
        assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
    }
}

#[test]
fn turn_drop_and_unwind_release_helper_wake_and_worker_loss_fences_owners() {
    for unwind in [false, true] {
        let f = Fixture::new(1);
        let count = Arc::new(WakeCounter::default());
        f.engine.register_driver(&Waker::from(count.clone()));
        let mut cx = Context::from_waker(Waker::noop());
        let mut future = f
            .client
            .execute(f.input(PAGE_BYTES, "ok"), f.key(), &f.scope);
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
        assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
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
    share.wake_idle(Some(0));
    assert_eq!(counts.each_ref().map(|count| count.count()), [0, 0, 0, 1]);
    share.set_idle(3, &wakers[3]);
    share.wake_idle(Some(0));
    assert_eq!(counts.each_ref().map(|count| count.count()), [0, 0, 0, 2]);
    share.wake_idle(Some(0));
    assert_eq!(counts.each_ref().map(|count| count.count()), [0, 0, 1, 2]);
    share.wake_idle(Some(0));
    share.wake_idle(Some(0));
    assert_eq!(
        counts.each_ref().map(|count| count.count()),
        [0, 1, 1, 2],
        "never wake the submitting lane or broadcast"
    );
}

#[test]
fn noop_poll_does_not_hide_idle_helper_from_registered_driver() {
    let mut f = Fixture::new(1);
    let driver = Arc::new(WakeCounter::default());
    f.engine.register_driver(&Waker::from(driver.clone()));
    f.engine
        .poll_budgeted(&mut Context::from_waker(Waker::noop()), 1)
        .unwrap();
    assert_eq!(driver.count(), 0, "an empty poll leaves the driver asleep");
    let mut cx = Context::from_waker(Waker::noop());
    let turn = f.client.begin_turn();
    let mut future = f.client.execute(f.input(5, "ok"), f.key(), &f.scope);
    assert!(future.as_mut().poll(&mut cx).is_pending());
    assert_eq!(driver.count(), 0, "batching defers the wake to turn end");
    drop(turn);
    assert_eq!(
        driver.count(),
        1,
        "one submission wakes the registered driver"
    );
    f.engine.poll_budgeted(&mut cx, 1).unwrap();
    f.client.poll_budgeted(1).unwrap();
    assert!(matches!(
        future.as_mut().poll(&mut cx),
        Poll::Ready(Ok(CryptoOutput::Decrypted(..)))
    ));
    assert_eq!(f.client.outstanding(), 0);
}

#[test]
fn helper_direct_full_and_partial_ranges_keep_integrity_and_cancellation_semantics() {
    use std::os::unix::fs::FileExt;
    for full in [false, true] {
        for fault in ["ok", "aead", "cancel"] {
            let mut f = Fixture::new(1);
            let (input, file) = f.direct_input(full, fault);
            let length = if full { PAGE_BYTES } else { 1 };
            let mut cx = Context::from_waker(Waker::noop());
            let turn = f.client.begin_turn();
            let mut future = f.client.execute_inner(input, None, &f.scope, None);
            assert!(future.as_mut().poll(&mut cx).is_pending());
            if fault == "cancel" {
                f.scope.cancel().unwrap();
            }
            drop(turn);
            f.engine.poll_budgeted(&mut cx, 1).unwrap();
            f.client.poll_budgeted(1).unwrap();
            match future.as_mut().poll(&mut cx) {
                Poll::Ready(Err(Error::CorruptRecord)) => assert_eq!(fault, "aead"),
                Poll::Ready(Err(Error::Canceled)) => assert_eq!(fault, "cancel"),
                Poll::Ready(Ok(CryptoOutput::DecryptedInto(job))) => {
                    assert_eq!(fault, "ok");
                    assert_eq!(job.len(), length as u64);
                    assert_eq!(job.node, Some(0));
                }
                _ => panic!("direct result: {fault}, full={full}"),
            }
            let expected = match fault {
                "ok" => 0x51,
                "aead" if full => 0,
                _ => 0xa5,
            };
            let mut bytes = vec![0; length];
            file.read_exact_at(&mut bytes, 0).unwrap();
            assert!(
                bytes.iter().all(|byte| *byte == expected),
                "{fault}, full={full}"
            );
            assert_eq!(
                f.metrics.count(CryptoDecryptAeadRejected),
                u64::from(fault == "aead")
            );
            assert_eq!(f.client.outstanding(), 0);
        }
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
fn helper_completion_callback_preserves_latest_reentrant_submission_wake() {
    let mut f = Fixture::new(2);
    let (first_input, first_key) = (f.input(PAGE_BYTES, "ok"), f.key());
    let (next_input, next_key, next_scope) = (f.input(PAGE_BYTES, "ok"), f.key(), f.scope.clone());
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
    let first_id = client.notify.get().unwrap();
    // An already running helper can claim a quietly published job before the
    // owner turn ends. Its completion callback submits another full page.
    f.engine.poll_budgeted(&mut cx, 1).unwrap();
    assert!(client.notify.get().unwrap() > first_id);
    assert_eq!(client.outstanding(), 2);
    assert_eq!(helper.count(), 0);
    drop(turn);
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
    assert_eq!(f.metrics.count(CryptoDecryptSuccess), 2);
    assert_eq!(client.outstanding(), 0);
}
