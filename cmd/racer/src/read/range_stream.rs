//! Per-read fetch window: pages are fetched out of order and delivered in order.
//!
//! Each stream owns a window of pages starting at its delivery cursor. Window
//! pages are probed in local memory or filled directly through their owning
//! worker, in whatever order they complete. Delivery stays strictly in page
//! order. A stream pins its version and length once. A
//! late error terminates that stream; it cannot replace headers or reopen
//! against a newer version.

use super::dispatch::WorkerDirectory;
use super::flight::AcquisitionBudget;
use crate::error::Error;
use crate::error::Operation;
use crate::error::Result;
use crate::http::Delivery;
use crate::http::ReaderLease;
use crate::memory::PageResult;
use crate::memory::VerifiedPage;
use crate::model::ObjectMetadata;
use crate::model::PAGE_BYTES;
use crate::model::PageId;
use crate::model::PageNumber;
use crate::model::ResolvedRange;
#[cfg(test)]
use crate::read::dispatch::WorkerMap;
use crate::read::sealed::Fetched;
use crate::read::sealed::SealedPage;
use crate::read::sealed::SealedReport;
use crate::read::sealed::SealedTarget;
use crate::runtime::RequestScope;
use crate::security::OriginContext;
use flow_control::Window;
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;

use racer_core::read::effect::{EffectId, EffectIds};
use racer_core::read::window as win;
#[cfg(test)]
use racer_core::read::window::PAGE_RETRIES;
use racer_core::read::{self, PageDeadline};

// Invalid credit transitions are client request errors, not configuration errors.
fn window_error(error: flow_control::Error) -> Error {
    match error {
        flow_control::Error::InvalidInput => Error::InvalidRequest,
        other => other.into(),
    }
}

#[cfg(test)]
pub(crate) fn client_page_budget_for_test(deadline: Instant) -> AcquisitionBudget {
    PageDeadline::Client { deadline }
        .page_budget(racer_io::Clock::host().now())
        .unwrap()
}

/// One page for a direct read: plaintext, or ciphertext the sink verifies.
pub(crate) enum DirectItem {
    Plaintext(ReaderLease),
    /// A sealed page and the slice of it the range covers.
    Sealed(Box<SealedPage>, crate::model::PageSlice),
}

/// One outstanding operation of the window, keyed by its [`EffectId`].
enum Io {
    /// Looking the page up in local memory.
    Probe(Operation<'static, Option<PageResult>>),
    /// A direct fill through the owning worker.
    Fetch(Operation<'static, PageResult>),
    /// A direct fill in sealed mode, which may return ciphertext for the
    /// host-read sink.
    FetchSealed(Operation<'static, Fetched>),
}

/// A page the window holds under a handle until it is delivered or discarded.
enum Held {
    Page(WindowPage),
    Sealed(Box<SealedPage>),
}

/// A validated plaintext page held for in-order delivery. It keeps only the
/// plaintext the client reads, never the page's ciphertext: a window waiting
/// on its head would otherwise pin the ciphertext (and the memory cache entry
/// sharing it) of every ready page behind the head. Windows on one worker can
/// then fill that worker's ciphertext share between them and wait for one
/// another's heads until a request deadline frees the pages.
struct WindowPage {
    plaintext: VerifiedPage,
}

impl WindowPage {
    fn new(result: PageResult) -> Self {
        Self {
            plaintext: result.plaintext,
        }
    }
}

/// Open pinned streams on the ingress reactor using the shared worker directory.
pub struct RangeStreams {
    directory: std::rc::Rc<WorkerDirectory>,

    delivery: Rc<Delivery>,

    window_pages: usize,

    /// This worker's detached driver queue for stream cleanup and hints.
    drivers: Rc<crate::drivers::DriverQueue>,
}

/// The body stays on the ingress reactor, including its delivery leases.
/// ```compile_fail
/// use racer::read::range_stream::RangeStream;
/// fn send<T: Send>() {}
/// send::<RangeStream>();
/// ```
pub struct RangeStream {
    /// The opening worker's detached driver queue.
    drivers: Rc<crate::drivers::DriverQueue>,

    error: Option<Error>,

    /// Client release credits, installed once by `configure_subscription`.
    credits: Option<Window<PageNumber>>,

    retained: BTreeMap<PageNumber, crate::memory::VerifiedPage>,

    metadata: ObjectMetadata,

    range: ResolvedRange,

    context: OriginContext,

    membership: Arc<crate::topology::Membership>,

    scope: RequestScope,

    directory: std::rc::Rc<WorkerDirectory>,

    delivery: Rc<Delivery>,

    window_pages: usize,

    page_deadline: PageDeadline,

    /// The window machine, built on first use from the settings above.
    window: Option<win::ReadWindow>,

    ids: EffectIds,

    /// Outstanding operations, polled each step.
    io: Vec<(EffectId, Io)>,

    /// Pages fetched or probed, by handle.
    pages: BTreeMap<EffectId, Held>,

    /// Inputs produced without an operation (an operation that could not start).
    inputs: VecDeque<win::Input>,

    /// Effects to apply, reused across steps.
    effects: Vec<win::Effect>,

    /// Failures without a core error, by page: the core sees them as `Internal`.
    failures: BTreeMap<u64, Error>,

    /// Set for host reads into a mapped file: misses are fetched sealed for
    /// the CPU to decrypt into the mapping.
    sealed: Option<SealedTarget>,

    terminated: bool,
}

impl RangeStreams {
    /// Bind stream creation to this worker's delivery resources and read window.
    pub fn new(
        directory: std::rc::Rc<WorkerDirectory>,
        delivery: Rc<Delivery>,
        window_pages: usize,
        drivers: Rc<crate::drivers::DriverQueue>,
    ) -> Self {
        Self {
            directory,
            delivery,
            window_pages,
            drivers,
        }
    }

    /// The configured `range_window_pages` of each stream.
    pub(crate) fn window_pages(&self) -> usize {
        self.window_pages
    }

    /// Share the same metadata and page owners used by newly opened streams.
    pub(crate) fn directory(&self) -> &std::rc::Rc<WorkerDirectory> {
        &self.directory
    }

    /// Open a client range with a bounded allowance for each distinct page and
    /// the original request deadline.
    pub fn open(
        &self,
        metadata: ObjectMetadata,
        range: ResolvedRange,
        context: OriginContext,
        membership: Arc<crate::topology::Membership>,
        scope: RequestScope,
    ) -> Result<RangeStream> {
        let page_deadline = PageDeadline::Client {
            deadline: scope.deadline.0,
        };
        scope.check()?;
        if self.window_pages == 0 {
            return Err(Error::InvalidConfiguration);
        }
        if context.object != metadata.version.object
            || range.end() > metadata.length
            || range.start() >= range.end()
        {
            return Err(Error::InvalidRange);
        }
        Ok(RangeStream {
            drivers: self.drivers.clone(),
            error: None,
            credits: None,
            retained: BTreeMap::new(),
            metadata,
            range,
            context,
            membership,
            scope,
            directory: self.directory.clone(),
            delivery: self.delivery.clone(),
            window_pages: self.window_pages,
            page_deadline,
            window: None,
            ids: EffectIds::new(),
            io: Vec::new(),
            pages: BTreeMap::new(),
            inputs: VecDeque::new(),
            effects: Vec::new(),
            failures: BTreeMap::new(),
            sealed: None,
            terminated: false,
        })
    }
}

impl RangeStream {
    /// Return the immutable range admitted when this stream was opened.
    pub(crate) fn range(&self) -> ResolvedRange {
        self.range
    }

    /// Install exact page/byte release credits once, before delivery. The fetch
    /// window is the configured `range_window_pages`, further limited by the
    /// client's unreleased credits.
    pub fn configure_subscription(&mut self, pages: usize, bytes: u64) -> Result<()> {
        if self.credits.is_some() {
            return Err(Error::InvalidRequest);
        }
        // Credits cover at least one page of the cluster page size. The ceiling
        // stays at the largest page size so a client sized for 16 MiB pages is
        // still accepted; byte credits only bound, never size, a delivery.
        let size = self.range.page_size().get();
        if !(1..=64).contains(&pages) || !(size..=64 * PAGE_BYTES).contains(&bytes) {
            return Err(Error::InvalidRequest);
        }
        let credits = Window::new(pages, bytes, size).map_err(window_error)?;
        self.credits = Some(credits);
        self.window = None;
        Ok(())
    }

    /// Fetch pages that are not verified plaintext in memory as sealed pages
    /// for `target`'s host-read destination. Call before the first delivery.
    pub(crate) fn set_sealed(&mut self, target: SealedTarget) -> Result<()> {
        if self.terminated
            || self
                .window
                .as_ref()
                .is_some_and(|window| window.slots().next().is_some() || window.terminated())
        {
            return Err(Error::InvalidRequest);
        }
        self.sealed = Some(target);
        self.window = None;
        Ok(())
    }

    /// The window machine, built from the stream's settings on first use.
    fn window(&mut self) -> &mut win::ReadWindow {
        let config = win::WindowConfig {
            start: self.range.first_page().0,
            end: self.range.last_page().0 + 1,
            window_pages: self.window_pages,
            sealed: self.sealed.is_some(),
            deadline: self.page_deadline,
        };
        self.window
            .get_or_insert_with(|| win::ReadWindow::new(config))
    }

    /// Tell a sealed page's owner what the CPU decrypt decided.
    pub(crate) fn report_sealed(&self, report: SealedReport, passed: bool) {
        self.directory
            .report_sealed(&self.drivers, report, passed, &self.scope);
    }

    /// Release exactly one delivered page and its retained plaintext charge.
    pub fn release_page(&mut self, number: PageNumber, length: u32) -> Result<()> {
        self.credits
            .as_mut()
            .ok_or(Error::InvalidRequest)?
            .release(number, u64::from(length))
            .map_err(window_error)?;
        self.retained.remove(&number);
        Ok(())
    }

    /// Drive the fetch window while the current slice encounters client
    /// backpressure. Completed pages leave their acquisition scopes promptly.
    /// Delivered leases consume client credit, not window slots; their full
    /// plaintext allocations remain admitted until released.
    pub(crate) fn poll_prefetch(&mut self, cx: &mut Context<'_>) {
        if self.terminated || self.error.is_some() || self.credits.is_none() {
            return;
        }
        if let Err(error) = self.step(cx) {
            self.error = Some(error);
        }
    }

    /// One step of the fetch job: feed completions to the window and apply the
    /// work it plans until nothing changes.
    fn step(&mut self, cx: &mut Context<'_>) -> Result<()> {
        let scope = self.operation_scope();
        scope.check()?;
        loop {
            let mut changed = self.poll_io(cx, &scope);
            changed |= self.pump(&scope);
            if !changed {
                return Ok(());
            }
        }
    }

    /// Plan new work: refill the window within client credits, then direct
    /// fills.
    fn pump(&mut self, scope: &RequestScope) -> bool {
        let now = self.scope.clock().now();
        self.window();
        let Some(window) = self.window.as_mut() else {
            return false;
        };
        let range = self.range;
        let credits = &mut self.credits;
        let mut effects = std::mem::take(&mut self.effects);
        window.pump(
            now,
            |number| reserve(&range, credits, PageNumber(number)),
            &mut self.ids,
            &mut effects,
        );
        let changed = !effects.is_empty();
        self.apply(&mut effects, scope);
        self.effects = effects;
        changed
    }

    /// Feed one input to the window and apply what it emits.
    fn feed(&mut self, input: win::Input, scope: &RequestScope) {
        let live = self.scope.check().is_ok();
        self.window();
        let Some(window) = self.window.as_mut() else {
            return;
        };
        let mut effects = std::mem::take(&mut self.effects);
        if window.on(input, live, &mut effects).is_err() {
            // A completion the window no longer waits for: drop its page.
            if let win::Input::Probed { id, .. } | win::Input::Fetched { id, .. } = input {
                self.pages.remove(&id);
            }
        }
        self.apply(&mut effects, scope);
        self.effects = effects;
    }

    /// Start or perform each effect the window emitted.
    fn apply(&mut self, effects: &mut Vec<win::Effect>, scope: &RequestScope) {
        for effect in effects.drain(..) {
            match effect {
                win::Effect::Probe { id, page } => {
                    let probe = self.start_probe(PageNumber(page), scope);
                    self.io.push((id, Io::Probe(probe)));
                }
                win::Effect::Fetch {
                    id,
                    page,
                    deadline,
                    sealed: _,
                    retry,
                } => self.start_fetch(
                    id,
                    PageNumber(page),
                    AcquisitionBudget::new(deadline, read::PAGE_ATTEMPTS),
                    retry,
                    scope,
                ),
                win::Effect::Discard(handle) => {
                    self.pages.remove(&handle);
                }
            }
        }
    }

    /// Whether `number` is past the window's head: its plaintext would wait
    /// behind the head for delivery (see [`RequestScope::ahead`]).
    fn ahead(&self, number: PageNumber) -> bool {
        self.window
            .as_ref()
            .is_some_and(|window| number.0 > window.cursor())
    }

    fn page_id(&self, number: PageNumber) -> PageId {
        PageId {
            version: self.metadata.version.clone(),
            number,
        }
    }

    /// Probe a page entering the window. A sealed read probes live plaintext
    /// only: cached or disk ciphertext is then fetched sealed for the
    /// host-read sink's CPU decrypt.
    fn start_probe(
        &mut self,
        number: PageNumber,
        scope: &RequestScope,
    ) -> Operation<'static, Option<PageResult>> {
        let page = self.page_id(number);
        let directory = self.directory.clone();
        let mut scope = scope.clone();
        scope.ahead = self.ahead(number);
        if self.sealed.is_some() {
            Box::pin(async move { directory.cached_page(page, &scope).await })
        } else {
            Box::pin(async move { directory.local_page(page, &scope).await })
        }
    }

    fn start_fetch(
        &mut self,
        id: EffectId,
        number: PageNumber,
        budget: AcquisitionBudget,
        retry: u8,
        scope: &RequestScope,
    ) {
        let mut child_scope = scope.clone();
        child_scope.deadline.0 = budget.deadline();
        child_scope.ahead = self.ahead(number);
        // A host read decrypts on a crypto helper on the destination page's
        // NUMA node when a page is resident there, else on this worker's
        // node, so the owning worker should land the page (and its fused
        // store) on that node.
        if let Some(target) = self.sealed.as_ref() {
            child_scope.holds_receive = true;
            child_scope.reader_numa = target.destination_node(&self.range, number).or_else(|| {
                crate::affinity::current_numa_node().and_then(|n| u16::try_from(n).ok())
            });
        }
        let reactor = self.delivery.reactor().clone();
        let page = self.page_id(number);
        let last = !self
            .window
            .as_ref()
            .is_none_or(|window| window.restarts_unavailable(number.0));
        let io = match &self.sealed {
            Some(target) => Io::FetchSealed(with_backoff(
                reactor,
                scope.clone(),
                retry,
                last,
                self.directory.start_page_sealed(
                    page,
                    self.membership.clone(),
                    &self.context,
                    &child_scope,
                    budget,
                    target.clone(),
                ),
            )),
            None => Io::Fetch(with_backoff(
                reactor,
                scope.clone(),
                retry,
                last,
                self.directory.start_page(
                    page,
                    self.membership.clone(),
                    &self.context,
                    &child_scope,
                    budget,
                ),
            )),
        };
        self.io.push((id, io));
    }

    /// The core error for a page failure. Errors without a core counterpart
    /// reach the window as `Internal` and are restored when the page fails the
    /// read.
    fn core_error(&mut self, number: u64, error: Error) -> read::Error {
        read::Error::try_from(error).unwrap_or_else(|error| {
            self.failures.insert(number, error);
            read::Error::Internal
        })
    }

    /// Poll every outstanding operation once and feed what finished. True when
    /// the window received any input.
    fn poll_io(&mut self, cx: &mut Context<'_>, scope: &RequestScope) -> bool {
        let mut changed = false;
        while let Some(input) = self.inputs.pop_front() {
            self.feed(input, scope);
            changed = true;
        }
        let mut index = 0;
        while index < self.io.len() {
            let (id, operation) = &mut self.io[index];
            let id = *id;
            let input = match operation {
                Io::Probe(probe) => match probe.as_mut().poll(cx) {
                    Poll::Pending => None,
                    Poll::Ready(result) => {
                        let number = self.number_of(id);
                        // A miss or a failed probe is fetched normally. Stream
                        // cancellation and deadlines are checked by `step`.
                        let found = match (result, number) {
                            (Ok(Some(page)), Some(number))
                                if self.validate(&page, number).is_ok() =>
                            {
                                self.pages.insert(id, Held::Page(WindowPage::new(page)));
                                true
                            }
                            _ => false,
                        };
                        Some(win::Input::Probed { id, found })
                    }
                },
                Io::Fetch(fetch) => match fetch.as_mut().poll(cx) {
                    Poll::Pending => None,
                    Poll::Ready(result) => Some(self.fetched(id, result.map(Fetched::Page))),
                },
                Io::FetchSealed(fetch) => match fetch.as_mut().poll(cx) {
                    Poll::Pending => None,
                    Poll::Ready(result) => Some(self.fetched(id, result)),
                },
            };
            let Some(input) = input else {
                index += 1;
                continue;
            };
            self.io.swap_remove(index);
            self.feed(input, scope);
            changed = true;
        }
        changed
    }

    /// The input for a finished direct fill. A sealed page is checked against
    /// the pin now.
    fn fetched(&mut self, id: EffectId, result: Result<Fetched>) -> win::Input {
        let number = self.number_of(id);
        let result = match result {
            Ok(Fetched::Page(page)) => {
                // Validate now: the held page keeps no ciphertext to check later.
                let checked = number
                    .ok_or(Error::StaleFlight)
                    .and_then(|number| self.validate(&page, number));
                match checked {
                    Ok(()) => {
                        self.pages.insert(id, Held::Page(WindowPage::new(page)));
                        Ok(win::Fetched::Page)
                    }
                    Err(error) => Err(error),
                }
            }
            Ok(Fetched::Sealed(sealed)) => {
                let checked = number
                    .ok_or(Error::StaleFlight)
                    .and_then(|number| self.validate_sealed(&sealed, number));
                match checked {
                    Ok(()) => {
                        self.pages.insert(id, Held::Sealed(sealed));
                        Ok(win::Fetched::Sealed)
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        };
        win::Input::Fetched {
            id,
            result: result.map_err(|error| {
                let page = number.map_or(u64::MAX, |number| number.0);
                self.core_error(page, error)
            }),
        }
    }

    /// The page of the window slot waiting on `id`.
    fn number_of(&self, id: EffectId) -> Option<PageNumber> {
        let window = self.window.as_ref()?;
        let index = window.index_of(id)?;
        Some(PageNumber(window.cursor() + index as u64))
    }

    /// Only client HTTP delivery may release the initial operation deadline after
    /// acquiring the first slice. Already admitted pages retain their original deadlines
    /// and retry budgets; only newly admitted, distinct pages get child scopes.
    pub(crate) fn enable_progress(&mut self, timeout: Duration) {
        if matches!(self.page_deadline, PageDeadline::Client { .. }) {
            self.page_deadline = PageDeadline::Progressing { timeout };
            if let Some(window) = self.window.as_mut() {
                window.set_deadline(self.page_deadline);
            }
        }
    }
    fn operation_scope(&self) -> RequestScope {
        let mut scope = self.scope.clone();
        if let PageDeadline::Progressing { timeout } = self.page_deadline {
            scope.deadline.0 = scope.clock().now() + timeout;
        }
        scope
    }
    fn validate_sealed(&self, sealed: &SealedPage, number: PageNumber) -> Result<()> {
        validate_pin(&self.metadata, &sealed.metadata)?;
        // The range slices at its own page size. A page cut at another size
        // authenticates but covers different object bytes.
        if sealed.envelope.page_size != self.range.page_size() {
            return Err(Error::CorruptRecord);
        }
        sealed.validate_for(&PageId {
            version: self.metadata.version.clone(),
            number,
        })
    }
    fn validate(&self, result: &PageResult, number: PageNumber) -> Result<()> {
        validate_pin(&self.metadata, &result.metadata)?;
        if result.ciphertext.envelope().page_size != self.range.page_size() {
            return Err(Error::CorruptRecord);
        }
        result.validate_for(&PageId {
            version: self.metadata.version.clone(),
            number,
        })
    }
    /// Deliver the next page in order. Pending futures live in the stream, so
    /// dropping next_slice cannot restart a page or refill its retries.
    pub fn next_slice(&mut self) -> Operation<'_, Option<ReaderLease>> {
        Box::pin(async move {
            match self.next_direct().await? {
                None => Ok(None),
                Some(DirectItem::Plaintext(reader)) => Ok(Some(reader)),
                // Only a host-read sealed target gets sealed pages.
                Some(DirectItem::Sealed(..)) => {
                    self.terminate();
                    Err(Error::Internal)
                }
            }
        })
    }

    /// Deliver the next page in order for a direct read, sealed if the
    /// stream has a sealed target and the page was fetched as ciphertext.
    pub(crate) fn next_direct(&mut self) -> Operation<'_, Option<DirectItem>> {
        Box::pin(async move {
            if self.terminated {
                return Ok(None);
            }
            if let Some(error) = self.error.take() {
                self.terminate();
                return Err(error);
            }
            if self.credits.is_none() {
                self.terminate();
                return Err(Error::InvalidRequest);
            }
            let result = self.deliver().await;
            if result.is_err() {
                self.terminate();
            }
            result
        })
    }
    pub fn cancel(&mut self) -> Operation<'_, ()> {
        Box::pin(async move {
            self.terminate();
            self.scope.cancel()
        })
    }

    /// End the read and drop all its work.
    fn terminate(&mut self) {
        if let Some(window) = self.window.as_mut() {
            let mut effects = std::mem::take(&mut self.effects);
            window.terminate(&mut effects);
            let scope = self.scope.clone();
            self.apply(&mut effects, &scope);
            self.effects = effects;
        }
        self.io.clear();
        self.terminated = true;
        self.pages.clear();
        self.inputs.clear();
        self.retained.clear();
        self.credits = None;
    }

    async fn deliver(&mut self) -> Result<Option<DirectItem>> {
        let scope = self.operation_scope();
        let cancellation = scope.cancellation.subscribe()?;
        let next = poll_fn(|cx| -> Poll<Result<win::Next>> {
            cancellation.register(cx.waker());
            self.poll_prefetch(cx);
            if let Some(error) = self.error.take() {
                return Poll::Ready(Err(error));
            }
            let mut effects = std::mem::take(&mut self.effects);
            let next = self.window().next(&mut effects);
            self.apply(&mut effects, &scope);
            self.effects = effects;
            match next {
                win::Next::Wait => Poll::Pending,
                next => Poll::Ready(Ok(next)),
            }
        })
        .await?;
        let (number, handle) = match next {
            win::Next::End => {
                self.terminated = true;
                return Ok(None);
            }
            win::Next::Fail(error) => {
                let cursor = self.window().cursor();
                return Err(match error {
                    read::Error::Internal => {
                        self.failures.remove(&cursor).unwrap_or(Error::Internal)
                    }
                    error => error.into(),
                });
            }
            win::Next::Page { page, handle, .. } => (PageNumber(page), handle),
            win::Next::Wait => return Err(Error::StaleFlight),
        };
        if !self.failures.is_empty() {
            self.failures.retain(|page, _| *page > number.0);
        }
        scope.check()?;
        match self.pages.remove(&handle) {
            Some(Held::Sealed(sealed)) => {
                self.validate_sealed(&sealed, number)?;
                let slice = self.range.slice_at(number)?.ok_or(Error::CorruptRecord)?;
                self.issue(number)?;
                Ok(Some(DirectItem::Sealed(sealed, slice)))
            }
            Some(Held::Page(result)) => {
                if result.plaintext.page().number != number {
                    return Err(Error::CorruptRecord);
                }
                let slice = self.range.slice_at(number)?.ok_or(Error::CorruptRecord)?;
                self.issue(number)?;
                self.retained.insert(number, result.plaintext.clone());
                self.delivery
                    .attach(result.plaintext, slice)
                    .map(|reader| Some(DirectItem::Plaintext(reader)))
            }
            None => Err(Error::StaleFlight),
        }
    }

    /// Account one page as handed to the client.
    fn issue(&mut self, number: PageNumber) -> Result<()> {
        self.credits
            .as_mut()
            .ok_or(Error::InvalidRequest)?
            .issued(number)
            .map_err(window_error)
    }

    /// Pages admitted into the window: fetched or being fetched.
    pub fn buffered_pages(&self) -> usize {
        self.window.as_ref().map_or(0, |window| {
            window
                .slots()
                .filter(|slot| {
                    matches!(
                        slot,
                        win::Slot::Fetching(_) | win::Slot::Ready { .. } | win::Slot::Failed(_)
                    )
                })
                .count()
        })
    }
}

/// A scripted window slot for tests, with the operation it waits on.
#[cfg(test)]
#[allow(clippy::large_enum_variant)]
enum TestSlot {
    Probing(Operation<'static, Option<PageResult>>),
    Fetching(Operation<'static, PageResult>),
    FetchingSealed(Operation<'static, Fetched>),
    Sealed(Box<SealedPage>),
    Ready(Result<PageResult>),
}

#[cfg(test)]
impl RangeStream {
    /// Place a page in the window with its credit, as `pump` would.
    fn inject(&mut self, slot: TestSlot) {
        let index = self.window().slots().count();
        let number = PageNumber(self.window().cursor() + index as u64);
        assert!(reserve(&self.range, &mut self.credits, number));
        self.place(index, slot);
    }

    /// Replace (or append) window slot `index` with a scripted one.
    fn place(&mut self, index: usize, slot: TestSlot) {
        let number = self.window().cursor() + index as u64;
        let id = self.ids.allocate();
        let slot = match slot {
            TestSlot::Probing(probe) => {
                self.io.push((id, Io::Probe(probe)));
                win::Slot::Probing(id)
            }
            TestSlot::Fetching(fetch) => {
                self.io.push((id, Io::Fetch(fetch)));
                win::Slot::Fetching(id)
            }
            TestSlot::FetchingSealed(fetch) => {
                self.io.push((id, Io::FetchSealed(fetch)));
                win::Slot::Fetching(id)
            }
            TestSlot::Sealed(sealed) => {
                self.pages.insert(id, Held::Sealed(sealed));
                win::Slot::Ready {
                    handle: id,
                    sealed: true,
                }
            }
            TestSlot::Ready(Ok(page)) => match self.validate(&page, PageNumber(number)) {
                Ok(()) => {
                    self.pages.insert(id, Held::Page(WindowPage::new(page)));
                    win::Slot::Ready {
                        handle: id,
                        sealed: false,
                    }
                }
                Err(error) => win::Slot::Failed(self.core_error(number, error)),
            },
            TestSlot::Ready(Err(error)) => win::Slot::Failed(self.core_error(number, error)),
        };
        self.window().place(index, slot);
    }

    fn slot(&self, index: usize) -> win::Slot {
        *self.window.as_ref().unwrap().slots().nth(index).unwrap()
    }

    fn slot_count(&self) -> usize {
        self.window
            .as_ref()
            .map_or(0, |window| window.slots().count())
    }

    fn direct_ahead(&mut self) -> usize {
        self.window().direct_ahead()
    }

    /// Poll the window's operations once and feed what finished, without
    /// planning new work.
    fn poll_slots(&mut self, cx: &mut Context<'_>) -> bool {
        let scope = self.operation_scope();
        self.poll_io(cx, &scope)
    }
}

/// Whether the window restarts a fill that failed with `error` (while its
/// retries last); see [`win::PAGE_RETRIES`].
fn restarted(error: Error) -> bool {
    matches!(
        error,
        Error::Overloaded | Error::FlightFull | Error::Unavailable
    )
}

/// Hold a restartable fill failure for the next restart's backoff before the
/// window sees it, so pressure that other reads relieve is waited out rather
/// than retried in a tight loop. A fill that could not start fails the same way.
/// `last` means the window will not restart another `Unavailable` failure, so
/// that failure is reported at once instead of after a backoff nobody waits for.
fn with_backoff<T: 'static>(
    reactor: Rc<crate::runtime::Reactor>,
    scope: RequestScope,
    retry: u8,
    last: bool,
    started: Result<Operation<'static, T>>,
) -> Operation<'static, T> {
    Box::pin(async move {
        let result = match started {
            Ok(operation) => operation.await,
            Err(error) => Err(error),
        };
        if let Err(error) = &result
            && restarted(*error)
            && !(last && *error == Error::Unavailable)
        {
            let until = scope.clock().now() + win::retry_delay(retry.saturating_add(1));
            // A canceled or expired scope ends the read; the window sees that.
            let _ = reactor.sleep_until(until, &scope).await;
        }
        result
    })
}

/// Reserve the client credit of one window page, if it fits. Window pages plus
/// delivered, unreleased pages never exceed the client's credits, so fetching
/// ahead pins no more plaintext than the client may hold.
fn reserve(
    range: &ResolvedRange,
    credits: &mut Option<Window<PageNumber>>,
    number: PageNumber,
) -> bool {
    let Some(length) = range
        .slice_at(number)
        .ok()
        .flatten()
        .map(|slice| u64::from(slice.length))
    else {
        return false;
    };
    credits.as_mut().is_some_and(|credits| {
        credits.can_reserve(length) && credits.reserve(number, length).is_ok()
    })
}

impl Drop for RangeStream {
    fn drop(&mut self) {
        let terminated = self.terminated;
        if !terminated || !self.io.is_empty() {
            self.terminate();
        }
        // ReaderLease and runtime completion owners retain already submitted I/O.
        // This cancels acquisition only; it cannot revoke another reader's lease.
        if !terminated {
            let _ = self.scope.cancel();
        }
    }
}
fn validate_pin(expected: &ObjectMetadata, actual: &ObjectMetadata) -> Result<()> {
    if expected.version != actual.version {
        return Err(Error::VersionUnavailable);
    }
    if !expected.immutable().compatible(&actual.immutable()) {
        return Err(Error::CorruptRecord);
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::admission::AdmissionPolicy;
    use crate::admission::ResourceClass;
    use crate::model::ByteRange;
    use crate::model::CacheKey;
    use crate::model::ExpiresAt;
    use crate::model::ObjectId;
    use crate::model::ObjectVersion;
    use crate::model::PAGE_BYTES;
    use crate::model::RequestId;
    use crate::model::StrongEtag;
    use crate::model::WorkerId;
    use crate::runtime::Reactor;
    use crate::topology::Membership;
    use racer_wire::control::CacheId;
    use racer_wire::control::MembershipVersion;

    struct Fixture {
        admission: Rc<crate::admission::Quotas>,
        streams: RangeStreams,
    }

    impl Fixture {
        fn new(env: &racer_io::Env, limits: crate::config::Limits, capacity: usize) -> Self {
            let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(limits)));
            let reactor = Rc::new(Reactor::new(admission.clone(), env));
            let directory = std::rc::Rc::new(
                WorkerDirectory::new(
                    Arc::new(WorkerMap::new(vec![WorkerId(0)]).unwrap()),
                    vec![WorkerId(0)],
                    capacity,
                    racer_io::WorkerCtx::host(),
                )
                .unwrap(),
            );
            let streams = RangeStreams::new(
                directory,
                Rc::new(Delivery::new(reactor, Duration::from_secs(30))),
                capacity,
                std::rc::Rc::new(crate::drivers::DriverQueue::new(1024)),
            );
            Self { admission, streams }
        }

        fn open(
            &self,
            metadata: &ObjectMetadata,
            range: ResolvedRange,
            scope: RequestScope,
        ) -> RangeStream {
            self.streams
                .open(
                    metadata.clone(),
                    range,
                    OriginContext {
                        object: metadata.version.object.clone(),
                        metadata: None,
                        authorization: None,
                    },
                    Arc::new(Membership::validate(MembershipVersion(1), vec![]).unwrap()),
                    scope,
                )
                .unwrap()
        }
    }
    pub(crate) fn page_result(
        admission: &crate::admission::Quotas,
        metadata: &ObjectMetadata,
        number: u64,
    ) -> PageResult {
        page_result_sized(
            admission,
            metadata,
            number,
            racer_wire::object::PageSize::DEFAULT,
        )
    }

    /// Page `number` of `metadata` cut at `size`.
    pub(crate) fn page_result_sized(
        admission: &crate::admission::Quotas,
        metadata: &ObjectMetadata,
        number: u64,
        size: racer_wire::object::PageSize,
    ) -> PageResult {
        use crate::memory::CiphertextBytes;
        use crate::memory::CiphertextPage;
        use crate::memory::VerifiedBytes;
        use crate::memory::VerifiedPage;
        use crate::model::Nonce;
        use crate::model::PageEnvelope;
        let length = (metadata.length - number * size.get()).min(size.get()) as usize;
        let page = PageId {
            version: metadata.version.clone(),
            number: PageNumber(number),
        };
        let cache = Some(&metadata.version.object.cache);
        PageResult {
            metadata: metadata.clone(),
            plaintext: VerifiedPage {
                inner: Arc::new(VerifiedBytes {
                    page: page.clone(),
                    storage: crate::memory::fixture_plaintext(
                        admission,
                        cache,
                        &vec![number as u8; length],
                    ),
                }),
            },
            ciphertext: CiphertextPage {
                pinned: true,
                provenance: None,
                inner: Arc::new(CiphertextBytes {
                    pins: Default::default(),
                    envelope: PageEnvelope {
                        page_size: size,
                        cipher: crate::model::PageCipher::Xaes256Gcm,
                        page,
                        key_id: crate::model::key_id_from_generation(1, 1).unwrap(),
                        nonce: Nonce([2; 24]),
                        plaintext_length: length as u32,
                        ciphertext_length: length as u32 + 16,
                    },
                    storage: crate::memory::fixture_ciphertext_storage(
                        admission,
                        cache,
                        &vec![0; length + 16],
                    ),
                }),
            },
        }
    }

    #[test]
    fn reads_fill_their_whole_window_directly() {
        let env = racer_io::Env::host();
        for (window, ahead) in [(1, 1), (2, 1), (8, 7)] {
            let f = Fixture::new(
                &env,
                crate::test_support::cluster::config(false).limits,
                window,
            );
            let mut metadata = metadata();
            metadata.length = 16 * PAGE_BYTES;
            let range = ByteRange::From(0).resolve(metadata.length).unwrap();
            let scope =
                RequestScope::host(RequestId([9; 16]), Instant::now() + Duration::from_secs(60))
                    .unwrap();
            let mut stream = f.open(&metadata, range, scope);
            assert_eq!(stream.direct_ahead(), ahead, "window {window}");
            stream.set_sealed(SealedTarget::host()).unwrap();
            assert_eq!(stream.direct_ahead(), ahead, "sealed window {window}");
        }
    }

    #[test]
    fn sealed_pages_are_delivered_in_order_only_to_direct_readers() {
        let env = racer_io::Env::host();
        let f = Fixture::new(&env, crate::test_support::cluster::config(false).limits, 2);
        let admission = &f.admission;
        let mut metadata = metadata();
        metadata.length = 2 * PAGE_BYTES;
        let range = ByteRange::Closed {
            first: 5,
            last: PAGE_BYTES + 9,
        }
        .resolve(metadata.length)
        .unwrap();
        let scope = || {
            RequestScope::host(RequestId([9; 16]), Instant::now() + Duration::from_secs(60))
                .unwrap()
        };
        let mut stream = f.open(&metadata, range, scope());
        stream.configure_subscription(4, 4 * PAGE_BYTES).unwrap();
        let first = crate::read::sealed::tests::sealed(&page_result(admission, &metadata, 0));
        stream.inject(TestSlot::Sealed(Box::new(first)));
        stream.inject(TestSlot::Ready(Ok(page_result(admission, &metadata, 1))));
        match futures::executor::block_on(stream.next_direct()).unwrap() {
            Some(DirectItem::Sealed(page, slice)) => {
                assert_eq!(page.page().number, PageNumber(0));
                assert_eq!(
                    (slice.page, slice.offset, slice.length),
                    (PageNumber(0), 5, PAGE_BYTES as u32 - 5)
                );
            }
            _ => panic!("expected a sealed page"),
        }
        stream
            .release_page(PageNumber(0), PAGE_BYTES as u32 - 5)
            .unwrap();
        match futures::executor::block_on(stream.next_direct()).unwrap() {
            Some(DirectItem::Plaintext(reader)) => {
                assert_eq!(reader.slice().page, PageNumber(1));
                assert_eq!(reader.slice().length, 10);
            }
            _ => panic!("expected plaintext"),
        }
        assert!(
            futures::executor::block_on(stream.next_direct())
                .unwrap()
                .is_none()
        );

        // A sealed page for another page number fails that page.
        let mut stream = f.open(&metadata, range, scope());
        stream.configure_subscription(4, 4 * PAGE_BYTES).unwrap();
        let other = crate::read::sealed::tests::sealed(&page_result(admission, &metadata, 1));
        stream.inject(TestSlot::Sealed(Box::new(other)));
        assert!(futures::executor::block_on(stream.next_direct()).is_err());

        // A Get stream never yields sealed pages.
        let mut stream = f.open(&metadata, range, scope());
        stream.configure_subscription(4, 4 * PAGE_BYTES).unwrap();
        let first = crate::read::sealed::tests::sealed(&page_result(admission, &metadata, 0));
        stream.inject(TestSlot::Sealed(Box::new(first)));
        assert_eq!(
            futures::executor::block_on(stream.next_slice()).err(),
            Some(Error::Internal)
        );
    }

    /// Pages filled behind a waiting head keep only their plaintext. Holding
    /// their ciphertext let windows on one worker fill its ciphertext share
    /// with ready pages while each waited for a head whose fill needed that
    /// share, a stall only request deadlines broke.
    #[test]
    fn ready_pages_behind_a_waiting_head_release_their_ciphertext() {
        let env = racer_io::Env::host();
        let f = Fixture::new(&env, crate::test_support::cluster::config(false).limits, 4);
        let admission = &f.admission;
        let mut metadata = metadata();
        metadata.length = 3 * PAGE_BYTES;
        let range = ByteRange::Closed {
            first: 0,
            last: 3 * PAGE_BYTES - 1,
        }
        .resolve(metadata.length)
        .unwrap();
        let scope =
            RequestScope::host(RequestId([7; 16]), Instant::now() + Duration::from_secs(60))
                .unwrap();
        let mut stream = f.open(&metadata, range, scope);
        stream.configure_subscription(4, 4 * PAGE_BYTES).unwrap();
        let (head, gate) = futures::channel::oneshot::channel::<PageResult>();
        stream.inject(TestSlot::Fetching(Box::pin(async move {
            gate.await.map_err(|_| Error::Unavailable)
        })));
        for number in 1..3 {
            let page = page_result(admission, &metadata, number);
            stream.inject(TestSlot::Fetching(Box::pin(async move { Ok(page) })));
        }
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(stream.next_slice().as_mut().poll(&mut cx).is_pending());
        // Both ready pages are held, but only their plaintext stays charged.
        assert_eq!(
            admission.used(ResourceClass::Plaintext),
            2 * PAGE_BYTES as usize
        );
        assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
        // The head fill still needs ciphertext and now finds the share free.
        head.send(page_result(admission, &metadata, 0))
            .ok()
            .unwrap();
        for number in 0..3 {
            let reader = futures::executor::block_on(stream.next_slice())
                .unwrap()
                .unwrap();
            assert_eq!(reader.slice().page, PageNumber(number));
        }
        assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
    }

    /// Only work for the window's head may wait for plaintext; pages past it are
    /// marked ahead (see [`RequestScope::ahead`]), and the mark moves with the
    /// head as pages are delivered.
    #[test]
    fn pages_past_the_window_head_are_ahead() {
        let env = racer_io::Env::host();
        let f = Fixture::new(&env, crate::test_support::cluster::config(false).limits, 4);
        let admission = &f.admission;
        let mut metadata = metadata();
        metadata.length = 3 * PAGE_BYTES;
        let range = ByteRange::Closed {
            first: 0,
            last: 3 * PAGE_BYTES - 1,
        }
        .resolve(metadata.length)
        .unwrap();
        let scope =
            RequestScope::host(RequestId([8; 16]), Instant::now() + Duration::from_secs(60))
                .unwrap();
        let mut stream = f.open(&metadata, range, scope);
        stream.configure_subscription(4, 4 * PAGE_BYTES).unwrap();
        // No window yet: nothing is ahead.
        assert!(!stream.ahead(PageNumber(1)));
        for number in 0..3 {
            let page = page_result(admission, &metadata, number);
            stream.inject(TestSlot::Fetching(Box::pin(async move { Ok(page) })));
        }
        assert!(!stream.ahead(PageNumber(0)));
        assert!(stream.ahead(PageNumber(1)));
        assert!(stream.ahead(PageNumber(2)));
        let reader = futures::executor::block_on(stream.next_slice())
            .unwrap()
            .unwrap();
        assert_eq!(reader.slice().page, PageNumber(0));
        assert!(!stream.ahead(PageNumber(1)));
        assert!(stream.ahead(PageNumber(2)));
    }

    /// A filled page for another page number fails its slot instead of being held.
    #[test]
    fn filled_pages_for_another_number_fail_their_slot() {
        let env = racer_io::Env::host();
        let f = Fixture::new(&env, crate::test_support::cluster::config(false).limits, 4);
        let admission = &f.admission;
        let mut metadata = metadata();
        metadata.length = 2 * PAGE_BYTES;
        let range = ByteRange::Closed {
            first: 0,
            last: 2 * PAGE_BYTES - 1,
        }
        .resolve(metadata.length)
        .unwrap();
        let scope =
            RequestScope::host(RequestId([8; 16]), Instant::now() + Duration::from_secs(60))
                .unwrap();
        let mut stream = f.open(&metadata, range, scope);
        stream.configure_subscription(4, 4 * PAGE_BYTES).unwrap();
        let wrong = page_result(admission, &metadata, 1);
        stream.inject(TestSlot::Fetching(Box::pin(async move { Ok(wrong) })));
        assert!(futures::executor::block_on(stream.next_slice()).is_err());
        assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
    }

    #[test]
    fn retained_boundary_slices_keep_full_plaintext_charged_until_exact_release() {
        let env = racer_io::Env::host();
        let f = Fixture::new(&env, crate::test_support::cluster::config(false).limits, 2);
        let admission = &f.admission;
        let mut metadata = metadata();
        metadata.length = 2 * PAGE_BYTES;
        let range = ByteRange::Closed {
            first: PAGE_BYTES - 1,
            last: PAGE_BYTES,
        }
        .resolve(metadata.length)
        .unwrap();
        let scope =
            RequestScope::host(RequestId([9; 16]), Instant::now() + Duration::from_secs(60))
                .unwrap();
        let mut stream = f.open(&metadata, range, scope);
        stream.configure_subscription(4, PAGE_BYTES).unwrap();
        for number in 0..2 {
            stream.inject(TestSlot::Ready(Ok(page_result(
                admission, &metadata, number,
            ))));
        }
        for number in 0..2 {
            let reader = futures::executor::block_on(stream.next_slice())
                .unwrap()
                .unwrap();
            assert_eq!(reader.slice().page, PageNumber(number));
            assert_eq!(reader.slice().length, 1);
            drop(reader);
        }
        assert_eq!(stream.retained.len(), 2);
        // Unreleased leases remain charged.
        assert_eq!(
            admission.used(ResourceClass::Plaintext),
            2 * PAGE_BYTES as usize
        );
        assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
        assert_eq!(
            stream.release_page(PageNumber(0), 2),
            Err(Error::InvalidRequest)
        );
        assert_eq!(
            admission.used(ResourceClass::Plaintext),
            2 * PAGE_BYTES as usize
        );
        stream.release_page(PageNumber(0), 1).unwrap();
        assert_eq!(
            admission.used(ResourceClass::Plaintext),
            PAGE_BYTES as usize
        );
        futures::executor::block_on(stream.cancel()).unwrap();
        assert_eq!(admission.used(ResourceClass::Plaintext), 0);
        assert!(stream.retained.is_empty());
    }

    #[test]
    fn credit_starved_stream_cancel_detaches_demand() {
        let env = racer_io::Env::host();
        let f = Fixture::new(&env, crate::test_support::cluster::config(false).limits, 1);
        let admission = &f.admission;
        let metadata = metadata();
        let range = ByteRange::From(0).resolve(metadata.length).unwrap();
        let scope =
            RequestScope::host(RequestId([7; 16]), Instant::now() + Duration::from_secs(60))
                .unwrap();
        let mut stream = f.open(&metadata, range, scope.clone());
        stream.configure_subscription(1, PAGE_BYTES).unwrap();
        stream.inject(TestSlot::Ready(Ok(page_result(admission, &metadata, 0))));
        // Model a delivered page still owned by a slow caller.
        let first = futures::executor::block_on(stream.next_slice())
            .unwrap()
            .unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(stream.next_slice().as_mut().poll(&mut cx).is_pending());
        assert_eq!(stream.slot_count(), 0, "no credit admits no window page");
        drop(first);
        futures::executor::block_on(stream.cancel()).unwrap();
        assert!(scope.cancellation.is_canceled());
        assert!(stream.credits.is_none());
        assert!(stream.retained.is_empty());
    }
    #[test]
    fn client_page_progress_outlives_attempt_totals_without_refilling_retries() {
        let deadline = Instant::now() + std::time::Duration::from_secs(60);
        let budget = PageDeadline::Client { deadline };
        // A remote page transfers acquisition credits to its destination. The
        // spend cannot accumulate into a range-length limit, and unused credits
        // cannot grow later pages.
        for _ in 0..100 {
            let mut page = budget.page_budget(racer_io::Clock::host().now()).unwrap();
            assert_eq!(page.remaining_attempts(), 8);
            assert_eq!(page.begin_attempt(Instant::now(), deadline), Ok(deadline));
            let mut remote = page.partition(4).unwrap();
            for _ in 0..4 {
                remote.begin_attempt(Instant::now(), deadline).unwrap();
            }
            assert_eq!(
                remote.begin_attempt(Instant::now(), deadline),
                Err(racer_core::read::Error::Unavailable)
            );
        }
        let mut page = budget.page_budget(racer_io::Clock::host().now()).unwrap();
        for _ in 0..8 {
            page.begin_attempt(Instant::now(), deadline).unwrap();
        }
        assert_eq!(
            page.begin_attempt(Instant::now(), deadline),
            Err(racer_core::read::Error::Unavailable)
        );
        assert_eq!(
            page.begin_attempt(deadline, deadline),
            Err(racer_core::read::Error::DeadlineExceeded)
        );
        let expired = PageDeadline::Client {
            deadline: Instant::now(),
        };
        assert!(matches!(
            expired.page_budget(racer_io::Clock::host().now()),
            Err(racer_core::read::Error::DeadlineExceeded)
        ));
    }
    #[test]
    fn pending_client_window_never_restarts_failed_pages_and_honors_original_deadline() {
        use std::cell::Cell;
        use std::time::Duration;
        let env = racer_io::Env::host();
        for expire in [false, true] {
            let f = Fixture::new(&env, crate::test_support::cluster::config(false).limits, 2);
            let mut metadata = metadata();
            metadata.length = 100 * PAGE_BYTES;
            let scope =
                RequestScope::host(RequestId([1; 16]), Instant::now() + Duration::from_secs(60))
                    .unwrap();
            let mut stream = f.open(
                &metadata,
                ByteRange::From(0).resolve(metadata.length).unwrap(),
                scope.clone(),
            );
            stream.configure_subscription(2, 2 * PAGE_BYTES).unwrap();
            let attempts = Rc::new(Cell::new(0));
            let gate = Rc::new(Cell::new(false));
            // Script both admitted acquisitions, avoiding full-page allocation.
            // A full pending window must prevent admission of page two onward.
            for _ in 0..2 {
                let mut budget = stream
                    .page_deadline
                    .page_budget(racer_io::Clock::host().now())
                    .unwrap();
                let attempts = attempts.clone();
                let gate = gate.clone();
                stream.inject(TestSlot::Fetching(Box::pin(async move {
                    for _ in 0..8 {
                        budget
                            .begin_attempt(Instant::now(), budget.deadline())
                            .map_err(Error::from)?;
                        attempts.set(attempts.get() + 1);
                    }
                    poll_fn(|_| {
                        if gate.get() {
                            Poll::Ready(())
                        } else {
                            Poll::Pending
                        }
                    })
                    .await;
                    budget
                        .begin_attempt(Instant::now(), budget.deadline())
                        .map(|_| unreachable!("same page received fresh retry credits"))
                        .map_err(Error::from)
                })));
            }
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            if !expire {
                stream.enable_progress(Duration::from_secs(60));
                // Releasing the client lifetime must not replace these already
                // admitted page futures or their spent credits.
                stream.scope.deadline.0 = Instant::now();
            }
            for _ in 0..10 {
                // Each temporary next_slice future is dropped while pending.
                assert!(stream.next_slice().as_mut().poll(&mut cx).is_pending());
                assert_eq!(attempts.get(), 16);
                assert_eq!(stream.buffered_pages(), 2);
                assert_eq!((stream.window().cursor(), stream.slot_count()), (0, 2));
            }
            let expected = if expire {
                stream.scope.deadline.0 = Instant::now();
                Error::DeadlineExceeded
            } else {
                gate.set(true);
                Error::Unavailable
            };
            assert!(matches!(
                stream.next_slice().as_mut().poll(&mut cx),
                Poll::Ready(Err(error)) if error == expected
            ));
            assert_eq!(attempts.get(), 16);
            assert_eq!(stream.buffered_pages(), 0);
            assert!(matches!(
                stream.next_slice().as_mut().poll(&mut cx),
                Poll::Ready(Ok(None))
            ));
        }
    }
    pub(crate) fn metadata() -> ObjectMetadata {
        ObjectMetadata {
            content_type: None,
            version: ObjectVersion {
                object: ObjectId {
                    cache: CacheId("cache".into()),
                    key: CacheKey([0; 32]),
                },
                etag: StrongEtag::test_value("v1"),
            },
            length: PAGE_BYTES + 7,
            expires_at: ExpiresAt::from_system_time(std::time::UNIX_EPOCH).unwrap(),
        }
    }
    /// A gate future that completes once `open` is set.
    fn gated(open: Rc<std::cell::Cell<bool>>) -> impl std::future::Future<Output = ()> {
        poll_fn(move |_| {
            if open.get() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
    }
    fn stream_with_budget(
        f: &Fixture,
        metadata: &ObjectMetadata,
        budget: PageDeadline,
    ) -> RangeStream {
        let scope =
            RequestScope::host(RequestId([5; 16]), Instant::now() + Duration::from_secs(60))
                .unwrap();
        let mut stream = f.open(
            metadata,
            ByteRange::From(0).resolve(metadata.length).unwrap(),
            scope,
        );
        stream.configure_subscription(2, 2 * PAGE_BYTES).unwrap();
        stream.page_deadline = budget;
        stream
    }
    /// Sealed fills retry `Overloaded` and `Unavailable` like plaintext fills instead of
    /// ending the read on the first transient failure; only `Unavailable` is capped.
    #[test]
    fn transient_sealed_fill_failures_are_refetched_until_retries_run_out() {
        let env = racer_io::Env::host();
        let f = Fixture::new(&env, crate::test_support::cluster::config(false).limits, 2);
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut stream = stream_with_budget(&f, &metadata(), PageDeadline::Client { deadline });
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let failing =
            |error| -> TestSlot { TestSlot::FetchingSealed(Box::pin(async move { Err(error) })) };
        stream.inject(failing(Error::Overloaded));
        assert!(stream.poll_slots(&mut cx));
        assert_eq!(stream.slot(0), win::Slot::Missing);
        // The first `Overloaded` is uncapped, so all `Unavailable` retries remain.
        for _ in 0..PAGE_RETRIES {
            stream.place(0, failing(Error::Unavailable));
            stream.poll_slots(&mut cx);
            assert_eq!(stream.slot(0), win::Slot::Missing);
        }
        // Local pressure is waited out past the `Unavailable` cap.
        for _ in 0..PAGE_RETRIES {
            stream.place(0, failing(Error::Overloaded));
            stream.poll_slots(&mut cx);
            assert_eq!(stream.slot(0), win::Slot::Missing);
        }
        // The page's `Unavailable` retries are spent: the failure now reaches the reader.
        stream.place(0, failing(Error::Unavailable));
        stream.poll_slots(&mut cx);
        assert_eq!(stream.slot(0), win::Slot::Failed(read::Error::Unavailable));
        // A non-transient failure is not retried.
        let mut stream = stream_with_budget(&f, &metadata(), PageDeadline::Client { deadline });
        stream.inject(failing(Error::OriginForbidden));
        stream.poll_slots(&mut cx);
        assert_eq!(
            stream.slot(0),
            win::Slot::Failed(read::Error::OriginForbidden)
        );
    }
    #[test]
    fn transient_fill_failures_are_refetched_until_retries_run_out() {
        let env = racer_io::Env::host();
        let f = Fixture::new(&env, crate::test_support::cluster::config(false).limits, 2);
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut stream = stream_with_budget(&f, &metadata(), PageDeadline::Client { deadline });
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let failing =
            |error| -> TestSlot { TestSlot::Fetching(Box::pin(async move { Err(error) })) };
        stream.inject(failing(Error::Overloaded));
        stream.poll_slots(&mut cx);
        assert_eq!(stream.slot(0), win::Slot::Missing);
        // The first `Overloaded` is uncapped, so all `Unavailable` retries remain.
        for _ in 0..PAGE_RETRIES {
            stream.place(0, failing(Error::Unavailable));
            stream.poll_slots(&mut cx);
            assert_eq!(stream.slot(0), win::Slot::Missing);
        }
        // Local pressure is waited out past the `Unavailable` cap.
        for _ in 0..PAGE_RETRIES {
            stream.place(0, failing(Error::Overloaded));
            stream.poll_slots(&mut cx);
            assert_eq!(stream.slot(0), win::Slot::Missing);
        }
        // The page's `Unavailable` retries are spent: the failure now reaches the reader.
        stream.place(0, failing(Error::Unavailable));
        stream.poll_slots(&mut cx);
        assert_eq!(stream.slot(0), win::Slot::Failed(read::Error::Unavailable));
    }

    /// A restartable fill failure is held for the next restart's backoff;
    /// success and final errors are not, and a canceled scope ends the wait.
    #[test]
    fn restartable_fill_failures_wait_for_their_backoff() {
        let clock = racer_io::SimClock::new(907);
        let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
        let admission = Rc::new(flow_control::Quotas::new(
            crate::admission::AdmissionPolicy::new(
                crate::test_support::cluster::config(false).limits,
            ),
        ));
        let reactor = Rc::new(crate::runtime::Reactor::new(admission, &env));
        let scope = || {
            RequestScope::with_clock(
                RequestId([3; 16]),
                env.ctx.clock.now() + Duration::from_secs(60),
                env.ctx.clock.clone(),
            )
            .unwrap()
        };
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let fill = |result: Result<u8>| -> Result<Operation<'static, u8>> {
            Ok(Box::pin(std::future::ready(result)))
        };
        // Success and final errors pass through at once.
        for result in [Ok(7), Err(Error::CorruptRecord)] {
            let mut op = with_backoff(reactor.clone(), scope(), 3, false, fill(result));
            assert_eq!(op.as_mut().poll(&mut cx), Poll::Ready(result));
        }
        // Restartable failures, including one that could not start, wait.
        for (retry, started) in [
            (0, fill(Err(Error::Overloaded))),
            (3, fill(Err(Error::Unavailable))),
            (u8::MAX, Err(Error::FlightFull)),
        ] {
            let error = match &started {
                Ok(_) if retry == 0 => Error::Overloaded,
                Ok(_) => Error::Unavailable,
                Err(error) => *error,
            };
            let delay = win::retry_delay(retry.saturating_add(1));
            assert!(!delay.is_zero());
            let mut op = with_backoff(reactor.clone(), scope(), retry, false, started);
            assert!(op.as_mut().poll(&mut cx).is_pending());
            clock.advance(delay - Duration::from_millis(1));
            assert!(op.as_mut().poll(&mut cx).is_pending());
            clock.advance(Duration::from_millis(1));
            assert_eq!(op.as_mut().poll(&mut cx), Poll::Ready(Err(error)));
        }
        // Cancellation ends the wait with the fill's own error.
        let canceled = scope();
        let mut op = with_backoff(
            reactor.clone(),
            canceled.clone(),
            0,
            false,
            fill(Err(Error::Overloaded)),
        );
        assert!(op.as_mut().poll(&mut cx).is_pending());
        canceled.cancel().unwrap();
        assert_eq!(
            op.as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::Overloaded))
        );
        // The window's last `Unavailable` restart is spent: fail at once.
        let mut op = with_backoff(
            reactor.clone(),
            scope(),
            16,
            true,
            fill(Err(Error::Unavailable)),
        );
        assert_eq!(
            op.as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::Unavailable))
        );
        // Uncapped pressure failures still back off when the cap is spent.
        let mut op = with_backoff(
            reactor.clone(),
            scope(),
            16,
            true,
            fill(Err(Error::Overloaded)),
        );
        assert!(op.as_mut().poll(&mut cx).is_pending());
    }

    #[test]
    fn non_transient_fill_failures_are_not_refetched() {
        let env = racer_io::Env::host();
        let f = Fixture::new(&env, crate::test_support::cluster::config(false).limits, 2);
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut stream = stream_with_budget(&f, &metadata(), PageDeadline::Client { deadline });
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        stream.inject(TestSlot::Fetching(Box::pin(async move {
            Err(Error::CorruptRecord)
        })));
        stream.poll_slots(&mut cx);
        assert_eq!(
            stream.slot(0),
            win::Slot::Failed(read::Error::CorruptRecord)
        );
    }

    #[test]
    fn abandoning_window_drops_waiters() {
        let env = racer_io::Env::host();
        struct Dropped(Rc<std::cell::Cell<bool>>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        let f = Fixture::new(&env, crate::test_support::cluster::config(false).limits, 2);
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut metadata = metadata();
        metadata.length = 3;
        let mut stream = stream_with_budget(&f, &metadata, PageDeadline::Client { deadline });
        let dropped = Rc::new(std::cell::Cell::new(false));
        let guard = Dropped(dropped.clone());
        stream.inject(TestSlot::Fetching(Box::pin(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
            Err(Error::Canceled)
        })));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(stream.next_slice().as_mut().poll(&mut cx).is_pending());
        futures::executor::block_on(stream.cancel()).unwrap();
        assert!(dropped.get());
    }
    #[test]
    fn later_failure_still_fills_earlier_pages_and_surfaces_in_order() {
        let env = racer_io::Env::host();
        let f = Fixture::new(&env, crate::test_support::cluster::config(false).limits, 2);
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut stream = stream_with_budget(&f, &metadata(), PageDeadline::Client { deadline });
        // The head probe misses only after the later page has already failed.
        let gate = Rc::new(std::cell::Cell::new(false));
        let opened = gated(gate.clone());
        stream.inject(TestSlot::Probing(Box::pin(async move {
            opened.await;
            Ok(None)
        })));
        stream.inject(TestSlot::Fetching(Box::pin(async move {
            Err(Error::VersionUnavailable)
        })));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(stream.next_slice().as_mut().poll(&mut cx).is_pending());
        assert_eq!(
            stream.slot(1),
            win::Slot::Failed(read::Error::VersionUnavailable)
        );
        gate.set(true);
        stream.poll_prefetch(&mut cx);
        // The missed head gets a direct fill despite the later failure (this
        // fixture has no worker, so starting it may fail at once), and nothing
        // is admitted at or past the failed page.
        assert!(
            matches!(
                stream.slot(0),
                win::Slot::Fetching(_) | win::Slot::Failed(_) | win::Slot::Missing
            ),
            "the head must not be left without work"
        );
        assert_eq!(
            stream.slot(1),
            win::Slot::Failed(read::Error::VersionUnavailable)
        );
        // Once the head arrives it is delivered, then the failure ends the stream.
        stream.place(
            0,
            TestSlot::Ready(Ok(page_result(&f.admission, &metadata(), 0))),
        );
        let Poll::Ready(Ok(Some(reader))) = stream.next_slice().as_mut().poll(&mut cx) else {
            panic!("head deliverable");
        };
        assert_eq!(reader.slice().page, PageNumber(0));
        assert!(matches!(
            stream.next_slice().as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::VersionUnavailable))
        ));
    }
    #[test]
    fn memory_hits_in_window_deliver_without_fetching_earlier_pages() {
        let env = racer_io::Env::host();
        let f = Fixture::new(&env, crate::test_support::cluster::config(false).limits, 2);
        let metadata = metadata();
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut stream = stream_with_budget(&f, &metadata, PageDeadline::Client { deadline });
        let gate = Rc::new(std::cell::Cell::new(false));
        let opened = gated(gate.clone());
        let head = page_result(&f.admission, &metadata, 0);
        stream.inject(TestSlot::Fetching(Box::pin(async move {
            opened.await;
            Ok(head)
        })));
        let hit = page_result(&f.admission, &metadata, 1);
        stream.inject(TestSlot::Probing(Box::pin(async move { Ok(Some(hit)) })));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(stream.next_slice().as_mut().poll(&mut cx).is_pending());
        // The memory hit is ready ahead of the head and started no fill.
        assert!(matches!(stream.slot(1), win::Slot::Ready { .. }));
        gate.set(true);
        for number in 0..2 {
            let Poll::Ready(Ok(Some(reader))) = stream.next_slice().as_mut().poll(&mut cx) else {
                panic!("page {number} deliverable");
            };
            assert_eq!(reader.slice().page, PageNumber(number));
        }
    }
    #[test]
    fn out_of_order_direct_fill_is_buffered_and_delivered_in_order() {
        let env = racer_io::Env::host();
        let f = Fixture::new(&env, crate::test_support::cluster::config(false).limits, 2);
        let metadata = metadata();
        let scope =
            RequestScope::host(RequestId([6; 16]), Instant::now() + Duration::from_secs(60))
                .unwrap();
        let mut stream = f.open(
            &metadata,
            ByteRange::From(0).resolve(metadata.length).unwrap(),
            scope,
        );
        stream.configure_subscription(2, 2 * PAGE_BYTES).unwrap();
        let gate = Rc::new(std::cell::Cell::new(false));
        let opened = gated(gate.clone());
        let head = page_result(&f.admission, &metadata, 0);
        let later = page_result(&f.admission, &metadata, 1);
        stream.inject(TestSlot::Fetching(Box::pin(async move {
            opened.await;
            Ok(head)
        })));
        stream.inject(TestSlot::Fetching(Box::pin(async move { Ok(later) })));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(stream.next_slice().as_mut().poll(&mut cx).is_pending());
        assert!(matches!(stream.slot(1), win::Slot::Ready { .. }));
        gate.set(true);
        let Poll::Ready(Ok(Some(reader))) = stream.next_slice().as_mut().poll(&mut cx) else {
            panic!("head deliverable");
        };
        assert_eq!(reader.slice().page, PageNumber(0));
        let Poll::Ready(Ok(Some(reader))) = stream.next_slice().as_mut().poll(&mut cx) else {
            panic!("the buffered page follows without another fetch");
        };
        assert_eq!(reader.slice().page, PageNumber(1));
    }
    #[test]
    fn stream_pin_rejects_version_or_length_changes_but_not_expiration() {
        let expected = metadata();
        let mut actual = expected.clone();
        actual.expires_at = ExpiresAt::test_time(std::time::SystemTime::now());
        assert_eq!(validate_pin(&expected, &actual), Ok(()));
        actual.length += 1;
        assert_eq!(validate_pin(&expected, &actual), Err(Error::CorruptRecord));
        actual.version.etag = StrongEtag::test_value("v2");
        assert_eq!(
            validate_pin(&expected, &actual),
            Err(Error::VersionUnavailable)
        );
    }
    #[test]
    fn slices_cross_page_boundary_without_object_sized_plan() {
        let range = ByteRange::Closed {
            first: PAGE_BYTES - 2,
            last: PAGE_BYTES + 6,
        }
        .resolve(PAGE_BYTES + 7)
        .unwrap();
        assert_eq!(range.first_page(), PageNumber(0));
        assert_eq!(range.last_page(), PageNumber(1));
        let first = range.slice_at(PageNumber(0)).unwrap().unwrap();
        let last = range.slice_at(PageNumber(1)).unwrap().unwrap();
        assert_eq!((first.offset, first.length), ((PAGE_BYTES - 2) as u32, 2));
        assert_eq!((last.offset, last.length), (0, 7));
        assert!(range.slice_at(PageNumber(2)).unwrap().is_none());
    }

    #[test]
    fn responses_stream_more_than_three_pages_only_with_client_sized_http_framing() {
        use crate::admission::ResourceClass;
        use crate::client::Responses;
        use crate::http::Codec;
        use crate::model::RequestId;
        use crate::read::ReadResponse;
        use crate::runtime::Reactor;
        use std::io::Read;
        use std::io::Write;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;
        let total = 4 * PAGE_BYTES + 17;
        let range = ByteRange::From(PAGE_BYTES).resolve(total).unwrap();
        for (capped, progressing) in [(true, false), (false, true), (false, false)] {
            let clock = racer_io::SimClock::new(55);
            let environment = clock.ctx(0);
            let env = racer_io::Env::new(racer_io::Driver::Uring, environment.clone());
            let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                crate::test_support::cluster::config(false).limits,
            )));
            let reactor = Rc::new(Reactor::new(admission.clone(), &env));
            let io = Rc::new(crate::http::new_io(
                reactor.clone(),
                Codec::new(32768),
                admission.clone(),
                if capped {
                    PAGE_BYTES + 16
                } else {
                    i64::MAX as u64
                },
            ));
            let delivery = Rc::new(Delivery::new(reactor.clone(), Duration::from_secs(30)));
            let mut metadata = metadata();
            metadata.length = total;
            metadata.version.object.cache = CacheId(crate::test_support::security::CACHE.into());
            let (client_socket, origin_socket) =
                racer_wire::control::canonical_socket_paths("framing").unwrap();
            let worker = crate::test_support::ReadWorker::new(
                &env,
                racer_wire::control::CacheDefinition {
                    id: metadata.version.object.cache.clone(),
                    name: "framing".into(),
                    client_socket,
                    origin_socket,
                    priority: racer_wire::control::DEFAULT_PRIORITY,
                    mode: racer_wire::control::CacheMode::Cached,
                    origin: None,
                },
                metadata.clone(),
                admission.clone(),
                reactor.clone(),
                delivery.clone(),
                4,
            );
            let scope = RequestScope::on(
                &env.ctx.clock,
                RequestId([7; 16]),
                env.ctx.now()
                    + if progressing {
                        Duration::from_millis(30)
                    } else {
                        Duration::from_secs(60)
                    },
            )
            .unwrap();
            let membership = worker.membership.clone();
            let mut stream = worker
                .streams
                .open(
                    metadata.clone(),
                    range,
                    OriginContext {
                        object: metadata.version.object.clone(),
                        metadata: None,
                        authorization: None,
                    },
                    membership,
                    scope.clone(),
                )
                .unwrap();
            stream.configure_subscription(4, 4 * PAGE_BYTES).unwrap();
            let response = ReadResponse {
                metadata,
                payload: crate::read::ReadPayload::Stream(stream),
            };
            let responses = Responses::new(io.clone(), delivery);
            let headers_sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let reader_headers = headers_sent.clone();
            // In the progressing case the reader holds the stream after its first
            // page until the clock has crossed the original deadline, so the
            // remaining pages are delivered after it.
            let crossed = Arc::new(std::sync::atomic::AtomicBool::new(!progressing));
            let reader_crossed = crossed.clone();
            let (server, mut client) = UnixStream::pair().unwrap();
            let reader = std::thread::spawn(move || {
                client
                    .set_read_timeout(Some(Duration::from_secs(60)))
                    .unwrap();
                client
                    .write_all(b"GET / HTTP/1.1\r\nHost: racer\r\nContent-Length: 0\r\n\r\n")
                    .unwrap();
                let mut head = Vec::new();
                let mut byte = [0; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if client.read(&mut byte).unwrap() == 0 {
                        assert!(capped);
                        assert!(head.is_empty());
                        return;
                    }
                    head.push(byte[0]);
                }
                assert!(!capped);
                reader_headers.store(true, std::sync::atomic::Ordering::Release);
                let head = String::from_utf8(head).unwrap();
                assert!(
                    head.starts_with("HTTP/1.1 200"),
                    "progressing={progressing}: {head}"
                );
                assert!(head.contains(&format!(
                    "Content-Length: {}\r\n",
                    3 * PAGE_BYTES + 17 + 5 * 21
                )));
                let mut scratch = [0; 65536];
                for number in 1..=4 {
                    if number == 2 {
                        let until = Instant::now() + Duration::from_secs(60);
                        while !reader_crossed.load(std::sync::atomic::Ordering::Acquire) {
                            assert!(Instant::now() < until, "clock never crossed the deadline");
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                    let mut left = if number == 4 { 17 } else { PAGE_BYTES as usize };
                    let mut frame = [0; 21];
                    client.read_exact(&mut frame).unwrap();
                    assert_eq!(frame[0], 1);
                    assert_eq!(
                        u64::from_be_bytes(frame[1..9].try_into().unwrap()),
                        number as u64
                    );
                    assert_eq!(
                        u64::from_be_bytes(frame[9..17].try_into().unwrap()),
                        number as u64 * PAGE_BYTES
                    );
                    assert_eq!(
                        u32::from_be_bytes(frame[17..].try_into().unwrap()),
                        left as u32
                    );
                    while left != 0 {
                        let count = left.min(scratch.len());
                        client.read_exact(&mut scratch[..count]).unwrap();
                        assert!(scratch[..count].iter().all(|value| *value == number));
                        left -= count;
                    }
                }
                let mut frame = [0; 21];
                client.read_exact(&mut frame).unwrap();
                assert_eq!(frame[0], 2);
                assert_eq!(u64::from_be_bytes(frame[1..9].try_into().unwrap()), 4);
                assert_eq!(
                    u64::from_be_bytes(frame[9..17].try_into().unwrap()),
                    3 * PAGE_BYTES + 17
                );
                assert_eq!(&frame[17..], &[0; 4]);
                // No final release is required before the terminal frame.
                assert_eq!(client.read(&mut frame).unwrap(), 0);
            });
            let work = async {
                let connection = crate::http::from_accepted(server.into(), &admission)?;
                let head = io.receive_head(connection, &scope).await?;
                let metrics = crate::telemetry::Metrics::default();
                let mut observation = metrics.request()?;
                responses
                    .send_subscription(
                        head.connection,
                        response,
                        &scope,
                        &mut observation,
                        Duration::from_secs(30),
                    )
                    .await
                    .map(drop)
            };
            let mut work = std::pin::pin!(work);
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            let mut fetched = false;
            let result = loop {
                if let Poll::Ready(result) = work.as_mut().poll(&mut cx) {
                    break result;
                }
                reactor.poll_budgeted(128).unwrap();
                worker.poll(&mut cx);
                reactor.wait(Duration::from_millis(1)).unwrap();
                // Pages admitted before the headers keep the original deadline,
                // and with four credits that is every page of this range. Their
                // fetches take real time, so simulated time only moves once all of
                // them have completed: the origin served every page and the worker
                // replied to every command. The poll above has then made each
                // window slot ready. Only delivery remains, which must outlive the
                // original deadline.
                if !crossed.load(std::sync::atomic::Ordering::Acquire)
                    && headers_sent.load(std::sync::atomic::Ordering::Acquire)
                    && worker
                        .origin
                        .completed(racer_wire::object::test_util::RequestKind::PinnedGet)
                        == 4
                    && worker.is_drained()
                {
                    if fetched {
                        clock.advance(Duration::from_millis(31));
                        crossed.store(true, std::sync::atomic::Ordering::Release);
                    }
                    fetched = true;
                }
            };
            if capped {
                assert_eq!(result, Err(Error::InvalidRequest));
            } else {
                result.unwrap();
            }
            reader.join().unwrap();
            // Dropping a capped response detaches waiters, but accepted worker
            // acquisitions and crypto completions still need their owner polled.
            let drain_deadline = Instant::now() + Duration::from_secs(5);
            while worker.drivers.pending() != 0 || reactor.in_flight() != 0 {
                worker.poll(&mut cx);
                reactor.poll_budgeted(128).unwrap();
                reactor.wait(Duration::from_millis(1)).unwrap();
                assert!(Instant::now() < drain_deadline, "read worker did not drain");
            }
            worker.poll(&mut cx);
            if progressing {
                assert!(
                    env.ctx.now() > scope.deadline.0,
                    "stream must cross the scaled old absolute deadline"
                );
            }
            assert_eq!(admission.used(ResourceClass::Plaintext), 0);
            assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
        }
    }

    #[test]
    fn progressing_page_children_keep_deadlines_and_retry_limits_across_long_streams() {
        let clock = racer_io::SimClock::new(81);
        let sim_env = clock.ctx(0);
        let sim_ctx = sim_env.clone();
        let timeout = Duration::from_millis(30);
        let old_deadline = sim_ctx.clock.now() + timeout;
        let budget = PageDeadline::Progressing { timeout };
        for _ in 0..12 {
            let mut page = budget.page_budget(sim_ctx.clock.clone().now()).unwrap();
            let deadline = page.deadline();
            assert_eq!(deadline, sim_ctx.clock.now() + timeout);
            for _ in 0..8 {
                page.begin_attempt(sim_ctx.clock.now(), deadline).unwrap();
            }
            assert_eq!(
                page.begin_attempt(sim_ctx.clock.now(), deadline),
                Err(racer_core::read::Error::Unavailable)
            );
            clock.advance(Duration::from_millis(20));
            assert_eq!(page.deadline(), deadline);
        }
        assert!(sim_ctx.clock.now() > old_deadline);
        let mut stalled = budget.page_budget(sim_ctx.clock.clone().now()).unwrap();
        clock.advance(timeout);
        assert_eq!(
            stalled.begin_attempt(sim_ctx.clock.now(), stalled.deadline()),
            Err(racer_core::read::Error::DeadlineExceeded)
        );
    }

    mod subscriptions {
        use super::*;
        #[test]
        fn pending_and_delivered_share_exact_once_credit() {
            let mut credits = Window::new(2, 2 * PAGE_BYTES, PAGE_BYTES).unwrap();
            credits.reserve(PageNumber(0), PAGE_BYTES).unwrap();
            assert_eq!(
                credits.release(PageNumber(0), PAGE_BYTES),
                Err(flow_control::Error::InvalidInput)
            );
            credits.reserve(PageNumber(1), PAGE_BYTES).unwrap();
            assert!(!credits.can_reserve(PAGE_BYTES));
            assert_eq!(
                credits.reserve(PageNumber(2), 1),
                Err(flow_control::Error::Overloaded)
            );
            credits.issued(PageNumber(0)).unwrap();
            assert_eq!(
                credits.release(PageNumber(0), 1),
                Err(flow_control::Error::InvalidInput)
            );
            credits.release(PageNumber(0), PAGE_BYTES).unwrap();
            assert_eq!(
                credits.release(PageNumber(0), PAGE_BYTES),
                Err(flow_control::Error::InvalidInput)
            );
            assert!(credits.can_reserve(PAGE_BYTES));
        }
        fn stream(
            f: &super::Fixture,
            metadata: &ObjectMetadata,
            range: ResolvedRange,
        ) -> RangeStream {
            f.open(
                metadata,
                range,
                RequestScope::host(
                    crate::model::RequestId([1; 16]),
                    Instant::now() + Duration::from_secs(60),
                )
                .unwrap(),
            )
        }
        #[test]
        fn partial_final_page_uses_exact_bytes_and_completion_does_not_require_release() {
            let env = racer_io::Env::host();
            let f =
                super::Fixture::new(&env, crate::test_support::cluster::config(false).limits, 2);
            let mut metadata = super::metadata();
            metadata.length = PAGE_BYTES + 5;
            let range = crate::model::ByteRange::From(PAGE_BYTES - 3)
                .resolve(metadata.length)
                .unwrap();
            let mut reader = stream(&f, &metadata, range);
            reader.configure_subscription(2, PAGE_BYTES).unwrap();
            for number in 0..2 {
                reader.inject(TestSlot::Ready(Ok(super::page_result(
                    &f.admission,
                    &metadata,
                    number,
                ))));
            }
            let first = futures::executor::block_on(reader.next_slice())
                .unwrap()
                .unwrap();
            assert_eq!(first.slice().length, 3);
            let second = futures::executor::block_on(reader.next_slice())
                .unwrap()
                .unwrap();
            assert_eq!(second.slice().length, 5);
            assert!(
                futures::executor::block_on(reader.next_slice())
                    .unwrap()
                    .is_none()
            );
            assert!(!reader.credits.as_ref().unwrap().is_empty());
            assert_eq!(
                reader.release_page(PageNumber(0), 5),
                Err(Error::InvalidRequest)
            );
            reader.release_page(PageNumber(0), 3).unwrap();
            assert_eq!(
                reader.release_page(PageNumber(0), 3),
                Err(Error::InvalidRequest)
            );
            assert_eq!(
                reader.release_page(PageNumber(1), 3),
                Err(Error::InvalidRequest)
            );
            reader.release_page(PageNumber(1), 5).unwrap();
            assert!(reader.credits.as_ref().unwrap().is_empty());
        }
        #[test]
        fn credit_boundaries_and_invalid_transitions_preserve_request_errors() {
            let env = racer_io::Env::host();
            let f =
                super::Fixture::new(&env, crate::test_support::cluster::config(false).limits, 2);
            let mut metadata = super::metadata();
            metadata.length = PAGE_BYTES;
            let range = crate::model::ByteRange::From(0)
                .resolve(PAGE_BYTES)
                .unwrap();
            for (pages, bytes) in [(1, PAGE_BYTES), (64, 64 * PAGE_BYTES)] {
                let mut reader = stream(&f, &metadata, range);
                assert_eq!(
                    reader.release_page(PageNumber(0), PAGE_BYTES as u32),
                    Err(Error::InvalidRequest)
                );
                reader.configure_subscription(pages, bytes).unwrap();
                reader.inject(TestSlot::Ready(Ok(super::page_result(
                    &f.admission,
                    &metadata,
                    0,
                ))));
                assert_eq!(
                    reader.configure_subscription(pages, bytes),
                    Err(Error::InvalidRequest)
                );
                assert_eq!(
                    reader.release_page(PageNumber(0), PAGE_BYTES as u32),
                    Err(Error::InvalidRequest)
                );
                let lease = futures::executor::block_on(reader.next_slice())
                    .unwrap()
                    .unwrap();
                assert_eq!(lease.slice().page, PageNumber(0));
                reader
                    .release_page(PageNumber(0), PAGE_BYTES as u32)
                    .unwrap();
                assert_eq!(
                    reader.release_page(PageNumber(0), PAGE_BYTES as u32),
                    Err(Error::InvalidRequest)
                );
            }
        }
        #[test]
        fn small_page_credits_are_bounded_by_the_range_page_size() {
            let env = racer_io::Env::host();
            let f =
                super::Fixture::new(&env, crate::test_support::cluster::config(false).limits, 1);
            let size = racer_wire::object::PageSize::new(64 << 10).unwrap();
            let metadata = super::metadata();
            let range = crate::model::ByteRange::From(0)
                .resolve_paged(1, size)
                .unwrap();
            // One small page of credit is enough; less is not.
            let mut reader = stream(&f, &metadata, range);
            assert_eq!(
                reader.configure_subscription(1, size.get() - 1),
                Err(Error::InvalidRequest)
            );
            reader.configure_subscription(1, size.get()).unwrap();
            drop(reader);
            // Credits sized for the largest page stay accepted.
            let mut reader = stream(&f, &metadata, range);
            reader.configure_subscription(4, 4 * PAGE_BYTES).unwrap();
        }
        #[test]
        fn pages_cut_at_another_page_size_are_never_delivered() {
            let env = racer_io::Env::host();
            let f =
                super::Fixture::new(&env, crate::test_support::cluster::config(false).limits, 1);
            let small = racer_wire::object::PageSize::new(64 << 10).unwrap();
            let mut metadata = super::metadata();
            metadata.length = 2 * PAGE_BYTES;
            let scope = || {
                RequestScope::host(
                    crate::model::RequestId([1; 16]),
                    Instant::now() + Duration::from_secs(60),
                )
                .unwrap()
            };
            // A small page 1 holds object bytes 64 KiB onward; a default-size
            // range wants page 1 to hold bytes 16 MiB onward.
            let range = crate::model::ByteRange::From(PAGE_BYTES)
                .resolve(metadata.length)
                .unwrap();
            let mut reader = f.open(&metadata, range, scope());
            reader.configure_subscription(1, PAGE_BYTES).unwrap();
            reader.inject(TestSlot::Ready(Ok(super::page_result_sized(
                &f.admission,
                &metadata,
                1,
                small,
            ))));
            assert_eq!(
                futures::executor::block_on(reader.next_slice()).err(),
                Some(Error::CorruptRecord)
            );
            drop(reader);
            // A default-size page is equally foreign to a small-page range.
            let range = crate::model::ByteRange::From(small.get())
                .resolve_paged(metadata.length, small)
                .unwrap();
            let mut reader = f.open(&metadata, range, scope());
            reader.configure_subscription(1, PAGE_BYTES).unwrap();
            reader.inject(TestSlot::Ready(Ok(super::page_result(
                &f.admission,
                &metadata,
                1,
            ))));
            assert_eq!(
                futures::executor::block_on(reader.next_slice()).err(),
                Some(Error::CorruptRecord)
            );
            drop(reader);
            // The same small page is delivered whole to a range cut at its size.
            let mut reader = f.open(&metadata, range, scope());
            reader.configure_subscription(1, PAGE_BYTES).unwrap();
            reader.inject(TestSlot::Ready(Ok(super::page_result_sized(
                &f.admission,
                &metadata,
                1,
                small,
            ))));
            let delivered = futures::executor::block_on(reader.next_slice())
                .unwrap()
                .unwrap();
            assert_eq!(delivered.slice().page, PageNumber(1));
            assert_eq!(u64::from(delivered.slice().length), small.get());
        }
        #[test]
        fn invalid_credit_contracts_never_admit_demand() {
            let env = racer_io::Env::host();
            let f =
                super::Fixture::new(&env, crate::test_support::cluster::config(false).limits, 1);
            let metadata = super::metadata();
            let range = crate::model::ByteRange::From(0).resolve(1).unwrap();
            for (pages, bytes) in [
                (0, PAGE_BYTES),
                (65, PAGE_BYTES),
                (1, 0),
                (1, PAGE_BYTES - 1),
                (1, 64 * PAGE_BYTES + 1),
                (1, 65 * PAGE_BYTES),
            ] {
                let mut reader = stream(&f, &metadata, range);
                assert_eq!(
                    reader.configure_subscription(pages, bytes),
                    Err(Error::InvalidRequest)
                );
                assert!(reader.credits.is_none());
            }
            let mut credits = Window::new(1, PAGE_BYTES, PAGE_BYTES).unwrap();
            assert_eq!(
                credits.reserve(PageNumber(0), 0),
                Err(flow_control::Error::InvalidInput)
            );
            assert_eq!(
                credits.reserve(PageNumber(0), PAGE_BYTES + 1),
                Err(flow_control::Error::InvalidInput)
            );
            assert_eq!(
                credits.issued(PageNumber(0)),
                Err(flow_control::Error::InvalidInput)
            );
        }
    }
}
