//! The buildkitd of each build namespace: applied when a run starts and scaled to zero when the
//! namespace has been idle a while, or sooner when a run waits for the room it takes. Its objects
//! name the namespace as their owner, so Kubernetes garbage collection deletes them with the
//! namespace.
//!
//! The objects are [`zeabur_builder_jobspec::buildkitd`]'s, applied with server-side apply.
//! Scaling down goes through the `scale` subresource; the next apply takes `replicas` back. The
//! daemon is a cache: a running `StatefulSet` whose spec differs from the one wanted, such as a new
//! cache size, storage class, build node or build limits, keeps running as it is. Once it has
//! scaled to zero, the next wake deletes it with its cache and creates it again. A new registry CA
//! is the exception: it is outside the spec hash, so the apply rolls the running Pod at once.
//!
//! The cache must not keep a build waiting. When the cache's volume ties the daemon to nodes
//! without room and another node has room, the daemon is deleted with its cache and created again
//! there ([`move_away`]).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::api::autoscaling::v1::{Scale, ScaleSpec};
use k8s_openapi::api::core::v1::{Event, Namespace, PersistentVolumeClaim, Pod, PodSpec};
use kube::api::{Api, DeleteParams, ListParams, Patch, PatchParams, Preconditions};
use kube::runtime::reflector::Store;
use kube::{Client, ResourceExt as _};
use zeabur_builder_api::build_run::BuildRun;
use zeabur_builder_api::{annotations, labels};
use zeabur_builder_core::daemon;
use zeabur_builder_jobspec::Placement;
use zeabur_builder_jobspec::buildkitd::{self, DaemonInputs, Resources};

use crate::decide;
use crate::tls::{self, Pems};
use crate::write::{self, MANAGER};

/// How often idle daemons are looked for.
const SWEEP: Duration = Duration::from_secs(30);

/// How long a daemon waits for the node with its cache before it looks for room elsewhere. A node
/// that restarts and an idle daemon that the sweep scales to zero ([`decide::QUIET`]) give the room
/// back within it.
const MOVE_AFTER: Duration = Duration::from_mins(2);

/// The scheduler's annotation on a claim whose volume is made for the node it names.
const SELECTED_NODE: &str = "volume.kubernetes.io/selected-node";

/// How every namespace's buildkitd runs, from the command line.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    /// The builder's namespace, where the daemons run.
    pub(crate) namespace: String,
    /// `moby/buildkit`.
    pub(crate) image: String,
    /// The `ConfigMap` with `buildkitd.toml`.
    pub(crate) config_map: String,
    /// The cache volume's size.
    pub(crate) cache_size: String,
    /// The cache volume's storage class.
    pub(crate) storage_class: Option<String>,
    /// A sandboxed runtime class.
    pub(crate) runtime_class: Option<String>,
    /// The resources of one build.
    pub(crate) resources: Resources,
    /// How long a namespace goes without builds before its daemon scales to zero.
    pub(crate) idle_after: Duration,
    /// The nodes the daemons and build Jobs run on.
    pub(crate) placement: Placement,
}

/// A namespace's ready daemon.
#[derive(Debug, Clone)]
pub(crate) struct Woken {
    /// Its Pod, which takes builds once ready.
    pub(crate) pod: String,
    /// The address Jobs dial.
    pub(crate) address: String,
    /// The node it runs on.
    pub(crate) node: String,
    /// The client files for the namespace's Jobs.
    pub(crate) client: Pems,
}

fn inputs<'a>(
    settings: &'a Settings,
    namespace: &'a str,
    namespace_uid: &'a str,
    limits: &'a decide::Limits,
    registry_ca: Option<&'a str>,
) -> DaemonInputs<'a> {
    DaemonInputs {
        namespace,
        namespace_uid,
        daemon_namespace: &settings.namespace,
        image: &settings.image,
        config_map: &settings.config_map,
        replicas: 1,
        cache_size: &settings.cache_size,
        storage_class: settings.storage_class.as_deref(),
        runtime_class: settings.runtime_class.as_deref(),
        resources: &limits.resources,
        placement: &settings.placement,
        builds: limits.concurrent,
        registry_ca,
    }
}

/// The memory limit a new buildkitd of `namespace` gets with `limits`.
pub(crate) fn memory_limit(
    settings: &Settings,
    namespace: &str,
    limits: &decide::Limits,
) -> Option<String> {
    let daemon = buildkitd::daemon(&inputs(settings, namespace, "", limits, None));
    let pod = daemon.stateful_set.spec?.template.spec?;
    container_memory_limit(&pod).map(str::to_owned)
}

/// The memory limit of a running buildkitd Pod.
pub(crate) fn pod_memory_limit(pod: &Pod) -> Option<&str> {
    container_memory_limit(pod.spec.as_ref()?)
}

fn container_memory_limit(pod: &PodSpec) -> Option<&str> {
    pod.containers
        .iter()
        .find(|c| c.name == "buildkitd")?
        .resources
        .as_ref()?
        .limits
        .as_ref()?
        .get("memory")
        .map(|q| q.0.as_str())
}

async fn apply<K>(client: &Client, namespace: &str, object: &K) -> Result<K, kube::Error>
where
    K: kube::Resource<DynamicType = (), Scope = kube::core::NamespaceResourceScope>
        + Clone
        + serde::Serialize
        + serde::de::DeserializeOwned
        + std::fmt::Debug
        + Sync,
{
    let api: Api<K> = Api::namespaced(client.clone(), namespace);
    api.patch(
        &object.name_any(),
        &PatchParams::apply(MANAGER).force(),
        &Patch::Apply(object),
    )
    .await
}

/// What [`wake`] found.
#[derive(Debug, Clone)]
pub(crate) enum Wake {
    /// The daemon's Pod is ready.
    Ready(Woken),
    /// The daemon is starting or being replaced; why the run waits.
    Starting(String),
    /// The daemon and its cache were deleted, to start on a node that has room; what people read.
    Moved(String),
    /// The daemon's Pod has not been ready since the given time, for the cause its Warning events
    /// or container states give.
    NotReady {
        pod: String,
        since: Timestamp,
        cause: Option<String>,
    },
    /// The scheduler finds no node for the daemon's Pod, and says why.
    Short { pod: String, message: String },
}

/// Makes the namespace's certificates and applies its daemon with one replica. A daemon that
/// started with another registry CA than `registry_ca` restarts and keeps its cache, since it
/// would keep the old CA for the registries it pulled from. A running daemon with other settings
/// is replaced only when idle, or at once when it does not trust the registry's CA or has no node.
pub(crate) async fn wake(
    client: &Client,
    settings: &Settings,
    namespace: &str,
    limits: &decide::Limits,
    registry_ca: Option<&str>,
) -> Result<Wake, kube::Error> {
    let name = daemon::name(namespace);
    let uid = Api::<Namespace>::all(client.clone())
        .get(namespace)
        .await?
        .uid()
        .unwrap_or_default();
    let gone = || {
        Ok(Wake::Starting(format!(
            "waiting for garbage collection to delete {name} of a deleted namespace with the same name"
        )))
    };
    let sets: Api<StatefulSet> = Api::namespaced(client.clone(), &settings.namespace);
    let old = sets.get_opt(&name).await?;
    if old
        .as_ref()
        .is_some_and(|o| buildkitd::of_deleted_namespace(&o.metadata, &uid))
    {
        return gone();
    }
    let Some(client_pems) = tls::ensure(
        client,
        &settings.namespace,
        &buildkitd::tls_secret(namespace),
        &name,
        &buildkitd::owner(namespace, &uid),
    )
    .await?
    else {
        return gone();
    };
    let inputs = inputs(settings, namespace, &uid, limits, registry_ca);
    let objects = buildkitd::daemon(&inputs);
    apply(client, &settings.namespace, &objects.network_policy).await?;
    apply(client, &settings.namespace, &objects.service).await?;
    let desired = &objects.stateful_set;
    let pod_name = daemon::pod(namespace);
    let pods: Api<Pod> = Api::namespaced(client.clone(), &settings.namespace);
    let set = match old {
        Some(old) if old.metadata.deletion_timestamp.is_some() => {
            return Ok(Wake::Starting(format!(
                "waiting for the old {name} to be deleted"
            )));
        }
        Some(old) if spec_hash(&old) != spec_hash(desired) => {
            let replicas = old.spec.as_ref().and_then(|s| s.replicas).unwrap_or(0);
            // A running daemon keeps its old settings until it is idle, unless it does not trust
            // the registry's CA: then its builds fail at the registry anyway. One without a node
            // runs no build, and the new settings may fit.
            let pod = pods.get_opt(&pod_name).await?.map(Box::new);
            let has_no_node = pod.as_deref().and_then(decide::unschedulable).is_some();
            if replicas > 0 && buildkitd::trusts_registry_ca(&old, registry_ca) && !has_no_node {
                old
            } else {
                replace(&sets, &old, "new settings").await?;
                return Ok(Wake::Starting(format!(
                    "{name} is being replaced with the new settings"
                )));
            }
        }
        _ => match apply(client, &settings.namespace, desired).await {
            Ok(set) => set,
            Err(kube::Error::Api(status)) if status.code == 409 => {
                return Ok(Wake::Starting(format!(
                    "{name} changed while being applied: {}",
                    status.message
                )));
            }
            Err(e) => return Err(e),
        },
    };
    let pod = pods.get_opt(&pod_name).await?.map(Box::new);
    if let Some(node) = pod
        .as_deref()
        .filter(|p| ready(p, &set))
        .and_then(|p| node(p))
    {
        return Ok(Wake::Ready(Woken {
            pod: pod_name,
            address: daemon::address(namespace, &settings.namespace),
            node: node.to_owned(),
            client: client_pems,
        }));
    }
    if let Some(pod) = pod.as_deref()
        && let Some(node) = Box::pin(move_away(client, settings, &inputs, &set, pod)).await?
    {
        return Ok(Wake::Moved(format!(
            "{name} cannot start on the server with its cache, so it moves to {node} and starts \
             with an empty cache"
        )));
    }
    Box::pin(not_ready(client, settings, pod.as_deref(), &set, pod_name)).await
}

fn node(pod: &Pod) -> Option<&str> {
    pod.spec.as_ref()?.node_name.as_deref()
}

/// Deletes the daemon `set` with its cache when only the cache's volume keeps its Pod `pod` from a
/// node that has room, and returns that node.
///
/// The scheduler's message does not say so in a form a program can rely on: it is text that
/// changes between Kubernetes releases, and it names only the first reason against each node. So
/// the scheduler gets the question itself: [`buildkitd::room`] is the same Pod with a new volume,
/// kept off the node the old volume was made for. While it finds no node, the cache stays.
async fn move_away(
    client: &Client,
    settings: &Settings,
    inputs: &DaemonInputs<'_>,
    set: &StatefulSet,
    pod: &Pod,
) -> Result<Option<String>, kube::Error> {
    let waited = decide::unschedulable_since(pod)
        .is_some_and(|since| Timestamp::now().duration_since(since).unsigned_abs() >= MOVE_AFTER);
    if !waited {
        return Ok(None);
    }
    let Some(cache_node) = cache_node(client, settings, inputs.namespace).await? else {
        return Ok(None);
    };
    let sets: Api<StatefulSet> = Api::namespaced(client.clone(), &settings.namespace);
    let pods: Api<Pod> = Api::namespaced(client.clone(), &settings.namespace);
    let room = buildkitd::room(inputs, &cache_node);
    let name = room.name_any();
    let Some(current) = sets.get_opt(&name).await? else {
        write::create_once(&sets, &room).await?;
        return Ok(None);
    };
    if current.metadata.deletion_timestamp.is_some() {
        return Ok(None);
    }
    if spec_hash(&current) != spec_hash(&room)
        || buildkitd::of_deleted_namespace(&current.metadata, inputs.namespace_uid)
    {
        delete(&sets, &current).await?;
        return Ok(None);
    }
    let found = pods.get_opt(&format!("{name}-0")).await?;
    let Some(node) = found
        .as_ref()
        .filter(|p| controlled_by(p, &current))
        .and_then(node)
    else {
        return Ok(None);
    };
    // The daemon may have got a node, and a build may have started, since the first read. The
    // deletion fails if the StatefulSet changed, as it does when its Pod gets ready.
    let still = pods.get_opt(&pod.name_any()).await?;
    let runs = Api::<BuildRun>::namespaced(client.clone(), inputs.namespace)
        .list(&ListParams::default())
        .await?;
    if still.as_ref().and_then(decide::unschedulable).is_none()
        || decide::any_builds(&runs.items)
        || !replace(&sets, set, "room on another node").await?
    {
        return Ok(None);
    }
    delete(&sets, &current).await?;
    Ok(Some(node.to_owned()))
}

/// The node that the scheduler chose for the volume of the namespace's cache. `None` when the
/// volume was not made for a node: then the cache may not be what keeps the daemon from one.
///
/// The scheduler writes it on the claim before the volume is made. It is only taken off when making
/// the volume fails ([`AssumePodVolumes`], [`rescheduleProvisioning`]).
///
/// [`AssumePodVolumes`]: https://github.com/kubernetes/kubernetes/blob/v1.37.4/pkg/scheduler/framework/plugins/volumebinding/binder.go#L450
/// [`rescheduleProvisioning`]: https://github.com/kubernetes/kubernetes/blob/v1.37.4/pkg/controller/volume/persistentvolume/pv_controller.go#L1848-L1859
async fn cache_node(
    client: &Client,
    settings: &Settings,
    namespace: &str,
) -> Result<Option<String>, kube::Error> {
    let claim = Api::<PersistentVolumeClaim>::namespaced(client.clone(), &settings.namespace)
        .get_opt(&buildkitd::cache_claim(namespace))
        .await?;
    Ok(claim.and_then(|mut c| c.annotations_mut().remove(SELECTED_NODE)))
}

/// Why the daemon's Pod `pod_name`, `pod` when it exists, is not ready, and since when.
async fn not_ready(
    client: &Client,
    settings: &Settings,
    pod: Option<&Pod>,
    set: &StatefulSet,
    pod_name: String,
) -> Result<Wake, kube::Error> {
    if let Some(message) = pod.and_then(decide::unschedulable) {
        return Ok(Wake::Short {
            pod: pod_name,
            message,
        });
    }
    let waiting = || Wake::Starting(format!("waiting for {pod_name} to be ready"));
    let Some(pod) = pod else {
        let events = warnings(client, &settings.namespace).await?;
        return Ok(
            decide::missing_pod(set, &events).map_or_else(waiting, |(since, cause)| {
                Wake::NotReady {
                    pod: pod_name.clone(),
                    since,
                    cause: Some(cause),
                }
            }),
        );
    };
    let Some(since) = decide::not_ready_since(pod) else {
        return Ok(waiting());
    };
    let events = warnings(client, &settings.namespace).await?;
    Ok(Wake::NotReady {
        cause: decide::start_cause(pod, &events, since),
        pod: pod_name,
        since,
    })
}

/// The Warning events in the daemons' namespace.
async fn warnings(client: &Client, namespace: &str) -> Result<Vec<Event>, kube::Error> {
    let events = Api::<Event>::namespaced(client.clone(), namespace)
        .list(&ListParams::default().fields("type=Warning"))
        .await?;
    Ok(events.items)
}

/// Whether `pod` is ready, belongs to `set` and not to a `StatefulSet` of the same name that was
/// deleted, and is of the revision that `set` rolls out. A Pod of the old revision is about to be
/// replaced.
fn ready(pod: &Pod, set: &StatefulSet) -> bool {
    let status = set.status.as_ref();
    let seen = status.and_then(|s| s.observed_generation) == set.metadata.generation;
    let revision = status.and_then(|s| s.update_revision.as_ref());
    let current = revision.is_some() && pod.labels().get("controller-revision-hash") == revision;
    controlled_by(pod, set) && seen && current && pod_ready(pod)
}

fn controlled_by(pod: &Pod, set: &StatefulSet) -> bool {
    pod.owner_references()
        .iter()
        .any(|o| o.controller == Some(true) && Some(&o.uid) == set.metadata.uid.as_ref())
}

fn pod_ready(pod: &Pod) -> bool {
    pod.metadata.deletion_timestamp.is_none()
        && pod
            .status
            .as_ref()
            .and_then(|s| s.conditions.as_ref())
            .is_some_and(|c| c.iter().any(|c| c.type_ == "Ready" && c.status == "True"))
}

fn spec_hash(set: &StatefulSet) -> Option<&String> {
    set.annotations().get(annotations::SPEC_HASH)
}

/// Deletes the daemon's `StatefulSet` for the reason `why` and returns whether it did. It deletes
/// in the foreground, so a new one of the same name cannot take
/// over the old cache claim ([`updateClaimOwnerRefForSetAndPod`]). The `uid` and `resourceVersion`
/// preconditions spare a `StatefulSet` created or scaled up after the read.
///
/// [`updateClaimOwnerRefForSetAndPod`]: https://github.com/kubernetes/kubernetes/blob/v1.34.0/pkg/controller/statefulset/stateful_set_utils.go#L305-L350
async fn replace(
    sets: &Api<StatefulSet>,
    old: &StatefulSet,
    why: &str,
) -> Result<bool, kube::Error> {
    let deleted = delete(sets, old).await?;
    if deleted {
        tracing::info!(statefulset = %old.name_any(), %why, "buildkitd and its cache deleted, to be created again");
    }
    Ok(deleted)
}

/// Deletes the `StatefulSet` `old` unless it changed since it was read, and returns whether it did.
async fn delete(sets: &Api<StatefulSet>, old: &StatefulSet) -> Result<bool, kube::Error> {
    let delete = DeleteParams {
        preconditions: Some(Preconditions {
            uid: old.metadata.uid.clone(),
            resource_version: old.metadata.resource_version.clone(),
        }),
        ..DeleteParams::foreground()
    };
    match sets.delete(&old.name_any(), &delete).await {
        Ok(_) => Ok(true),
        Err(kube::Error::Api(status)) if matches!(status.code, 404 | 409) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Selects the `StatefulSet`s of every namespace with `app` as their `app.kubernetes.io/name`.
fn selector(app: &str) -> String {
    format!(
        "{}={},app.kubernetes.io/name={app}",
        labels::MANAGED_BY,
        labels::MANAGER,
    )
}

/// Scales the daemon of `namespace` to zero, unless a live list shows a run that needs it: the
/// cache that made it look idle can lag. Returns whether it did.
async fn scale_to_zero(
    client: &Client,
    settings: &Settings,
    set: &StatefulSet,
    namespace: &str,
) -> Result<bool, kube::Error> {
    let live = Api::<BuildRun>::namespaced(client.clone(), namespace)
        .list(&ListParams::default())
        .await?;
    if live.items.iter().any(decide::needs_daemon) {
        return Ok(false);
    }
    let (Some(uid), Some(version)) = (&set.metadata.uid, &set.metadata.resource_version) else {
        return Ok(false);
    };
    let mut scale = Scale::default();
    scale.metadata.uid = Some(uid.clone());
    scale.metadata.resource_version = Some(version.clone());
    scale.spec = Some(ScaleSpec { replicas: Some(0) });
    match Api::<StatefulSet>::namespaced(client.clone(), &settings.namespace)
        .patch_scale(
            &set.name_any(),
            &PatchParams::default(),
            &Patch::Merge(scale),
        )
        .await
    {
        Ok(_) => Ok(true),
        Err(kube::Error::Api(status)) if matches!(status.code, 404 | 409) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Deletes what looks for room for a daemon that no run waits to have scheduled any more.
async fn sweep_rooms(sets: &Api<StatefulSet>, runs: &[&BuildRun]) -> Result<(), kube::Error> {
    let rooms = sets
        .list(&ListParams::default().labels(&selector(buildkitd::ROOM_APP)))
        .await?;
    for room in &rooms.items {
        let namespace = room.labels().get(labels::NAMESPACE);
        let wanted = runs
            .iter()
            .any(|run| run.metadata.namespace.as_ref() == namespace && decide::waits_for_room(run));
        if !wanted {
            delete(sets, room).await?;
        }
    }
    Ok(())
}

/// One pass: scales idle daemons to zero. The runs come from the `BuildRun` reconciler's cache.
async fn sweep(
    client: &Client,
    settings: &Settings,
    runs: &Store<BuildRun>,
    admitting: &tokio::sync::Mutex<decide::Turns>,
) -> Result<(), kube::Error> {
    let all: Api<StatefulSet> = Api::namespaced(client.clone(), &settings.namespace);
    let sets = all
        .list(&ListParams::default().labels(&selector(buildkitd::APP)))
        .await?;
    let runs = runs.state();
    let runs: Vec<&BuildRun> = runs.iter().map(AsRef::as_ref).collect();
    sweep_rooms(&all, &runs).await?;
    let up: BTreeMap<&str, &StatefulSet> = sets
        .items
        .iter()
        .filter(|set| set.spec.as_ref().and_then(|s| s.replicas).unwrap_or(0) > 0)
        .filter_map(|set| Some((set.labels().get(labels::NAMESPACE)?.as_str(), set)))
        .collect();
    let stop = decide::to_stop(
        up.keys().copied(),
        &runs,
        Timestamp::now(),
        settings.idle_after,
    );
    for namespace in stop {
        let Some(set) = up.get(namespace) else {
            continue;
        };
        // A new reservation need not change the StatefulSet.
        let _admitting = admitting.lock().await;
        if scale_to_zero(client, settings, set, namespace).await? {
            tracing::info!(%namespace, statefulset = %set.name_any(), "idle; buildkitd scaled to zero");
        }
    }
    Ok(())
}

/// Sweeps every 30 seconds until the process ends. The first sweep waits for the cache of runs: an
/// empty cache would make every daemon look idle.
#[expect(clippy::infinite_loop, reason = "runs for the life of the process")]
pub(crate) async fn sweep_forever(
    client: Client,
    settings: Arc<Settings>,
    runs: Store<BuildRun>,
    admitting: Arc<tokio::sync::Mutex<decide::Turns>>,
) {
    if runs.wait_until_ready().await.is_err() {
        return;
    }
    let mut interval = tokio::time::interval(SWEEP);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if let Err(e) = sweep(&client, &settings, &runs, &admitting).await {
            tracing::warn!(error = %e, "buildkitd sweep");
        }
    }
}

#[cfg(test)]
mod tests;
