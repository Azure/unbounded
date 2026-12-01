//! Whole service turns flush helper notifications on success, error, and unwind.

use super::super::*;
use crate::security::{CryptoInput, CryptoOutput, CryptoRuntime, PageCryptoEngine};
use crate::telemetry::{Event, Metrics};
use crate::test_support::WakeCounter;
use racer_crypto::identity::KeyPurpose;
use std::cell::Cell;

struct Work {
    operations: Vec<Operation<'static, ()>>,
    failure: u8,
}

impl Service<RequestScope> for Work {
    fn start<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn poll_budgeted(&mut self, cx: &mut Context<'_>, _: usize) -> Result<()> {
        for operation in &mut self.operations {
            if let Poll::Ready(result) = operation.as_mut().poll(cx) {
                result?;
            }
        }
        match self.failure {
            1 => Err(Error::Unavailable),
            2 => panic!("service turn failed"),
            _ => Ok(()),
        }
    }

    fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

#[test]
fn full_page_owner_turn_batches_helper_wakes_including_service_error_and_unwind() {
    let length = racer_wire::object::PageSize::DEFAULT.bytes();
    assert_eq!(length, 16 << 20);
    for failure in 0..3 {
        let clock = racer_io::SimClock::new(318);
        let env = racer_io::Env::new(
            racer_io::Driver::Sim(racer_io::sim::SimOs::new()),
            clock.ctx(0),
        );
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let reactor = Rc::new(Reactor::new(admission.clone(), &env));
        let keys = crate::test_support::security::keys(&env);
        let cache = racer_wire::control::CacheId(crate::test_support::security::CACHE.into());
        let (io, port) = security::pair(WorkerId(0), 1, NonZeroUsize::new(2).unwrap());
        let crypto = Rc::new(CryptoClient::new(io));
        let mut engine = PageCryptoEngine::new(CryptoRuntime::new(port, env.ctx.clone()));
        let helper = Arc::new(WakeCounter::default());
        let helper_waker = Waker::from(helper.clone());
        engine.register_driver(&helper_waker);
        // The helper advertises idleness with its own driver waker; a later
        // noop operation context must not replace that wake registration.
        engine
            .poll_budgeted(&mut Context::from_waker(&helper_waker), 1)
            .unwrap();
        let metrics = Metrics::default();
        crypto.set_metrics(metrics.clone());
        let scope = RequestScope::on(
            &env.ctx.clock,
            RequestId([1; 16]),
            env.ctx.now() + Duration::from_secs(5),
        )
        .unwrap();
        let done = Rc::new(Cell::new(0));
        let pool = crate::memory::BufferPool::new(admission.clone());
        let mut operations: Vec<Operation<'static, ()>> = Vec::new();
        for index in 0..2 {
            let mut plaintext = pool
                .plaintext(
                    admission
                        .reserve(
                            Some(&cache),
                            crate::admission::ResourceClass::Plaintext,
                            length,
                        )
                        .unwrap(),
                    length,
                )
                .unwrap();
            use racer_io::ring::IoBuffer;
            plaintext.bytes_mut().unwrap().fill(index as u8 + 1);
            let ciphertext = crate::memory::fixture_encrypt_output(
                &admission,
                admission
                    .reserve(
                        Some(&cache),
                        crate::admission::ResourceClass::Ciphertext,
                        length + 16,
                    )
                    .unwrap(),
            );
            let input = CryptoInput::Encrypt {
                page_size: racer_wire::object::PageSize::DEFAULT,
                page: crate::model::PageId {
                    version: crate::model::ObjectVersion {
                        object: crate::model::ObjectId {
                            cache: cache.clone(),
                            key: crate::model::CacheKey([3; 32]),
                        },
                        etag: crate::model::StrongEtag::test_value("v1"),
                    },
                    number: crate::model::PageNumber(index),
                },
                plaintext,
                ciphertext,
            };
            let (client, key, scope, done) = (
                crypto.clone(),
                keys.active(&cache, KeyPurpose::Page).unwrap(),
                scope.clone(),
                done.clone(),
            );
            operations.push(Box::pin(async move {
                let CryptoOutput::Encrypted(clear, cipher) =
                    client.execute(input, key, &scope).await?
                else {
                    panic!("encryption")
                };
                assert_eq!(clear.bytes().len(), length);
                assert!(clear.bytes().iter().all(|byte| *byte == index as u8 + 1));
                assert_eq!(cipher.bytes().len(), length + 16);
                done.set(done.get() + 1);
                Ok(())
            }));
        }
        let mut service = IoService {
            runtime: WorkerRuntime {
                reactor,
                admission: admission.clone(),
                crypto: crypto.clone(),
            },
            built: Ok(Box::new(Work {
                operations,
                failure,
            })),
            reporter: None,
        };
        let mut cx = Context::from_waker(Waker::noop());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            service.poll_budgeted(&mut cx, 2)
        }));
        match failure {
            0 => assert!(matches!(result, Ok(Ok(())))),
            1 => assert!(matches!(result, Ok(Err(Error::Unavailable)))),
            _ => assert!(result.is_err()),
        }
        assert_eq!(
            helper.count(),
            1,
            "one notification for the whole turn: {failure}"
        );
        assert_eq!(metrics.count(Event::CryptoEncryptStarted), 0);
        assert_eq!(done.get(), 0);
        assert_eq!(crypto.outstanding(), 2);
        engine.poll_budgeted(&mut cx, 3).unwrap();
        crypto.poll_budgeted(2).unwrap();
        assert_eq!(metrics.count(Event::CryptoEncryptSuccess), 2);
        assert_eq!(crypto.outstanding(), 2, "unconsumed results retain credits");
        if failure == 0 {
            service.poll_budgeted(&mut cx, 2).unwrap();
            assert_eq!(done.get(), 2);
            assert_eq!(helper.count(), 1, "reap-only turn needs no helper wake");
        }
        drop(service);
        assert_eq!(crypto.outstanding(), 0);
        assert_eq!(
            admission.used(crate::admission::ResourceClass::Plaintext),
            0
        );
        assert_eq!(
            admission.used(crate::admission::ResourceClass::Ciphertext),
            0
        );
    }
}
