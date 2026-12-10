//! Node-wide Azure token caches and worker-local read handles.
//!
//! [`AzureTokenCaches`] is node-wide: one [`AzureTokenCache`] per distinct
//! credential (kind, client ID, tenant ID), created on first use so a node
//! without credentialed caches never reads token settings. One node-wide
//! refresher fetches and publishes tokens. [`AzureTokens`] is the worker-local
//! read handle: it never performs token HTTP itself.
//!
//! Storage 401s feed back through [`AzureTokenSource::rejected`]: the rejected
//! token is dropped so the retry reads a freshly published one. Only the token
//! that was sent is dropped: when another request or worker already replaced
//! it, the retry uses the newer token and nothing is evicted. Token drops are
//! rate limited per worker and credential so a persistent 401 cannot hammer
//! the token service.

use super::{AzureTokenSource, BearerToken};
use crate::admission::AdmissionPolicy;
use crate::error::{Error, Operation, Result};
use crate::model::RequestId;
use crate::origin::azure_auth::{AuthEndpoints, AuthError, AzureTokenCache};
#[cfg(test)]
use crate::remote::Resolver;
use crate::runtime::{Reactor, RequestScope};
use racer_wire::control::AzureCredential;
use racer_wire::control::OriginDefinition;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

/// Shortest interval between token drops for one credential on one worker.
const INVALIDATE_INTERVAL: Duration = Duration::from_secs(10);

/// Longest one token refresh may take on the node-wide refresher.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(60);

/// Threads this module may start; the thread plan reserves them.
pub const THREADS: usize = 1;

/// Token cache identity: (kind, client ID, tenant ID).
type Key = (u8, Option<String>, Option<String>);

/// The cache key and credential, or `None` for anonymous access.
fn provider(credential: &AzureCredential) -> Option<(Key, AzureCredential)> {
    match credential {
        AzureCredential::Anonymous => None,
        AzureCredential::ManagedIdentity { client_id } => Some((
            (1, client_id.clone(), None),
            AzureCredential::ManagedIdentity {
                client_id: client_id.clone(),
            },
        )),
        AzureCredential::WorkloadIdentity {
            client_id,
            tenant_id,
        } => Some((
            (2, Some(client_id.clone()), Some(tenant_id.clone())),
            AzureCredential::WorkloadIdentity {
                client_id: client_id.clone(),
                tenant_id: tenant_id.clone(),
            },
        )),
    }
}

/// The node-wide refresher's request sender and thread.
struct Refresher {
    sender: std::sync::mpsc::Sender<Arc<AzureTokenCache>>,
    thread: std::thread::JoinHandle<()>,
}

/// Node-wide token caches, shared by every worker, and the one refresher.
pub struct AzureTokenCaches {
    endpoints: AuthEndpoints,
    /// Weak, so a credential no worker uses any more drops its cache (and its
    /// tokens). Workers own the caches while they hold a token read.
    caches: Mutex<HashMap<Key, std::sync::Weak<AzureTokenCache>>>,
    refresher: Mutex<Option<Refresher>>,
}

impl AzureTokenCaches {
    pub fn new(endpoints: AuthEndpoints) -> Self {
        Self {
            endpoints,
            caches: Mutex::default(),
            refresher: Mutex::default(),
        }
    }

    /// Start the single node-wide token refresher. Call once at node assembly,
    /// before workers share the caches. Without this, a refresh request fails
    /// immediately; tests may instead drive a fetcher inline.
    pub(crate) fn start_refresher(&self, limits: crate::config::Limits, ctx: racer_io::WorkerCtx) {
        let (sender, receiver) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("racer-azure-token".into())
            .spawn(move || refresher_main(receiver, limits, ctx));
        match spawned {
            Ok(thread) => {
                *self.refresher.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(Refresher { sender, thread });
            }
            Err(error) => eprintln!("racer: stage=azure-token-refresher error={error}"),
        }
    }

    /// Stop the refresher and wait up to `timeout` for its thread to exit.
    /// Returns whether the thread was joined.
    ///
    /// Dropping the request sender ends the receive loop once any in-flight
    /// token request completes. That request is bounded by `REFRESH_TIMEOUT`;
    /// if it outlasts `timeout`, the thread is detached so process teardown
    /// cannot hang on it.
    pub(crate) fn shutdown(&self, timeout: Duration) -> bool {
        let Some(refresher) = self
            .refresher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        else {
            return true;
        };
        let Refresher { sender, thread } = refresher;
        drop(sender);
        let deadline = Instant::now() + timeout;
        while !thread.is_finished() {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(1)));
        }
        thread.join().is_ok()
    }

    #[cfg(test)]
    fn has_refresher(&self) -> bool {
        self.refresher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Request a refresh of `cache`. The refresher publishes the result through
    /// the cache; callers wait on its generation.
    fn request(&self, cache: Arc<AzureTokenCache>) {
        if !cache.request_refresh() {
            return;
        }
        let sender = self
            .refresher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|refresher| refresher.sender.clone());
        match sender {
            Some(sender) => {
                if sender.send(cache.clone()).is_err() {
                    cache.complete_refresh(Some(AuthError::Unavailable));
                }
            }
            None => cache.complete_refresh(Some(AuthError::Unavailable)),
        }
    }

    fn cache(&self, key: &Key, credential: AzureCredential) -> Result<Arc<AzureTokenCache>> {
        let mut caches = self.caches.lock().map_err(|_| Error::Internal)?;
        if let Some(cache) = caches.get(key).and_then(std::sync::Weak::upgrade) {
            return Ok(cache);
        }
        // New credentials are rare, so sweeping here keeps the map at the
        // credentials some worker still holds.
        caches.retain(|_, cache| cache.strong_count() > 0);
        let cache = Arc::new(AzureTokenCache::new(credential, self.endpoints.clone())?);
        caches.insert(key.clone(), Arc::downgrade(&cache));
        Ok(cache)
    }

    /// Credentials with a cache entry, live or not yet swept (tests).
    #[cfg(test)]
    pub(crate) fn tracked(&self) -> usize {
        self.caches.lock().map_or(0, |caches| caches.len())
    }
}

impl std::fmt::Debug for AzureTokenCaches {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AzureTokenCaches")
    }
}

/// Run one token refresh on the node-wide refresher thread.
fn refresher_main(
    receiver: std::sync::mpsc::Receiver<Arc<AzureTokenCache>>,
    limits: crate::config::Limits,
    ctx: racer_io::WorkerCtx,
) {
    let env = racer_io::Env::new(racer_io::Driver::Uring, ctx);
    let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(limits)));
    let reactor = Rc::new(Reactor::new(admission, &env));
    if reactor.init().is_err() {
        while let Ok(cache) = receiver.recv() {
            cache.complete_refresh(Some(AuthError::Unavailable));
        }
        return;
    }
    while let Ok(cache) = receiver.recv() {
        let source =
            crate::origin::azure_auth::AzureTokenFetcher::new(cache.clone(), reactor.clone());
        let scope = RequestScope::with_clock(
            RequestId([0; 16]),
            reactor.ctx().clock.now() + REFRESH_TIMEOUT,
            reactor.ctx().clock.clone(),
        );
        let result = match scope {
            Ok(scope) => drive_refresh(&reactor, source.bearer(&scope)),
            Err(_) => Err(AuthError::Unavailable),
        };
        cache.complete_refresh(result.err());
    }
}

/// Drive one refresh future on the refresher's reactor until it completes.
fn drive_refresh<T>(
    reactor: &Rc<Reactor>,
    future: impl Future<Output = std::result::Result<T, AuthError>>,
) -> std::result::Result<T, AuthError> {
    let mut future = std::pin::pin!(future);
    loop {
        if let Poll::Ready(result) = future
            .as_mut()
            .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
        {
            return result;
        }
        match reactor.poll_budgeted(8) {
            Ok(0) => reactor
                .wait(Duration::from_millis(1))
                .map_err(|_| AuthError::Unavailable)?,
            Ok(_) => {}
            Err(_) => return Err(AuthError::Unavailable),
        }
    }
}

/// Wait for the cache's refresh generation to change.
struct RefreshWait<'a> {
    cache: &'a AzureTokenCache,
    seen: u64,
}

impl Future for RefreshWait<'_> {
    type Output = ();

    fn poll(self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.cache.poll_refresh(self.seen, cx)
    }
}

async fn wait_for_refresh(
    reactor: &Rc<Reactor>,
    cache: &Arc<AzureTokenCache>,
    seen: u64,
    scope: &RequestScope,
) -> std::result::Result<(), AuthError> {
    use futures::future::{Either, select};
    let wait = RefreshWait { cache, seen };
    let expiry = reactor.sleep_until(scope.deadline.0, scope);
    match select(wait, expiry).await {
        Either::Left(((), _)) => Ok(()),
        Either::Right((slept, _)) => {
            slept?;
            scope.check()?;
            Err(AuthError::DeadlineExceeded)
        }
    }
}

#[cfg(test)]
struct Source {
    source: Rc<crate::origin::azure_auth::AzureTokenFetcher>,
}

/// Worker-local token read handle.
pub struct AzureTokens {
    caches: Arc<AzureTokenCaches>,
    reactor: Rc<Reactor>,
    #[cfg(test)]
    resolver: Option<Rc<dyn Resolver>>,
    #[cfg(test)]
    sources: RefCell<HashMap<Key, Source>>,
    invalidations: RefCell<HashMap<Key, Instant>>,
}

impl AzureTokens {
    /// Worker-local sources (tests).
    #[cfg(test)]
    pub(crate) fn source_count(&self) -> usize {
        self.sources.borrow().len()
    }

    /// Read tokens published by the node-wide refresher.
    pub fn new(caches: Arc<AzureTokenCaches>, reactor: Rc<Reactor>) -> Self {
        Self {
            caches,
            reactor,
            #[cfg(test)]
            resolver: None,
            #[cfg(test)]
            sources: RefCell::default(),
            invalidations: RefCell::default(),
        }
    }

    /// Fetch with an explicit resolver (tests).
    #[cfg(test)]
    pub fn with_resolver(mut self, resolver: Rc<dyn Resolver>) -> Self {
        self.resolver = Some(resolver);
        self
    }

    #[cfg(test)]
    fn source(
        &self,
        key: &Key,
        credential: AzureCredential,
    ) -> Result<Rc<crate::origin::azure_auth::AzureTokenFetcher>> {
        if let Some(source) = self.sources.borrow().get(key) {
            return Ok(source.source.clone());
        }
        let cache = self.caches.cache(key, credential)?;
        let source = Rc::new(match &self.resolver {
            Some(resolver) => crate::origin::azure_auth::AzureTokenFetcher::with_resolver(
                cache,
                self.reactor.clone(),
                resolver.clone(),
            ),
            None => crate::origin::azure_auth::AzureTokenFetcher::new(cache, self.reactor.clone()),
        });
        self.sources.borrow_mut().insert(
            key.clone(),
            Source {
                source: source.clone(),
            },
        );
        Ok(source)
    }

    /// Read the current token, asking the node-wide refresher when it is due.
    async fn token(
        &self,
        credential: &AzureCredential,
        scope: &RequestScope,
    ) -> std::result::Result<Arc<str>, AuthError> {
        let Some((key, provider)) = provider(credential) else {
            return Err(AuthError::Unavailable);
        };
        let cache = self.caches.cache(&key, provider)?;
        scope.check()?;
        let now = self.reactor.ctx().clock.wall_now();
        if let Some(token) = cache.fresh(now) {
            return Ok(token);
        }
        let seen = cache.refresh_generation();
        self.caches.request(cache.clone());
        wait_for_refresh(&self.reactor, &cache, seen, scope).await?;
        let now = self.reactor.ctx().clock.wall_now();
        if let Some(token) = cache.fresh(now) {
            return Ok(token);
        }
        if let Some(error) = cache.refresh_failure() {
            return cache.unexpired(now).ok_or(error);
        }
        Err(AuthError::Unavailable)
    }
}

impl AzureTokenSource for AzureTokens {
    fn bearer<'a>(
        &'a self,
        credential: &'a AzureCredential,
        scope: &'a RequestScope,
    ) -> Operation<'a, Option<BearerToken>> {
        Box::pin(async move {
            if matches!(credential, AzureCredential::Anonymous) {
                return Ok(None);
            }
            // Tests with no node-wide refresher drive the fetcher inline on
            // their own reactor. Production always has the refresher.
            #[cfg(test)]
            if !self.caches.has_refresher() {
                let Some((key, provider)) = provider(credential) else {
                    return Ok(None);
                };
                let source = self.source(&key, provider)?;
                let token = source.bearer(scope).await?;
                return BearerToken::new(token.as_bytes().to_vec()).map(Some);
            }
            let token = self.token(credential, scope).await?;
            BearerToken::new(token.as_bytes().to_vec()).map(Some)
        })
    }

    fn rejected(
        &self,
        credential: &AzureCredential,
        _challenge: Option<&[u8]>,
        sent: Option<&[u8]>,
    ) -> bool {
        self.rejected_at(credential, sent, self.reactor.ctx().clock.now())
    }

    /// Drop per-worker invalidation state for credentials no published origin
    /// uses. In-flight reads keep their cache.
    fn retain(&self, live: &[&OriginDefinition]) {
        let live: HashSet<Key> = live
            .iter()
            .filter_map(|origin| provider(&origin.azure.credential).map(|(key, _)| key))
            .collect();
        self.invalidations
            .borrow_mut()
            .retain(|key, _| live.contains(key));
        #[cfg(test)]
        self.sources
            .borrow_mut()
            .retain(|key, _| live.contains(key));
    }
}

impl AzureTokens {
    /// [`AzureTokenSource::rejected`] at `now`, so tests can step the
    /// invalidation window without sleeping.
    fn rejected_at(&self, credential: &AzureCredential, sent: Option<&[u8]>, now: Instant) -> bool {
        let Some((key, provider)) = provider(credential) else {
            return false;
        };
        let Ok(cache) = self.caches.cache(&key, provider) else {
            return false;
        };
        let Some(sent) = sent else {
            return false;
        };
        if !cache.holds(sent) {
            // Already dropped or replaced (by another request or worker):
            // retry with the current token without spending this worker's
            // invalidation window.
            return true;
        }
        if self
            .invalidations
            .borrow()
            .get(&key)
            .is_some_and(|at| now < *at + INVALIDATE_INTERVAL)
        {
            return false;
        }
        self.invalidations.borrow_mut().insert(key, now);
        // Compare and drop under the cache lock: a newer token stored since
        // the check above survives.
        if cache.invalidate_sent(sent) {
            self.caches.request(cache);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::RemoteEndpoint;
    use crate::remote::tests::{MapResolver, serve};
    use crate::test_support::enrollment::{drive, reactor, scope};
    use std::sync::atomic::Ordering;

    fn managed(client_id: &str) -> AzureCredential {
        AzureCredential::ManagedIdentity {
            client_id: Some(client_id.into()),
        }
    }

    fn bearer(tokens: &AzureTokens, credential: &AzureCredential) -> String {
        let scope = scope();
        let token = drive(
            &tokens.reactor,
            Box::pin(async { Ok(tokens.bearer(credential, &scope).await) }),
        )
        .unwrap()
        .unwrap()
        .unwrap();
        String::from_utf8(token.as_bytes().to_vec()).unwrap()
    }

    #[test]
    fn shutdown_stops_and_joins_the_refresher() {
        let caches = AzureTokenCaches::new(AuthEndpoints {
            imds: RemoteEndpoint::http("127.0.0.1", 9).unwrap(),
            authority: "https://login.microsoftonline.com/".into(),
            federated_token_file: None,
            tls: None,
        });
        assert!(!caches.has_refresher());
        caches.start_refresher(
            crate::config::Limits::default(),
            racer_io::WorkerCtx::host(),
        );
        assert!(caches.has_refresher());

        assert!(caches.shutdown(Duration::from_secs(30)));
        assert!(!caches.has_refresher());
        // Shutdown is idempotent once the thread has been joined.
        assert!(caches.shutdown(Duration::from_secs(1)));
    }

    #[test]
    fn rejected_tokens_refresh_at_most_once_per_window_per_credential() {
        let env = racer_io::Env::host();
        // IMDS names each token after the requesting client and request count.
        let count = Arc::new(Mutex::new(0usize));
        let seen = count.clone();
        let (address, accepted, server) = serve(None, 6, move |head, _| {
            let mut count = seen.lock().unwrap();
            *count += 1;
            let client = if head.contains("client_id=a ") {
                "a"
            } else {
                "b"
            };
            let body = format!(
                "{{\"access_token\":\"{client}-{count}\",\"expires_in\":\"3600\",\"token_type\":\"Bearer\"}}"
            );
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        });
        let Some(reactor) = reactor(&env) else {
            let _ = std::net::TcpStream::connect(address);
            return;
        };
        let caches = Arc::new(AzureTokenCaches::new(AuthEndpoints {
            imds: RemoteEndpoint::http("127.0.0.1", address.port()).unwrap(),
            authority: "https://login.microsoftonline.com/".into(),
            federated_token_file: None,
            tls: None,
        }));
        let tokens =
            AzureTokens::new(caches, reactor).with_resolver(Rc::new(MapResolver::new(Vec::new())));
        let (a, b) = (managed("a"), managed("b"));

        assert!(!tokens.rejected(&AzureCredential::Anonymous, None, Some(b"x")));
        assert_eq!(bearer(&tokens, &a), "a-1");
        assert_eq!(bearer(&tokens, &b), "b-2");

        // A rejected token is dropped and the next bearer fetches a new one.
        let start = Instant::now();
        assert!(tokens.rejected_at(&a, Some(b"a-1"), start));
        assert_eq!(bearer(&tokens, &a), "a-3");
        // Other credentials keep their tokens.
        assert_eq!(bearer(&tokens, &b), "b-2");

        // Within the window a second rejection keeps the token.
        let within = start + INVALIDATE_INTERVAL - Duration::from_millis(1);
        assert!(!tokens.rejected_at(&a, Some(b"a-3"), within));
        assert_eq!(bearer(&tokens, &a), "a-3");
        // The window is per credential.
        assert!(tokens.rejected_at(&b, Some(b"b-2"), within));
        assert_eq!(bearer(&tokens, &b), "b-4");
        assert_eq!(bearer(&tokens, &a), "a-3");

        // Once the window passes the rejected token is dropped again.
        assert!(tokens.rejected_at(&a, Some(b"a-3"), start + INVALIDATE_INTERVAL));
        assert_eq!(bearer(&tokens, &a), "a-5");
        assert_eq!(bearer(&tokens, &b), "b-4");
        assert_eq!(accepted.load(Ordering::SeqCst), 5);

        drop(tokens);
        // Unblock the server's remaining accept.
        let _ = std::net::TcpStream::connect(address);
        server.join().unwrap();
    }

    #[test]
    fn stale_rejections_keep_newer_tokens_across_workers() {
        let env = racer_io::Env::host();
        let count = Arc::new(Mutex::new(0usize));
        let seen = count.clone();
        let (address, accepted, server) = serve(None, 4, move |_, _| {
            let mut count = seen.lock().unwrap();
            *count += 1;
            let body = format!(
                "{{\"access_token\":\"t-{count}\",\"expires_in\":\"3600\",\"token_type\":\"Bearer\"}}"
            );
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        });
        let Some(reactor) = reactor(&env) else {
            let _ = std::net::TcpStream::connect(address);
            return;
        };
        let caches = Arc::new(AzureTokenCaches::new(AuthEndpoints {
            imds: RemoteEndpoint::http("127.0.0.1", address.port()).unwrap(),
            authority: "https://login.microsoftonline.com/".into(),
            federated_token_file: None,
            tls: None,
        }));
        // Two workers sharing the node-wide cache.
        let one = AzureTokens::new(caches.clone(), reactor.clone())
            .with_resolver(Rc::new(MapResolver::new(Vec::new())));
        let two =
            AzureTokens::new(caches, reactor).with_resolver(Rc::new(MapResolver::new(Vec::new())));
        let a = managed("a");
        assert_eq!(bearer(&one, &a), "t-1");
        assert_eq!(bearer(&two, &a), "t-1");

        // Worker one drops t-1 and refreshes.
        let start = Instant::now();
        assert!(one.rejected_at(&a, Some(b"t-1"), start));
        assert_eq!(bearer(&one, &a), "t-2");

        // A late 401 for t-1 on worker two retries with t-2 and keeps it.
        assert!(two.rejected_at(&a, Some(b"t-1"), start));
        assert_eq!(bearer(&two, &a), "t-2");
        assert_eq!(bearer(&one, &a), "t-2");

        // That stale rejection did not spend worker two's window: a
        // rejection of the current token still drops it.
        assert!(two.rejected_at(&a, Some(b"t-2"), start));
        assert_eq!(bearer(&one, &a), "t-3");
        // Worker two's window is now spent for the current token.
        assert!(!two.rejected_at(&a, Some(b"t-3"), start));
        // A stale rejection on the same worker within its own window still
        // retries, since the current token differs.
        assert!(one.rejected_at(&a, Some(b"t-1"), start));
        assert_eq!(bearer(&two, &a), "t-3");
        // An unknown token is never evicted.
        assert!(one.rejected_at(&a, Some(b"other"), start));
        assert_eq!(bearer(&one, &a), "t-3");
        assert_eq!(accepted.load(Ordering::SeqCst), 3);

        drop((one, two));
        let _ = std::net::TcpStream::connect(address);
        server.join().unwrap();
    }

    #[test]
    fn credentials_map_to_distinct_caches() {
        assert!(provider(&AzureCredential::Anonymous).is_none());
        let managed = provider(&AzureCredential::ManagedIdentity { client_id: None }).unwrap();
        let assigned = provider(&AzureCredential::ManagedIdentity {
            client_id: Some("c".into()),
        })
        .unwrap();
        let workload = provider(&AzureCredential::WorkloadIdentity {
            client_id: "c".into(),
            tenant_id: "t".into(),
        })
        .unwrap();
        let tenant = provider(&AzureCredential::WorkloadIdentity {
            client_id: "c".into(),
            tenant_id: "u".into(),
        })
        .unwrap();
        let keys = [&managed.0, &assigned.0, &workload.0, &tenant.0];
        for (i, a) in keys.iter().enumerate() {
            for b in &keys[i + 1..] {
                assert_ne!(a, b);
            }
        }
        assert_eq!(
            tenant.1,
            AzureCredential::WorkloadIdentity {
                client_id: "c".into(),
                tenant_id: "u".into()
            }
        );
    }

    #[test]
    fn sources_and_caches_for_unpublished_credentials_are_dropped() {
        let env = racer_io::Env::host();
        let Some(reactor) = reactor(&env) else { return };
        let caches = Arc::new(AzureTokenCaches::new(AuthEndpoints {
            imds: RemoteEndpoint::http("127.0.0.1", 9).unwrap(),
            authority: "https://login.microsoftonline.com/".into(),
            federated_token_file: None,
            tls: None,
        }));
        let tokens = AzureTokens::new(caches.clone(), reactor);
        let origin = |credential: AzureCredential| {
            OriginDefinition::azure(
                racer_wire::control::AzureContainerUrl::parse(
                    "https://acct.blob.core.windows.net/models",
                )
                .unwrap(),
                credential,
            )
        };
        let (a, b) = (origin(managed("a")), origin(managed("b")));
        let source = |definition: &OriginDefinition| {
            let (key, provider) = provider(&definition.azure.credential).unwrap();
            tokens.source(&key, provider).unwrap()
        };
        source(&a);
        // A request in flight holds its source, and with it the cache.
        let held = source(&b);
        assert_eq!((tokens.source_count(), caches.tracked()), (2, 2));

        // b's credential is edited away: only a's source stays on this worker.
        tokens.retain(&[&a, &origin(AzureCredential::Anonymous)]);
        assert_eq!(tokens.source_count(), 1);
        assert_eq!(Arc::strong_count(held.cache()), 1);
        drop(held);
        // The node-wide entry for b is swept when the next credential arrives.
        source(&origin(managed("c")));
        assert_eq!((tokens.source_count(), caches.tracked()), (2, 2));
        tokens.retain(&[]);
        assert_eq!(tokens.source_count(), 0);
        source(&a);
        assert_eq!(caches.tracked(), 1);
    }
}
