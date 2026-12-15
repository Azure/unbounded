//! Reconcile exact Racer keys and Azure prefixes through the ordinary page owners. The
//! coordinator keeps the listing locally; only its digest goes to Kubernetes.

use super::Priority;
use super::registry::{Batch, Resolution, UnitContext, UnitOutcome};
use super::service::{Prefetch, dispatch, resolve};
use crate::control::Snapshot;
use crate::error::{Error, Result};
use crate::model::{
    CacheKey, ContentType, ObjectId, ObjectVersion, PageId, StrongEtag, VersionMetadata,
};
use crate::origin::azure::{AzureNode, AzureTokenSource, identity, request, tokens::AzureTokens};
use crate::peer::protocol::PrefillPin;
use crate::read::Coordinator;
use crate::remote::{DnsResolver, RemoteEndpoint, SmallRequest, exchange_small};
use crate::runtime::Reactor;
use crate::store::page_table::PageTable;
use racer_authority::prefill::{Job, PrefillKey, Prefills, Progress};
use racer_wire::control::{CacheId, OriginDefinition};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};
use zeroize::Zeroizing;

// Reserve up to 128 MiB for one listing beside at most 128 MiB of existing
// manifests. A completed listing gives back its unused reservation before fill.
const MAX_MANIFEST_CHARGE: usize = 128 << 20;

enum Slot {
    Listing,
    Filling(usize),
    Idle(Manifest),
}

fn idle_budget(slots: &BTreeMap<String, Slot>) -> Option<usize> {
    let mut remaining = MAX_MANIFEST_CHARGE;
    for slot in slots.values() {
        match slot {
            Slot::Listing => return None,
            Slot::Filling(charge) => remaining = remaining.checked_sub(*charge)?,
            Slot::Idle(_) => (),
        }
    }
    Some(remaining)
}

fn reserve_listing(slots: &mut BTreeMap<String, Slot>, uid: &str) -> bool {
    let Some(mut remaining) = idle_budget(slots) else {
        return false;
    };
    slots.retain(|_, slot| {
        if let Slot::Idle(manifest) = slot {
            let Some(left) = remaining.checked_sub(manifest.charge) else {
                return false;
            };
            remaining = left;
        }
        true
    });
    slots.insert(uid.to_owned(), Slot::Listing);
    true
}

pub(crate) struct Worker {
    desired: Arc<Prefills>,
    next: Instant,
    deferred: Option<String>,
    deferred_verification: Option<String>,
    listings: Rc<RefCell<BTreeMap<String, Slot>>>,
    handing_off: Rc<Cell<bool>>,
}

impl Worker {
    pub fn new(desired: Arc<Prefills>, next: Instant) -> Self {
        Self {
            desired,
            next,
            deferred: None,
            deferred_verification: None,
            listings: Default::default(),
            handing_off: Default::default(),
        }
    }

    pub fn due(&mut self, now: Instant) -> bool {
        if now < self.next || !self.desired.listed() {
            return false;
        }
        self.next = now + Duration::from_secs(5);
        true
    }

    pub fn pin_floor(&self, uid: &str, sequence: u64) -> Option<(CacheId, u64)> {
        self.desired
            .pin_floor(uid, sequence)
            .map(|(cache, floor)| (CacheId(cache), floor))
    }

    /// A full worker may need to evict a moved page before the whole prefill can be Ready.
    pub fn handoff(&self, sequence: u64, index: &Rc<PageTable>, local: &Rc<Coordinator>) {
        if self.handing_off.get() {
            return;
        }
        let Ok(permit) = local.drivers().reserve() else {
            return;
        };
        let pins = index.stale_pins(sequence);
        if pins.is_empty() {
            return;
        }
        let running = self.handing_off.clone();
        running.set(true);
        let desired = self.desired.clone();
        let index = index.clone();
        let local = local.clone();
        permit.submit_detached(Box::pin(async move {
            futures::future::join_all(pins.iter().map(|(uid, page)| {
                handoff_page(&local, &index, page, uid, sequence, || {
                    desired.assigned(uid, &page.version.object.cache.0, sequence)
                })
            }))
            .await;
            running.set(false);
        }));
    }

    pub fn run(
        &mut self,
        snapshot: &Snapshot,
        local: &Rc<Coordinator>,
        azure: &AzureNode,
        reactor: &Rc<Reactor>,
    ) {
        let jobs = self.desired.jobs();
        // An unassigned job still owns its reservation until its driver exits.
        self.listings.borrow_mut().retain(|uid, slot| {
            !matches!(slot, Slot::Idle(_)) || jobs.binary_search_by(|j| j.uid.cmp(uid)).is_ok()
        });
        // While a listing spans sweeps, rotate cached verifications without
        // losing the next uncached job's place in line.
        let can_list = idle_budget(&self.listings.borrow()).is_some();
        let cursor = if can_list {
            &mut self.deferred
        } else {
            &mut self.deferred_verification
        };
        let mut waiting = None;
        sweep(cursor, jobs, |job| {
            if job.sequence != snapshot.sequence.0 {
                return None;
            }
            let mut slots = self.listings.borrow_mut();
            match slots.get(&job.uid) {
                Some(Slot::Idle(_)) => (),
                None if can_list && waiting.is_none() => (),
                _ => return None,
            }
            let cache = CacheId(job.cache.clone());
            let origin = snapshot.caches.find(&cache)?.origin.clone();
            let Ok(permit) = local.drivers().reserve() else {
                return Some(job.uid);
            };
            let cached = match slots.remove(&job.uid) {
                Some(Slot::Idle(manifest)) => {
                    slots.insert(job.uid.clone(), Slot::Filling(manifest.charge));
                    Some(manifest)
                }
                _ if !reserve_listing(&mut slots, &job.uid) => {
                    waiting = Some(job.uid);
                    return None;
                }
                _ => None,
            };
            let listings = self.listings.clone();
            let desired = self.desired.clone();
            let local = local.clone();
            let azure = azure.clone();
            let reactor = reactor.clone();
            permit.submit_detached(Box::pin(async move {
                let mut manifest = match cached {
                    Some(manifest) => manifest,
                    None => match build_manifest(
                        &job,
                        &desired,
                        &local,
                        origin.as_ref(),
                        &azure,
                        &reactor,
                    )
                    .await
                    {
                        Ok(manifest) => {
                            listings
                                .borrow_mut()
                                .insert(job.uid.clone(), Slot::Filling(manifest.charge));
                            manifest
                        }
                        Err(reason) => {
                            desired.update(
                                &job,
                                Progress {
                                    reason,
                                    ..Default::default()
                                },
                            );
                            listings.borrow_mut().remove(&job.uid);
                            return;
                        }
                    },
                };
                manifest.fill(&job, &desired, &local).await;
                listings.borrow_mut().insert(job.uid, Slot::Idle(manifest));
            }));
            None
        });
        if waiting.is_some() {
            *cursor = waiting;
        }
    }
}

pub(crate) async fn handoff_page(
    local: &Coordinator,
    index: &PageTable,
    page: &PageId,
    uid: &str,
    sequence: u64,
    assigned: impl Fn() -> bool,
) {
    let cache = &page.version.object.cache;
    let current = || {
        local
            .cache_membership(cache)
            .is_ok_and(|(_, seq)| seq == sequence)
            && assigned()
    };
    if !current() {
        return;
    }
    let Ok(Some(entry)) = index.lookup(page) else {
        return;
    };
    // Only the coordinator has the origin context. A resident peer can renew
    // the pin without it; a failed fill leaves this hold for the next sweep.
    let batch = Batch {
        dispatcher: (cache.clone(), uid.into()),
        priority: Priority::Normal,
        metadata: entry.metadata,
        context: Arc::new(UnitContext {
            metadata: None,
            authorization: None,
        }),
        pages: vec![page.number.0],
    };
    let pin = PrefillPin {
        uid: uid.into(),
        sequence,
        resident_only: true,
    };
    if let [(_, UnitOutcome::Resident, Some(owner))] =
        dispatch(local, batch, Some(pin)).await.as_slice()
        && *owner != local.local_node()
        && current()
    {
        index.release_stale_pin(page, uid, sequence);
    }
}

fn sweep(
    deferred: &mut Option<String>,
    mut jobs: Vec<Job>,
    visit: impl FnMut(Job) -> Option<String>,
) {
    // Jobs arrive in UID order. Resume at the first deferred UID or its successor if deleted.
    if let Some(uid) = deferred.as_ref() {
        let start = jobs.partition_point(|job| job.uid < *uid);
        jobs.rotate_left(start);
    }
    *deferred = jobs.into_iter().find_map(visit);
}

#[derive(Default)]
struct Manifest {
    blobs: BTreeMap<CacheKey, (Option<String>, VersionMetadata)>,
    charge: usize,
    bytes: u64,
    hash: String,
    ready_for: Option<(u64, u64)>,
}

fn record_page(
    ready_for: &mut Option<(u64, u64)>,
    progress: &mut Progress,
    outcome: UnitOutcome,
    bytes: u64,
) -> bool {
    // A successful repair still means the previous pass lost residency.
    if outcome != UnitOutcome::Resident {
        *ready_for = None;
    }
    if matches!(outcome, UnitOutcome::Resident | UnitOutcome::Admitted) {
        progress.resident_bytes += bytes;
        true
    } else {
        progress.reason = "FillFailed";
        false
    }
}

impl Manifest {
    fn insert(&mut self, identity: Option<String>, metadata: VersionMetadata) -> Result<()> {
        use std::collections::btree_map::Entry;
        match self.blobs.entry(metadata.version.object.key) {
            Entry::Vacant(slot) => {
                slot.insert((identity, metadata));
            }
            Entry::Occupied(slot) if slot.get().1 != metadata => return Err(Error::InvalidRequest),
            Entry::Occupied(_) => (),
        }
        Ok(())
    }

    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.charge += bytes;
        if self.charge > MAX_MANIFEST_CHARGE {
            return Err(Error::InvalidRequest);
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let mut hash = Sha256::new();
        for (_, metadata) in self.blobs.values() {
            hash.update(metadata.version.object.key.0);
            hash.update(metadata.version.etag.as_bytes());
            hash.update(metadata.length.to_be_bytes());
            self.bytes = self
                .bytes
                .checked_add(metadata.length)
                .filter(|&n| n <= i64::MAX as u64)
                .ok_or(Error::InvalidRequest)?;
        }
        self.hash = format!("{:x}", hash.finalize());
        Ok(())
    }

    fn begin_pass(&mut self, assignment: (u64, u64)) {
        if self.ready_for != Some(assignment) {
            self.ready_for = None;
        }
    }

    async fn fill(&mut self, job: &Job, desired: &Prefills, local: &Coordinator) {
        let assignment = (job.sequence, job.capacity);
        self.begin_pass(assignment);
        if !job.manifest.is_empty() && job.manifest != self.hash {
            desired.update(
                job,
                Progress {
                    reason: "ManifestChanged",
                    ..Default::default()
                },
            );
            return;
        }
        let mut progress = Progress {
            reason: "Filling",
            manifest: self.hash.clone(),
            total_blobs: self.blobs.len() as u64,
            total_bytes: self.bytes,
            ..Default::default()
        };
        if self.blobs.is_empty() {
            progress.reason = "NoMatches";
            desired.update(job, progress);
            return;
        }
        if self.bytes > job.capacity {
            progress.reason = "InsufficientCapacity";
            desired.update(job, progress);
            return;
        }
        let Ok(size) = local.page_size() else { return };
        let size = size.get();
        let width = (local
            .prefetch_directory()
            .prefetch
            .config()
            .concurrent_fills as usize)
            .clamp(1, racer_core::prefetch::MAX_OPERATION_PAGES) as u64;
        if self.ready_for.is_none() && !desired.update(job, progress.clone()) {
            return;
        }
        for (identity, metadata) in self.blobs.values() {
            let pages = metadata.length.div_ceil(size);
            let context = Arc::new(UnitContext {
                metadata: identity.clone(),
                authorization: None,
            });
            let mut complete = true;
            let mut start = 0;
            while start < pages {
                if !desired.current(job) {
                    return;
                }
                let end = (start + width).min(pages);
                let batch = Batch {
                    dispatcher: (metadata.version.object.cache.clone(), job.uid.clone()),
                    priority: Priority::Normal,
                    metadata: metadata.clone(),
                    context: context.clone(),
                    pages: (start..end).collect(),
                };
                let pin = PrefillPin {
                    uid: job.uid.clone(),
                    sequence: job.sequence,
                    resident_only: false,
                };
                for (key, result, _) in dispatch(local, batch, Some(pin)).await {
                    let bytes = (metadata.length - key.page * size).min(size);
                    complete &= record_page(&mut self.ready_for, &mut progress, result, bytes);
                }
                start = end;
                if self.ready_for.is_none() && !desired.update(job, progress.clone()) {
                    return;
                }
                // Local probes can complete synchronously for every page in a batch.
                racer_io::exec::yield_now().await;
            }
            progress.resident_blobs += u64::from(complete);
        }
        if progress.resident_blobs == progress.total_blobs && progress.resident_bytes == self.bytes
        {
            self.ready_for = Some(assignment);
            progress.reason = "Resident";
        } else {
            self.ready_for = None;
        }
        desired.update(job, progress);
    }
}

pub(crate) async fn resolve_keys(
    local: &Coordinator,
    cache: &CacheId,
    keys: &[PrefillKey],
) -> Result<Vec<(Option<String>, VersionMetadata)>> {
    let (membership, _) = local.cache_membership(cache)?;
    let refs = keys
        .iter()
        .map(|k| {
            Ok(super::api::Ref {
                key: CacheKey::parse_hex(k.key.as_bytes())?,
                metadata: k.metadata.clone(),
                etag: None,
                offset: 0,
                length: None,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let resolved = resolve(local, cache, &membership, &refs, None).await;
    refs.into_iter()
        .zip(resolved)
        .map(|(r, result)| match result {
            Resolution::Version(version) => Ok((r.metadata, version)),
            Resolution::Failed(_) => Err(Error::Unavailable),
        })
        .collect()
}

async fn build_manifest(
    job: &Job,
    desired: &Prefills,
    local: &Coordinator,
    origin: Option<&OriginDefinition>,
    azure: &AzureNode,
    reactor: &Rc<Reactor>,
) -> std::result::Result<Manifest, &'static str> {
    let mut manifest = if job.prefixes.is_empty() {
        Manifest::default()
    } else {
        list(
            job,
            || desired.current(job),
            origin.ok_or("UnsupportedPrefixes")?,
            azure,
            reactor,
            &local.prefetch_directory().prefetch,
        )
        .await
        .map_err(|_| "ListingFailed")?
    };
    if !job.keys.is_empty() {
        let cache = CacheId(job.cache.clone());
        let keys = resolve_keys(local, &cache, &job.keys)
            .await
            .map_err(|_| "KeyResolutionFailed")?;
        for (identity, metadata) in keys {
            let bytes = identity.as_ref().map_or(0, String::capacity)
                + cache.0.len()
                + 512
                + metadata.version.etag.as_bytes().len()
                + metadata
                    .content_type
                    .as_ref()
                    .map_or(0, |t| t.as_bytes().len());
            manifest.charge(bytes).map_err(|_| "ManifestTooLarge")?;
            manifest
                .insert(identity, metadata)
                .map_err(|_| "ManifestChanged")?;
        }
    }
    manifest.finish().map_err(|_| "ManifestTooLarge")?;
    Ok(manifest)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Listing {
    blobs: Blobs,
    next_marker: String,
}

#[derive(Deserialize)]
struct Blobs {
    #[serde(rename = "Blob", default)]
    items: Vec<Blob>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Blob {
    name: Name,
    properties: Properties,
}

#[derive(Deserialize)]
struct Name {
    #[serde(rename = "@Encoded", default)]
    encoded: bool,
    #[serde(rename = "$text")]
    text: String,
}

#[derive(Deserialize)]
struct Properties {
    #[serde(rename = "Etag", alias = "ETag")]
    etag: String,
    #[serde(rename = "Content-Length")]
    length: u64,
    #[serde(rename = "Content-Type")]
    content_type: Option<String>,
    #[serde(rename = "BlobType")]
    kind: String,
}

fn append(
    manifest: &mut Manifest,
    cache: &CacheId,
    container: &str,
    prefix: &str,
    xml: &[u8],
) -> Result<String> {
    manifest.charge(xml.len())?;
    let listing: Listing = quick_xml::de::from_reader(xml).map_err(|_| Error::InvalidRequest)?;
    for blob in listing.blobs.items {
        let p = blob.properties;
        if blob.name.encoded || !blob.name.text.starts_with(prefix) || p.kind != "BlockBlob" {
            return Err(Error::InvalidRequest);
        }
        let (raw, key) = identity::canonical(container, &blob.name.text, "")?;
        // XML covers the ETag and content type. Also charge the expanded
        // identity, cache ID and space for partially filled tree nodes.
        manifest.charge(raw.capacity() + cache.0.len() + 512)?;
        let identity = String::from_utf8(raw).map_err(|_| Error::InvalidRequest)?;
        let quoted = if p.etag.starts_with('"') {
            p.etag
        } else {
            format!("\"{}\"", p.etag)
        };
        let etag = StrongEtag::parse(quoted.as_bytes())?;
        let content_type = p
            .content_type
            .map(|s| ContentType::parse(s.as_bytes()))
            .transpose()?;
        let version = ObjectVersion {
            object: ObjectId {
                cache: cache.clone(),
                key,
            },
            etag,
        };
        let metadata = VersionMetadata {
            version,
            length: p.length,
            content_type,
        };
        manifest.insert(Some(identity), metadata)?;
    }
    Ok(listing.next_marker)
}

async fn list(
    job: &Job,
    current: impl Fn() -> bool,
    origin: &OriginDefinition,
    azure: &AzureNode,
    reactor: &Rc<Reactor>,
    prefetch: &Prefetch,
) -> Result<Manifest> {
    let cache = CacheId(job.cache.clone());
    let url = &origin.azure.container_url;
    let endpoint = if url.scheme_is_https() {
        RemoteEndpoint::https(url.host(), url.port(), azure.trust.config()?)?
    } else {
        RemoteEndpoint::http(url.host(), url.port())?
    };
    let dns = DnsResolver::new(reactor.clone());
    let tokens = AzureTokens::new(azure.tokens.clone(), reactor.clone());
    let credential = &origin.azure.credential;
    let mut manifest = Manifest {
        // Include fixed overhead even for empty listings.
        charge: 2048,
        ..Default::default()
    };
    let mut remaining = 64 * 1024 * 1024usize;
    let mut prefixes = job.prefixes.iter().collect::<Vec<_>>();
    prefixes.sort_unstable();
    prefixes.dedup_by(|next, prev| next.starts_with(prev.as_str()));
    for prefix in prefixes {
        let mut marker = String::new();
        loop {
            if !current() {
                return Err(Error::Unavailable);
            }
            let mut target = String::from("/");
            if let Some(account) = url.account_path() {
                target.push_str(account);
                target.push('/');
            }
            target.push_str(url.container());
            target.push_str("?restype=container&comp=list&maxresults=256&prefix=");
            request::query_escape(&mut target, prefix);
            if !marker.is_empty() {
                target.push_str("&marker=");
                request::query_escape(&mut target, &marker);
            }
            let _permit = azure
                .limits
                .acquire(&cache, origin.max_concurrent_requests)?;
            let scope = prefetch.scope(prefetch.now() + origin.request_timeout)?;
            let token = tokens.bearer(credential, &scope).await?;
            let date = request::http_date(
                scope
                    .clock()
                    .wall_now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
            );
            let mut headers = vec![
                (
                    "x-ms-version",
                    std::str::from_utf8(request::AZURE_SERVICE_VERSION).unwrap(),
                ),
                ("x-ms-date", &date),
            ];
            let bearer;
            if let Some(token) = &token {
                bearer = Zeroizing::new(format!(
                    "Bearer {}",
                    std::str::from_utf8(token.as_bytes()).map_err(|_| Error::InvalidRequest)?
                ));
                headers.push(("Authorization", bearer.as_str()));
            }
            let request = SmallRequest {
                method: "GET",
                target: &target,
                headers: &headers,
                body: &[],
            };
            let response =
                exchange_small(reactor, &dns, &endpoint, &request, 2 * 1024 * 1024, &scope).await?;
            if response.status == 401 {
                tokens.rejected(
                    credential,
                    response.header("WWW-Authenticate").map(str::as_bytes),
                    token.as_ref().map(|t| t.as_bytes()),
                );
            }
            if response.status != 200 {
                return Err(Error::Unavailable);
            }
            remaining = remaining
                .checked_sub(response.body.len())
                .ok_or(Error::InvalidRequest)?;
            let next = append(
                &mut manifest,
                &cache,
                url.container(),
                prefix,
                &response.body,
            )?;
            if next.is_empty() {
                break;
            }
            if next == marker {
                return Err(Error::InvalidRequest);
            }
            marker = next;
        }
    }
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"<EnumerationResults><Blobs><Blob><Name>v1/a &amp; b</Name>
        <Properties><Etag>0x42</Etag><Content-Length>9</Content-Length>
        <Content-Type>application/octet-stream</Content-Type><BlobType>BlockBlob</BlobType>
        </Properties></Blob></Blobs><NextMarker>a+b=</NextMarker></EnumerationResults>"#;

    #[test]
    fn listings_share_space_with_cached_and_running_manifests() {
        let idle = |charge| {
            Slot::Idle(Manifest {
                charge,
                ..Default::default()
            })
        };
        let mut slots = BTreeMap::from([
            ("cached".into(), idle(1024)),
            (
                "verifying".into(),
                Slot::Filling(MAX_MANIFEST_CHARGE - 1024),
            ),
        ]);
        assert!(reserve_listing(&mut slots, "first"));
        assert!(!reserve_listing(&mut slots, "next"));
        assert!(slots.contains_key("cached"));

        // The first listing has finished but its fill still owns the manifest.
        slots.insert("first".into(), Slot::Filling(2048));
        assert!(!reserve_listing(&mut slots, "next"));
        assert!(slots.contains_key("cached"));
        assert!(slots.contains_key("verifying"));
        slots.insert("first".into(), idle(2048));
        assert!(reserve_listing(&mut slots, "next"));
        assert!(!slots.contains_key("first"));
        assert!(slots.contains_key("verifying"));
    }

    #[test]
    fn parsed_blobs_must_fit_even_when_the_xml_fits() {
        let mut manifest = Manifest {
            charge: MAX_MANIFEST_CHARGE - XML.len(),
            ..Default::default()
        };
        let cache = CacheId("cache".into());
        assert!(append(&mut manifest, &cache, "data", "v", XML.as_bytes()).is_err());
        assert!(manifest.blobs.is_empty());
    }

    #[test]
    fn only_unchanged_ready_passes_suppress_progress() {
        for changed in [(2, 100), (1, 200)] {
            let mut manifest = Manifest {
                ready_for: Some((1, 100)),
                ..Default::default()
            };
            manifest.begin_pass((1, 100));
            assert_eq!(manifest.ready_for, Some((1, 100)));
            manifest.begin_pass(changed);
            assert_eq!(manifest.ready_for, None);
            manifest.begin_pass((1, 100));
            assert_eq!(manifest.ready_for, None);
        }
    }

    #[test]
    fn repairing_a_ready_prefill_resumes_partial_progress() {
        let mut ready_for = Some((1, 100));
        let mut progress = Progress {
            reason: "Filling",
            total_bytes: 100,
            ..Default::default()
        };
        let mut record = |outcome| {
            assert!(record_page(&mut ready_for, &mut progress, outcome, 25));
            ready_for
        };
        assert_eq!(record(UnitOutcome::Resident), Some((1, 100)));
        assert_eq!(record(UnitOutcome::Admitted), None);
        assert_eq!(record(UnitOutcome::Resident), None);
        assert_eq!(progress.reason, "Filling");
        assert_eq!(progress.resident_bytes, 75);
    }

    #[test]
    fn deferred_prefills_run_before_completed_jobs_repeat() {
        let mut deferred = None;
        for expected in [["a", "b"], ["c", "a"], ["b", "c"]] {
            let jobs = ["a", "b", "c"].map(|uid| Job {
                uid: uid.into(),
                cache: "cache".into(),
                sequence: 1,
                prefixes: vec![],
                keys: Default::default(),
                manifest: "hash".into(),
                capacity: 100,
            });
            let mut admitted = Vec::new();
            sweep(&mut deferred, jobs.into(), |job| {
                if admitted.len() == 2 {
                    return Some(job.uid);
                }
                admitted.push(job.uid);
                None
            });
            assert_eq!(admitted, expected);
        }
    }

    #[test]
    fn overlapping_listings_use_the_read_identity_and_count_once() {
        let cache = CacheId("cache".into());
        let mut manifest = Manifest::default();
        for prefix in ["v", "v1/"] {
            assert_eq!(
                append(&mut manifest, &cache, "data", prefix, XML.as_bytes()).unwrap(),
                "a+b="
            );
        }
        let last = b"<EnumerationResults><Blobs/><NextMarker/></EnumerationResults>";
        assert!(
            append(&mut manifest, &cache, "data", "v", last)
                .unwrap()
                .is_empty()
        );
        let (raw, key) = identity::canonical("data", "v1/a & b", "").unwrap();
        let (identity, metadata) = &manifest.blobs[&key];
        assert_eq!(identity.as_ref().unwrap().as_bytes(), raw);
        assert_eq!(metadata.version.etag.as_bytes(), b"\"0x42\"");
        // An explicit key can also select a blob under a listed prefix.
        manifest
            .insert(Some(String::from_utf8(raw).unwrap()), metadata.clone())
            .unwrap();
        manifest.finish().unwrap();
        assert_eq!(manifest.bytes, 9);
        assert_eq!(manifest.blobs.len(), 1);
    }

    #[test]
    fn follows_escaped_markers_and_skips_nested_prefixes() {
        use crate::test_support::enrollment::{drive, reactor};
        use racer_wire::control::{AzureContainerUrl, AzureCredential};
        let env = racer_io::Env::host();
        let Some(reactor) = reactor(&env) else { return };
        let (addr, _, server) = crate::remote::tests::serve(None, 2, |head, _| {
            assert!(head.starts_with(
                "GET /account/data?restype=container&comp=list&maxresults=256&prefix=v1%2F"
            ));
            let body = if head.contains("&marker=a%2Bb%3D") {
                XML.replace("a &amp; b", "c").replace("a+b=", "")
            } else {
                XML.to_owned()
            };
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        });
        let url = AzureContainerUrl::parse(&format!("http://{addr}/account/data")).unwrap();
        let origin = OriginDefinition::azure(url, AzureCredential::Anonymous);
        let job = Job {
            uid: "id".into(),
            cache: "cache".into(),
            sequence: 1,
            prefixes: vec!["v1/a".into(), "v1/".into()],
            keys: Default::default(),
            manifest: String::new(),
            capacity: 100,
        };
        let azure = AzureNode::unconfigured();
        let prefetch = Prefetch::new(racer_io::WorkerCtx::host());
        let mut manifest = drive(
            &reactor,
            Box::pin(list(&job, || true, &origin, &azure, &reactor, &prefetch)),
        )
        .unwrap();
        server.join().unwrap();
        manifest.finish().unwrap();
        assert_eq!(manifest.blobs.len(), 2);
        assert_eq!(manifest.bytes, 18);
    }

    #[test]
    fn malformed_or_changing_listings_cannot_complete() {
        let mut manifest = Manifest::default();
        let cache = CacheId("cache".into());
        append(&mut manifest, &cache, "data", "v", XML.as_bytes()).unwrap();
        for xml in [
            XML.replace("0x42", "0x43"),
            XML.replace("BlockBlob", "PageBlob"),
            "<bad/>".into(),
        ] {
            assert!(append(&mut manifest, &cache, "data", "v", xml.as_bytes()).is_err());
        }
    }
}
