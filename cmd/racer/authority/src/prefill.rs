//! The primary assigns one live pool Pod. Only that Pod reports progress,
//! fenced by the resource version that carried its assignment.

use crate::{
    annotations,
    kube::str_at,
    rt,
    rules::{
        election,
        members::{Ownership, select_pod},
        primary::Inventory,
        rails,
    },
    shared::Shared,
};
use racer_wire::control::{CacheMode, Publication};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    rc::Rc,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

const PATH: &str = "/apis/racer.unbounded-cloud.io/v1alpha1/clustercacheprefills";

#[derive(serde::Deserialize)]
pub struct PrefillKey {
    pub key: String,
    pub metadata: Option<String>,
}

#[derive(Clone)]
pub struct Job {
    pub uid: String,
    pub cache: String,
    pub sequence: u64,
    pub prefixes: Vec<String>,
    pub keys: Arc<[PrefillKey]>,
    pub manifest: String,
    pub capacity: u64,
}

#[derive(Default, Clone)]
pub struct Progress {
    pub reason: &'static str,
    pub manifest: String,
    pub total_blobs: u64,
    pub total_bytes: u64,
    pub resident_blobs: u64,
    pub resident_bytes: u64,
}

#[derive(Default)]
struct Entry {
    object: Value,
    assignment: Option<Value>,
    job: Option<Job>,
    progress: Option<Progress>,
}

#[derive(Default)]
pub struct Prefills(Mutex<BTreeMap<String, Entry>>, OnceLock<()>);

impl Prefills {
    /// Only a completed list can distinguish a deleted prefill from one we
    /// have not observed yet after restart.
    pub fn listed(&self) -> bool {
        self.1.get().is_some()
    }

    fn relist(&self, pod: &str, items: Vec<Value>) {
        let mut entries = self.0.lock().unwrap();
        let mut next = BTreeMap::new();
        for item in items {
            if let Some((uid, entry)) = entries.remove_entry(str_at(&item, &["metadata", "uid"])) {
                next.insert(uid, entry);
            }
            observe(&mut next, pod, item, false);
        }
        *entries = next;
        let _ = self.1.set(());
    }

    pub fn jobs(&self) -> Vec<Job> {
        self.0
            .lock()
            .unwrap()
            .values()
            .filter_map(|e| e.job.clone())
            .collect()
    }

    /// Keep old holds until status confirms every new owner has acknowledged.
    pub fn pin_floor(&self, uid: &str, sequence: u64) -> Option<(String, u64)> {
        let entries = self.0.lock().unwrap();
        let status = &entries.get(uid)?.object["status"];
        let cache = status["cacheUID"].as_str()?;
        let ready = status["sequence"] == sequence
            && status["conditions"].as_array().is_some_and(|conditions| {
                conditions
                    .iter()
                    .any(|c| c["type"] == "Ready" && c["status"] == "True")
            });
        Some((cache.to_owned(), if ready { sequence } else { 0 }))
    }

    pub fn assigned(&self, uid: &str, cache: &str, sequence: u64) -> bool {
        self.0.lock().unwrap().get(uid).is_some_and(|entry| {
            let status = &entry.object["status"];
            status["cacheUID"] == cache && status["sequence"] == sequence
        })
    }

    pub fn current(&self, job: &Job) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(&job.uid)
            .and_then(|entry| entry.job.as_ref())
            .is_some_and(|j| j.sequence == job.sequence)
    }

    pub fn update(&self, job: &Job, progress: Progress) -> bool {
        let mut entries = self.0.lock().unwrap();
        let Some(entry) = entries.get_mut(&job.uid) else {
            return false;
        };
        if entry
            .job
            .as_ref()
            .is_none_or(|j| j.sequence != job.sequence || j.capacity != job.capacity)
        {
            return false;
        }
        entry.progress = Some(progress);
        true
    }

    pub(crate) fn assign(&self, publication: &Publication, inv: &Inventory, ownership: &Ownership) {
        if self.0.lock().unwrap().is_empty() {
            return;
        }
        let mut by_node = BTreeMap::new();
        for pod in inv.pods.values() {
            by_node
                .entry(&pod.node_name)
                .or_insert_with(Vec::new)
                .push(pod.clone());
        }
        let mut pods = BTreeMap::new();
        for node in inv.nodes.values() {
            if let Some(group) = by_node.get(&node.name)
                && let Some((pod, _)) = select_pod(group, ownership, &node.name)
            {
                let capacity = pod
                    .annotations
                    .get(annotations::REPORT)
                    .and_then(|s| rails::parse_report(s).ok())
                    .map_or(0, |r| r.capacity_bytes);
                pods.insert(node.uid.as_str(), (pod.uid.clone(), capacity));
            }
        }
        for entry in self.0.lock().unwrap().values_mut() {
            entry.assignment = assignment(&entry.object, publication, &pods);
        }
    }
}

fn assignment(
    object: &Value,
    p: &Publication,
    pods: &BTreeMap<&str, (String, u64)>,
) -> Option<Value> {
    let old = &object["status"];
    let mut cache_uid = str_at(old, &["cacheUID"]);
    let mut coordinator = "";
    let mut capacity = 0u64;
    let reason = match p
        .caches
        .iter()
        .find(|c| object["spec"]["cacheName"] == c.name)
    {
        None => "CacheNotFound",
        Some(c) if !cache_uid.is_empty() && cache_uid != c.id.0 => "CacheRecreated",
        Some(c) => {
            cache_uid = &c.id.0;
            let pool = p.pools.iter().find(|pool| pool.caches.contains(&c.id))?;
            for (i, member) in p.members.iter().enumerate() {
                if pool
                    .members
                    .as_ref()
                    .is_some_and(|members| members.binary_search(&(i as u32)).is_err())
                {
                    continue;
                }
                if let Some((pod, bytes)) = pods.get(member.node.0.as_str()) {
                    if coordinator.is_empty() {
                        coordinator = pod;
                    }
                    capacity = capacity.saturating_add(*bytes);
                }
            }
            if c.mode != CacheMode::Cached {
                "Passthrough"
            } else if c.origin.is_none() && object["spec"]["prefixes"].is_array() {
                "UnsupportedPrefixes"
            } else if coordinator.is_empty() {
                "NoOwners"
            } else {
                "Pending"
            }
        }
    };
    if reason != "Pending" {
        coordinator = "";
    }
    let mut status = old.clone();
    status["cacheUID"] = json!(cache_uid);
    status["cacheCapacityBytes"] = json!(capacity.min(i64::MAX as u64));
    status["coordinatorPodUID"] = json!(coordinator);
    status["sequence"] = json!(p.sequence.0);
    if status == *old && (reason == "Pending" || old["conditions"][0]["reason"] == reason) {
        return None;
    }
    Some(with_progress(
        object,
        status,
        &Progress {
            reason,
            ..Default::default()
        },
    ))
}

fn with_progress(object: &Value, mut status: Value, progress: &Progress) -> Value {
    let ready = if progress.reason == "Resident" {
        "True"
    } else {
        "False"
    };
    let last = &object["status"]["conditions"][0];
    let transition = if last["status"] == ready {
        last["lastTransitionTime"].clone()
    } else {
        json!(election::now_micro(rt::wall_now()))
    };
    if !progress.manifest.is_empty() {
        status["manifestHash"] = json!(progress.manifest);
    }
    status["totalBlobs"] = json!(progress.total_blobs);
    status["totalBytes"] = json!(progress.total_bytes);
    status["residentBlobs"] = json!(progress.resident_blobs);
    status["residentBytes"] = json!(progress.resident_bytes);
    status["conditions"] = json!([{"type":"Ready", "status":ready, "reason":progress.reason,
        "message":"", "observedGeneration":object["metadata"]["generation"], "lastTransitionTime":transition}]);
    status
}

fn observe(entries: &mut BTreeMap<String, Entry>, pod: &str, object: Value, deleted: bool) {
    let uid = str_at(&object, &["metadata", "uid"]);
    if deleted {
        entries.remove(uid);
        return;
    }
    let entry = entries.entry(uid.into()).or_default();
    let status = &object["status"];
    let job = (status["coordinatorPodUID"] == pod).then(|| Job {
        uid: uid.into(),
        cache: str_at(status, &["cacheUID"]).into(),
        sequence: status["sequence"].as_u64().unwrap_or_default(),
        prefixes: serde_json::from_value(object["spec"]["prefixes"].clone()).unwrap_or_default(),
        keys: serde_json::from_value::<Vec<PrefillKey>>(object["spec"]["keys"].clone())
            .unwrap_or_default()
            .into(),
        manifest: str_at(status, &["manifestHash"]).into(),
        capacity: status["cacheCapacityBytes"].as_u64().unwrap_or_default(),
    });
    let assignment = |j: &Job| (j.sequence, j.capacity);
    if job.as_ref().map(assignment) != entry.job.as_ref().map(assignment) {
        entry.progress = None;
    }
    entry.job = job;
    entry.assignment = None;
    entry.object = object;
}

pub(crate) async fn watch(shared: Rc<Shared>) {
    let pod = &shared.config.pod_uid;
    loop {
        if let Ok((items, rv)) = shared.api.list(PATH, "").await {
            shared.prefills.relist(pod, items);
            if let Ok(mut watch) = shared.api.watch(PATH, "", &rv).await {
                while let Ok(Some(event)) = watch.next().await {
                    if event.kind != "BOOKMARK" {
                        observe(
                            &mut shared.prefills.0.lock().unwrap(),
                            pod,
                            event.object,
                            event.kind == "DELETED",
                        );
                    }
                }
            }
        }
        rt::sleep(Duration::from_secs(5)).await;
    }
}

pub(crate) async fn report(shared: Rc<Shared>) {
    loop {
        rt::sleep(Duration::from_secs(2)).await;
        let primary = shared.primary_term(rt::now()).is_some();
        let patch = |entry: &Entry| {
            let obj = &entry.object;
            let status = match &entry.assignment {
                Some(status) if primary => status.clone(),
                _ => with_progress(obj, obj["status"].clone(), entry.progress.as_ref()?),
            };
            if status == obj["status"] {
                return None;
            }
            let meta = &obj["metadata"];
            let path = format!("{PATH}/{}/status", str_at(meta, &["name"]));
            let body = json!({
                "metadata": {"uid": meta["uid"], "resourceVersion": meta["resourceVersion"]},
                "status": status,
            });
            Some((path, body))
        };
        let patches: Vec<_> = shared
            .prefills
            .0
            .lock()
            .unwrap()
            .values()
            .filter_map(patch)
            .collect();
        for (path, patch) in patches {
            if let Err(error) = shared.api.merge_patch(&path, &patch).await {
                eprintln!("racer: patch {path} failed: {error:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_list_authorizes_sweeping_restored_pins_only_after_startup() {
        let prefills = Prefills::default();
        assert!(!prefills.listed());
        prefills.relist("pod", vec![]);
        assert!(prefills.listed());
        assert_eq!(prefills.pin_floor("deleted", 1), None);
    }

    #[test]
    fn self_deployed_origins_accept_keys_but_cannot_expand_prefixes() {
        let (inv, ownership, image) = crate::rules::primary::tests::prefill_pool();
        let mut publication = (*image.publication).clone();
        publication.caches[0].origin = None;
        let prefills = Prefills::default();
        let pod = &inv.pods["1"].uid;
        let mut object = json!({"metadata":{"uid":"id", "generation":1},
            "spec":{"cacheName":"c1", "keys":[{"key":"a".repeat(64), "metadata":"weights"}]}});
        prefills.relist(pod, vec![object.clone()]);
        prefills.assign(&publication, &inv, &ownership);
        object["status"] = prefills.0.lock().unwrap()["id"].assignment.clone().unwrap();
        assert_eq!(object["status"]["coordinatorPodUID"], *pod);
        prefills.relist(pod, vec![object.clone()]);
        let job = prefills.jobs().pop().unwrap();
        assert!(job.prefixes.is_empty());
        assert_eq!(job.keys[0].metadata.as_deref(), Some("weights"));
        object["spec"]["prefixes"] = json!(["v1/"]);
        prefills.relist(pod, vec![object]);
        prefills.assign(&publication, &inv, &ownership);
        let status = prefills.0.lock().unwrap()["id"].assignment.clone().unwrap();
        assert_eq!(status["coordinatorPodUID"], "");
        assert_eq!(status["conditions"][0]["reason"], "UnsupportedPrefixes");
    }

    #[test]
    fn assign_only_pool_capacity_and_fence_old_progress() {
        let (inv, ownership, image) = crate::rules::primary::tests::prefill_pool();
        let prefills = Prefills::default();
        let pod = &inv.pods["1"].uid;
        let mut object = json!({"metadata":{"uid":"id", "generation":1}, "spec":{"cacheName":"c1", "prefixes":["v1/"]}});
        prefills.relist(pod, vec![object.clone()]);
        assert!(prefills.listed());
        prefills.assign(&image.publication, &inv, &ownership);
        let status = prefills.0.lock().unwrap()["id"].assignment.clone().unwrap();
        assert_eq!(status["coordinatorPodUID"], *pod);
        assert_eq!(status["cacheCapacityBytes"], 500);
        assert_eq!(status["conditions"][0]["status"], "False");
        object["status"] = status;
        observe(&mut prefills.0.lock().unwrap(), pod, object.clone(), false);
        let job = prefills.jobs().pop().unwrap();
        let done = Progress {
            reason: "Resident",
            manifest: "hash".into(),
            total_bytes: 41,
            resident_bytes: 41,
            total_blobs: 1,
            resident_blobs: 1,
        };
        assert!(prefills.update(&job, done.clone()));
        assert!(prefills.assigned("id", &job.cache, job.sequence));
        assert_eq!(prefills.pin_floor("id", job.sequence).unwrap().1, 0);
        object["status"] = with_progress(&object, object["status"].clone(), &done);
        assert_eq!(object["status"]["conditions"][0]["status"], "True");
        observe(&mut prefills.0.lock().unwrap(), pod, object.clone(), false);
        assert_eq!(
            prefills.pin_floor("id", job.sequence),
            Some((job.cache.clone(), job.sequence))
        );
        assert_eq!(prefills.pin_floor("id", job.sequence + 1).unwrap().1, 0);
        prefills.assign(&image.publication, &inv, &ownership);
        assert!(prefills.0.lock().unwrap()["id"].assignment.is_none());
        let mut changed = (*image.publication).clone();
        changed.sequence.0 += 1;
        prefills.assign(&changed, &inv, &ownership);
        object["status"] = prefills.0.lock().unwrap()["id"].assignment.clone().unwrap();
        assert_eq!(object["status"]["conditions"][0]["status"], "False");
        assert_eq!(object["status"]["manifestHash"], "hash");
        observe(&mut prefills.0.lock().unwrap(), pod, object.clone(), false);
        assert!(!prefills.assigned("id", &job.cache, job.sequence));
        assert_eq!(prefills.pin_floor("id", changed.sequence.0).unwrap().1, 0);
        assert!(!prefills.update(&job, done));
        observe(&mut prefills.0.lock().unwrap(), pod, object, true);
        assert!(prefills.pin_floor("id", job.sequence).is_none());
    }
}
