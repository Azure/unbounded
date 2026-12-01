//! Inline authorization comes from the owner graph, not the helper queue.

use super::super::*;
use crate::security::{CryptoInput, CryptoRuntime, PageCryptoEngine};
use crate::telemetry::{Event, Metrics};
use racer_crypto::identity::KeyPurpose;
use std::cell::Cell;

struct Work {
    operation: Operation<'static, ()>,
    backlog: bool,
    wake: bool,
    io_wake: Option<racer_io::scoped::ReactorWake>,
    done: Rc<Cell<bool>>,
}

impl Service<RequestScope> for Work {
    fn start<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn poll_budgeted(&mut self, cx: &mut Context<'_>, budget: usize) -> Result<()> {
        if budget == 0 {
            return Ok(());
        }
        if !self.done.get()
            && let Poll::Ready(result) = self.operation.as_mut().poll(cx)
        {
            result?;
            self.done.set(true);
        }
        if self.wake {
            let waker = cx.waker().clone();
            std::thread::spawn(move || waker.wake()).join().unwrap();
        }
        if let Some(io) = &self.io_wake {
            io.wake().unwrap();
        }
        Ok(())
    }

    fn has_runnable_work(&self) -> bool {
        self.backlog
    }

    fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

#[test]
fn owner_turn_requires_graph_quiescence_no_pending_wake_and_no_ready_io() {
    for mode in ["idle", "backlog", "wake", "io"] {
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
        let key = keys.active(&cache, KeyPurpose::Page).unwrap();
        let descriptor = crate::model::PageEnvelope {
            page_size: racer_wire::object::PageSize::DEFAULT,
            cipher: crate::model::PageCipher::Xaes256Gcm,
            page: crate::model::PageId {
                version: crate::model::ObjectVersion {
                    object: crate::model::ObjectId {
                        cache: cache.clone(),
                        key: crate::model::CacheKey([3; 32]),
                    },
                    etag: crate::model::StrongEtag::test_value("v1"),
                },
                number: crate::model::PageNumber(0),
            },
            key_id: key.id(),
            nonce: crate::model::Nonce([2; 24]),
            plaintext_length: 5,
            ciphertext_length: 21,
        };
        let mut bytes = vec![0; 21];
        key.seal_page(
            &cache,
            &descriptor.nonce.0,
            &security::page_aad(&descriptor).unwrap(),
            b"hello",
            &mut bytes,
        )
        .unwrap();
        let ciphertext = crate::memory::BufferPool::new(admission.clone())
            .ciphertext(
                admission
                    .reserve(
                        Some(&cache),
                        crate::admission::ResourceClass::Ciphertext,
                        21,
                    )
                    .unwrap(),
                descriptor,
                bytes,
            )
            .unwrap();
        let input = CryptoInput::Decrypt {
            ciphertext,
            plaintext: crate::memory::fixture_plaintext(&admission, Some(&cache), &[0; 5]),
        };
        let (io, port) = security::pair(WorkerId(0), 1, NonZeroUsize::new(1).unwrap());
        let crypto = Rc::new(CryptoClient::new(io));
        let mut engine = PageCryptoEngine::new(CryptoRuntime {
            port,
            ctx: env.ctx.clone(),
        });
        let metrics = Metrics::default();
        crypto.set_metrics(metrics.clone());
        let scope = RequestScope::on(
            &env.ctx.clock,
            RequestId([1; 16]),
            env.ctx.now() + Duration::from_secs(5),
        )
        .unwrap();
        let client = crypto.clone();
        let done = Rc::new(Cell::new(false));
        let work = Work {
            operation: Box::pin(
                async move { client.execute(input, key, &scope).await.map(|_| ()) },
            ),
            backlog: mode == "backlog",
            wake: mode == "wake",
            io_wake: (mode == "io").then(|| reactor.waker().unwrap()),
            done: done.clone(),
        };
        // Consume initial wake registration before starting the owner turn.
        reactor.poll_budgeted(64).unwrap();
        let mut service = IoService {
            runtime: WorkerRuntime {
                reactor,
                admission: admission.clone(),
                crypto: crypto.clone(),
            },
            built: Ok(Box::new(work)),
            reporter: None,
            activity: racer_io::exec::Runnable::new(),
        };
        let mut cx = Context::from_waker(Waker::noop());
        service.poll_budgeted(&mut cx, 1).unwrap();
        assert_eq!(crypto.outstanding(), 1);
        assert!(!done.get());
        crypto.poll_budgeted(1).unwrap();
        assert_eq!(
            metrics.count(Event::CryptoDecryptInline),
            u64::from(mode == "idle"),
            "{mode}"
        );
        engine.poll_budgeted(&mut cx, 1).unwrap();
        crypto.poll_budgeted(1).unwrap();
        assert_eq!(
            metrics.count(Event::CryptoDecryptOffloaded),
            u64::from(mode != "idle"),
            "{mode}"
        );
        service.poll_budgeted(&mut cx, 1).unwrap();
        assert!(done.get(), "{mode}");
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
