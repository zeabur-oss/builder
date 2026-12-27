//! The reconcilers, on kube-runtime.
//!
//! - **Build**: resolves the ref, creates a `BuildRun` for a new commit or a new `rebuild` value,
//!   cancels or waits for older runs, prunes history, summarises the newest result in its status
//!   and sends that result to its notify targets. Requeued every poll interval; the ref is asked
//!   again only when the last answer is older than the interval, the spec changed or a rebuild is
//!   pending, so status changes of its runs cost no request to the Git server. Any change to the
//!   `Build`, annotations included, wakes it.
//! - **`BuildRun`**: waits for a slot in its namespace and for the namespace's buildkitd
//!   ([`crate::daemon`]), creates the Job and follows it to a result.
//! - **`ClusterBuilder`**: writes the controller's build settings into its status
//!   ([`decide::cluster_builder_status`]).
//!
//! Decisions are in [`crate::decide`]; this module only reads and writes objects. Status is
//! written with server-side apply, so a field the controller stops setting is removed.
//!
//! A webhook ([`crate::webhook`]), received by any replica, writes `status.lastWebhookAt` with its
//! own field manager; the reconcile asks the Git server when that is later than `lastResolvedAt`,
//! at least [`decide::MIN_POLL`] after the last answer ([`decide::wake`]). The reconcile never
//! writes `lastWebhookAt`, so its apply cannot put back an older time. A `githubApp` source is
//! resolved and fetched with installation tokens and gets commit statuses ([`crate::github`]).
//!
//! An `archive` source has no ref: its digest is the revision, a new digest is a spec change,
//! and it gets no webhook or commit status. The Job fetches it ([`zeabur_builder_jobspec`]).
//!
//! Each run gets a token for its own repositories only
//! ([`crate::registry`]), and a `Build` whose `builder.zeabur.com/upload-token-request` changes
//! gets an upload token for its archive repository. Before either token is signed, the repository
//! it pushes to is recorded ([`crate::record`]). The recorded repositories of a deleted `Build`
//! are deleted on its delete event and by a sweep of the records at start and every [`SWEEP`], so
//! a namespace never waits for the controller to go. A new `Build` first deletes what an earlier
//! `Build` of its name, one of another UID, left, before any token names those repositories.
//!
//! Only the holder of the Lease reconciles ([`crate::leader`]). The other replicas watch and
//! receive webhooks.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::future::BoxFuture;
use jiff::Timestamp;
use k8s_openapi::ByteString;
use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{
    ConfigMap, Namespace, ObjectReference, Pod, Secret, ServiceAccount,
};
use kube::api::{
    Api, DeleteParams, ListParams, ObjectMeta, Patch, PatchParams, Preconditions, PropagationPolicy,
};
use kube::runtime::WatchStreamExt as _;
use kube::runtime::controller::{Action, Controller};
use kube::runtime::events::{Event, EventType, Recorder, Reporter};
use kube::runtime::reflector::{ObjectRef, Store};
use kube::runtime::watcher::{self, watcher};
use kube::{Client, Resource as _, ResourceExt as _};
use serde::Serialize;
use thiserror::Error;
use zeabur_builder_api::build::{
    Build, BuildStatus, ConditionReason, MAX_UPLOAD_REQUEST, NotifyTarget, NotifyType, SourceKind,
    UploadToken,
};
use zeabur_builder_api::build_run::{
    BuildRun, BuildRunSpec, BuildRunStatus, CommitStatusTarget, Phase, Reason, Trigger,
    creation_order, recorded_generation,
};
use zeabur_builder_api::cluster_builder::{ClusterBuilder, Credential};
use zeabur_builder_api::common::{ConditionStatus, ConditionType};
use zeabur_builder_api::{annotations, labels};
use zeabur_builder_core::refusal::Refusal;
use zeabur_builder_core::repo::RepoKey;
use zeabur_builder_jobspec::{GitAuth, JobInputs, JobMemory};

use crate::credentials::GitCredentials;
use crate::decide::{self, Observed, Wake};
use crate::github::{self, Access, GitHub, State};
use crate::leader::{self, Leader};
use crate::notify::{self, Credentials};
use crate::registry::{self, Registry, Signer};
use crate::registry_ca::{self, Current};
use crate::remote::{self, HttpClient, Resolver};
use crate::webhook::{self, Lookup, Receiver};
use crate::write::{self, Created, MANAGER};
use crate::{daemon, record, rights, tls};

/// The field manager of `status.lastWebhookAt`, apart from [`MANAGER`] so neither removes the
/// other's fields.
const WEBHOOK_MANAGER: &str = "zeabur-builder-webhook";
/// How often a waiting `BuildRun` is looked at again, as a safety net: a change of its buildkitd or
/// of another run wakes it first.
const PENDING_RETRY: Duration = Duration::from_secs(60);
/// How soon a failed registry sweep tries again.
const SWEEP_RETRY: Duration = Duration::from_secs(15);
/// Objects read per page of a LIST.
const PAGE: u32 = 100;
/// What follows a run's name in the name of its copy of the client certificates.
const CLIENT_TLS_SUFFIX: &str = "-buildkit-client";
/// How often the records are swept for repositories of deleted `Build`s.
const SWEEP: Duration = Duration::from_mins(10);
/// How long a run's registry token outlives the Job's deadline.
const TOKEN_MARGIN: Duration = Duration::from_mins(10);
/// How long an upload token lasts.
const UPLOAD_TTL: Duration = Duration::from_mins(15);
/// How long a token for deleting repositories lasts.
const DELETE_TTL: Duration = Duration::from_mins(5);
// The bytes written into the Secret as they are.
const EMPTY_DOCKER_CONFIG: &[u8] = br#"{"auths":{}}"#;

/// Settings, from the command line.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    /// The controller's namespace.
    pub(crate) namespace: String,
    /// How each namespace's buildkitd runs.
    pub(crate) daemon: Arc<daemon::Settings>,
    /// Builds a namespace runs at once, unless its annotation says otherwise.
    pub(crate) max_concurrent: u32,
    /// Builds all namespaces run at once.
    pub(crate) max_cluster_builds: u32,
    /// The most CPU and memory one build may get, whatever a Namespace annotation asks.
    pub(crate) ceiling: decide::Ceiling,
    /// How long a run waits for memory or CPU for its daemon before it may give its slot back.
    pub(crate) pending_grace: Duration,
    /// The registry for `Build`s without `spec.output.image`.
    pub(crate) default_registry: String,
    /// The Secret key that holds the default registry's CA, when a public CA did not sign the
    /// registry's certificate.
    pub(crate) registry_ca: Option<registry_ca::Source>,
    /// Whether the default registry speaks plain HTTP.
    pub(crate) registry_http: bool,
    /// The Secret, as namespace and name, whose `tls.key` signs tokens for the default registry.
    pub(crate) registry_token_key: (String, String),
    /// The image of `fetch` and `build`.
    pub(crate) job_image: String,
    /// The memory of each container of a build Job.
    pub(crate) job_memory: JobMemory,
    /// `activeDeadlineSeconds`.
    pub(crate) job_deadline_seconds: i64,
    /// `ttlSecondsAfterFinished`.
    pub(crate) job_ttl_seconds: i32,
    /// The GitHub App's Secret, in the controller's namespace.
    pub(crate) github_app_secret: String,
    /// The `ConfigMap` of namespaces allowed to use each installation, in the controller's
    /// namespace.
    pub(crate) github_app_grants: String,
    /// The `ClusterRole` of the controller's rights in a namespace that builds, when known.
    pub(crate) namespace_role: Option<String>,
    /// The webhook receiver, when it runs.
    pub(crate) webhook: Option<webhook::Settings>,
}

struct Context {
    client: Client,
    leader: Leader,
    http: HttpClient,
    /// The default registry's CA as the controller read it last; `None` when the registry needs
    /// none.
    registry_ca: Option<Current>,
    resolver: Resolver,
    recorder: Recorder,
    settings: Settings,
    github: Arc<GitHub>,
    /// Held from a run's admission until its slot is recorded.
    admitting: Arc<tokio::sync::Mutex<decide::Turns>>,
    /// Held while repositories are deleted, so a new `Build` of the name waits before it pushes.
    clearing: tokio::sync::Mutex<()>,
    /// The `BuildRun`s the reconciler watches.
    runs: Store<BuildRun>,
}

/// What the receiver reads: `Build`s from the reconciler's cache, Secrets from the API server.
struct ClusterLookup {
    builds: Store<Build>,
    client: Client,
    github: Arc<GitHub>,
}

impl Lookup for ClusterLookup {
    fn builds(&self) -> Vec<Arc<Build>> {
        self.builds.state()
    }

    fn secret<'a>(
        &'a self,
        namespace: &'a str,
        name: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            let secret = Api::<Secret>::namespaced(self.client.clone(), namespace)
                .get_opt(name)
                .await;
            match secret {
                Ok(secret) => secret?.data?.remove(key).map(|v| v.0),
                Err(e) => {
                    tracing::warn!(%namespace, secret = name, error = %e, "webhook secret unreadable");
                    None
                }
            }
        })
    }

    fn touch<'a>(
        &'a self,
        namespace: &'a str,
        name: &'a str,
        at: Timestamp,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let status = WebhookStatus {
                last_webhook_at: at,
            };
            let patch = StatusPatch::new::<Build>(&status);
            let patched = Api::<Build>::namespaced(self.client.clone(), namespace)
                .patch_status(
                    name,
                    &PatchParams::apply(WEBHOOK_MANAGER).force(),
                    &Patch::Apply(patch),
                )
                .await;
            if let Err(e) = &patched {
                tracing::warn!(%namespace, build = name, error = %e, "webhook wake not written");
            }
            patched.is_ok()
        })
    }

    fn app_secret(&self) -> BoxFuture<'_, Option<Vec<u8>>> {
        Box::pin(async move {
            match self.github.app().await {
                Ok(app) => app.webhook_secret.clone(),
                Err(refusal) => {
                    tracing::warn!(message = refusal.message, "GitHub App webhook refused");
                    None
                }
            }
        })
    }
}

/// Why a reconcile, the janitor or the controller's start failed.
#[derive(Debug, Error)]
pub(crate) enum ControllerError {
    #[error(transparent)]
    Kube(#[from] kube::Error),
    /// The `Build` has no UID to own a run with.
    #[error("the Build has no UID")]
    NoUid,
    /// A token's expiry is out of range.
    #[error(transparent)]
    Time(#[from] jiff::Error),
    /// The registry's key, a Docker config or the registry itself refused.
    #[error(transparent)]
    Registry(#[from] registry::RegistryError),
    #[error(transparent)]
    Record(#[from] record::RecordError),
    /// The Secret named for the upload token belongs to something else.
    #[error("Secret `{name}` exists and is not this Build's upload token")]
    UploadSecretForeign { name: String },
    /// The registry has a CA of its own that the controller has not read yet.
    #[error("the registry CA's Secret has not been read yet")]
    RegistryCaUnread,
    #[error(transparent)]
    Leader(#[from] leader::LeaderError),
    #[error(transparent)]
    Client(#[from] remote::ClientError),
    #[error(transparent)]
    Webhook(#[from] webhook::WebhookError),
}

fn now() -> Timestamp {
    Timestamp::now()
}

/// How long a build may run: the Job's `activeDeadlineSeconds`.
fn job_deadline(settings: &Settings) -> Duration {
    Duration::from_secs(u64::try_from(settings.job_deadline_seconds).unwrap_or(0))
}

/// A server-side apply of the `status` of a resource, and no other field.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusPatch<'a, S> {
    api_version: String,
    kind: String,
    metadata: ObjectMeta,
    status: &'a S,
}

impl<'a, S> StatusPatch<'a, S> {
    fn new<K: kube::Resource<DynamicType = ()>>(status: &'a S) -> Self {
        Self {
            api_version: K::api_version(&()).into_owned(),
            kind: K::kind(&()).into_owned(),
            metadata: ObjectMeta::default(),
            status,
        }
    }
}

/// The part of a `Build`'s status a webhook receiver writes.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WebhookStatus {
    last_webhook_at: Timestamp,
}

/// A different version may already hold a terminal result or belong to a new object.
async fn apply_status<K, S>(api: &Api<K>, object: &K, status: &S) -> Result<K, ControllerError>
where
    S: Serialize + std::fmt::Debug + Sync,
    K: kube::Resource<DynamicType = ()>
        + Clone
        + serde::de::DeserializeOwned
        + std::fmt::Debug
        + Sync,
{
    let mut patch = StatusPatch::new::<K>(status);
    patch.metadata.resource_version = object.resource_version();
    Ok(api
        .patch_status(
            &object.name_any(),
            &PatchParams::apply(MANAGER).force(),
            &Patch::Apply(patch),
        )
        .await?)
}

/// Writes a run's status with the conditions and rebuild request [`decide::run_status`] derives.
async fn apply_run_status(
    api: &Api<BuildRun>,
    run: &BuildRun,
    status: BuildRunStatus,
) -> Result<BuildRun, ControllerError> {
    let status = decide::run_status(run, status, now());
    apply_status(api, run, &status).await
}

/// Runs the controllers, the buildkitd sweep and the webhook receiver until a termination
/// signal.
pub(crate) async fn run(client: Client, settings: Settings) -> Result<(), ControllerError> {
    let identity = std::env::var("POD_NAME").ok();
    let (leader, election) = leader::elect(client.clone(), &settings.namespace, identity).await?;
    let served = Box::pin(run_replica(client, settings, leader)).await;
    election.release().await;
    served
}

fn pod_run(pod: &Pod) -> Option<ObjectRef<BuildRun>> {
    let name = pod.labels().get(labels::BUILD_RUN)?;
    Some(ObjectRef::new(name).within(&pod.namespace()?))
}

/// The `BuildRun` controller and its store. A run is looked at again when its Job, a buildkitd
/// Pod or `StatefulSet`, or another run's end changes what it waits for.
fn run_controller(
    client: &Client,
    leader: &Leader,
    daemon_namespace: &str,
) -> (Controller<BuildRun>, Store<BuildRun>) {
    let runs = Controller::new(
        Api::<BuildRun>::all(client.clone()),
        watcher::Config::default(),
    );
    let store = runs.store();
    let in_namespace = {
        let store = store.clone();
        move |namespace: Option<&String>| waiting_in(&store, namespace)
    };
    let runs = runs
        .owns(
            Api::<Job>::all(client.clone()),
            watcher::Config::default().labels(&format!(
                "{}={}",
                labels::MANAGED_BY,
                labels::MANAGER
            )),
        )
        .watches(
            Api::<Pod>::all(client.clone()),
            watcher::Config::default().labels(&format!(
                "{}={},{}",
                labels::MANAGED_BY,
                labels::MANAGER,
                labels::BUILD_RUN
            )),
            |pod| pod_run(&pod),
        )
        .watches(
            Api::<Pod>::all(client.clone()),
            watcher::Config::default().labels(labels::NAMESPACE),
            {
                let in_namespace = in_namespace.clone();
                move |pod| in_namespace(pod.labels().get(labels::NAMESPACE))
            },
        )
        .watches(
            Api::<StatefulSet>::namespaced(client.clone(), daemon_namespace),
            watcher::Config::default().labels(labels::NAMESPACE),
            {
                let in_namespace = in_namespace.clone();
                move |set| in_namespace(set.labels().get(labels::NAMESPACE))
            },
        )
        .watches(
            Api::<BuildRun>::all(client.clone()),
            watcher::Config::default(),
            {
                let store = store.clone();
                move |run| {
                    if decide::is_finished(run.status.as_ref().and_then(|s| s.phase)) {
                        waiting_in(&store, None)
                    } else {
                        Vec::new()
                    }
                }
            },
        )
        .reconcile_all_on(leader.taken());
    (runs, store)
}

/// Runs the controllers, the sweep and the receiver until a termination signal.
async fn run_replica(
    client: Client,
    settings: Settings,
    leader: Leader,
) -> Result<(), ControllerError> {
    let http = remote::http_client()?;
    let (registry_ca, follow_ca): (_, BoxFuture<'static, ()>) = match settings.registry_ca.clone() {
        Some(source) => {
            let (sender, current) = tokio::sync::watch::channel(None);
            let namespace = settings.namespace.clone();
            let follow = registry_ca::follow(client.clone(), source, namespace, sender);
            (Some(current), Box::pin(follow))
        }
        None => (None, Box::pin(std::future::pending())),
    };
    let github = Arc::new(GitHub::new(
        &client,
        http.clone(),
        &settings.namespace,
        settings.github_app_secret.clone(),
        settings.github_app_grants.clone(),
    ));
    let receiver_settings = settings.webhook.clone();
    let daemon_settings = Arc::clone(&settings.daemon);
    let (runs, store) = run_controller(&client, &leader, &settings.daemon.namespace);
    let context = Arc::new(Context {
        runs: store,
        leader: leader.clone(),
        admitting: Arc::default(),
        clearing: tokio::sync::Mutex::new(()),
        github: Arc::clone(&github),
        recorder: Recorder::new(
            client.clone(),
            Reporter {
                controller: MANAGER.to_owned(),
                instance: std::env::var("POD_NAME").ok(),
            },
        ),
        resolver: Resolver::new(http.clone()),
        http,
        registry_ca,
        client: client.clone(),
        settings,
    });
    let builds = Controller::new(
        Api::<Build>::all(client.clone()),
        watcher::Config::default(),
    )
    .owns(
        Api::<BuildRun>::all(client.clone()),
        watcher::Config::default(),
    )
    .reconcile_all_on(leader.taken());
    let receiver = receiver_settings.map(|settings| {
        let lookup = ClusterLookup {
            builds: builds.store(),
            client: client.clone(),
            github,
        };
        Arc::new(Receiver::new(Box::new(lookup), settings))
    });
    let builds = builds
        .shutdown_on_signal()
        .run(reconcile_build, retry, Arc::clone(&context))
        .for_each(|result| async move {
            if let Err(e) = result {
                tracing::warn!(error = %e, "build reconcile");
            }
        });
    let builders = builders(client.clone(), &leader, Arc::clone(&context));
    let janitor = janitor(Arc::clone(&context));
    let sweep = daemon::sweep_forever(
        client.clone(),
        daemon_settings,
        runs.store(),
        leader,
        Arc::clone(&context.admitting),
    );
    let runs = runs
        .shutdown_on_signal()
        .run(reconcile_run, retry, context)
        .for_each(|result| async move {
            if let Err(e) = result {
                tracing::warn!(error = %e, "buildrun reconcile");
            }
        });
    let receive = async {
        match receiver {
            Some(receiver) => webhook::serve(receiver).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        ((), (), ()) = async { tokio::join!(builds, runs, builders) } => {}
        () = sweep => {}
        () = janitor => {}
        () = follow_ca => {}
        served = receive => served?,
    }
    Ok(())
}

/// The `ClusterBuilder` reconciler, boxed to keep [`run_replica`]'s future small.
fn builders(client: Client, leader: &Leader, context: Arc<Context>) -> BoxFuture<'static, ()> {
    Box::pin(
        Controller::new(
            Api::<ClusterBuilder>::all(client),
            watcher::Config::default(),
        )
        .reconcile_all_on(leader.taken())
        .shutdown_on_signal()
        .run(reconcile_builder, retry, context)
        .for_each(|result| async move {
            if let Err(e) = result {
                tracing::warn!(error = %e, "clusterbuilder reconcile");
            }
        }),
    )
}

fn retry<K>(_: Arc<K>, error: &ControllerError, _: Arc<Context>) -> Action {
    tracing::warn!(%error, "reconcile failed; retrying in 30s");
    Action::requeue(Duration::from_secs(30))
}

/// Delays polls by up to 10%, from the name and the clock's nanoseconds.
fn jitter(interval: Duration, name: &str) -> Duration {
    let seed = name.bytes().fold(
        u64::from(now().subsec_nanosecond().unsigned_abs()),
        |h, b| h.wrapping_mul(31).wrapping_add(u64::from(b)),
    );
    let spread = interval.as_millis() / 10;
    let spread = u64::try_from(spread).unwrap_or(0).max(1);
    interval + Duration::from_millis(seed % spread)
}

/// The Build's `ClusterBuilder`, recorded in its `BuilderReady` condition.
async fn find_builder(
    ctx: &Context,
    build: &Build,
    status: &mut BuildStatus,
    at: Timestamp,
) -> Result<Option<ClusterBuilder>, ControllerError> {
    let builder = Api::<ClusterBuilder>::all(ctx.client.clone())
        .get_opt(&build.spec.builder_ref)
        .await?;
    let (ready, reason, message) =
        decide::builder_ready(builder.is_some(), &build.spec.builder_ref);
    decide::set_condition(
        &mut status.conditions,
        ConditionType::BuilderReady,
        ready,
        reason,
        &message,
        at,
        build.metadata.generation,
    );
    Ok(builder)
}

/// Writes the controller's build settings into a `ClusterBuilder`'s status. The settings do not
/// change while the process runs, so the object changing or a new leader is all that calls for a
/// write.
async fn reconcile_builder(
    builder: Arc<ClusterBuilder>,
    ctx: Arc<Context>,
) -> Result<Action, ControllerError> {
    if !ctx.leader.is_leader() {
        return Ok(Action::await_change());
    }
    let settings = &ctx.settings;
    let status = decide::cluster_builder_status(
        &builder,
        &settings.daemon.resources,
        &settings.ceiling,
        settings.max_concurrent,
        now(),
    );
    if builder.status.as_ref() != Some(&status) {
        let api = Api::<ClusterBuilder>::all(ctx.client.clone());
        apply_status(&api, &builder, &status).await?;
    }
    Ok(Action::await_change())
}

async fn reconcile_build(build: Arc<Build>, ctx: Arc<Context>) -> Result<Action, ControllerError> {
    if !ctx.leader.is_leader() {
        return Ok(Action::await_change());
    }
    let namespace = build.namespace().unwrap_or_default();
    let name = build.name_any();
    let generation = build.metadata.generation;
    let builds: Api<Build> = Api::namespaced(ctx.client.clone(), &namespace);
    let runs_api: Api<BuildRun> = Api::namespaced(ctx.client.clone(), &namespace);
    let at = now();
    claim_repositories(&ctx, &build).await?;
    let mut status = build.status.clone().unwrap_or_default();
    status.source_mode = Some(build.spec.source.mode());
    let interval = decide::poll_interval(&build, ctx.settings.webhook.is_some());
    let (woken, wake_after) = match decide::wake(build.status.as_ref(), at) {
        Wake::Idle => (false, None),
        Wake::Now => (true, None),
        Wake::After(wait) => (false, Some(wait)),
    };
    // Owned by the receiver's field manager.
    status.last_webhook_at = None;

    let builder = find_builder(&ctx, &build, &mut status, at).await?;

    let mut runs = runs_api
        .list(&ListParams::default().fields(&format!("spec.buildRef={name}")))
        .await?
        .items;
    runs.retain(|run| decide::belongs_to(run, &build));
    let force = woken
        || decide::pending_rebuild(&build, &runs).is_some()
        || decide::unrecorded(build.status.as_ref(), &runs).is_some();
    let resolved = resolve_source(&ctx, &build, &mut status, force, interval, at).await;
    let mut requeue = jitter(decide::next_poll(&status, interval, at), &name);
    if let Some(wait) = wake_after {
        requeue = requeue.min(wait);
    }

    if let (Some(sha), Some(_)) = (&resolved, &builder) {
        let found_by = if woken {
            Trigger::Webhook
        } else {
            Trigger::Poll
        };
        let next = decide::next_run(&build, sha, &runs, found_by);
        for cancel in &next.cancel {
            cancel_run(&ctx, &build, cancel).await?;
        }
        if let Some(trigger) = next.create {
            let run = create_run(
                &runs_api,
                &build,
                sha,
                status.resolved_ref.clone(),
                trigger,
                decide::next_sequence(&runs),
            )
            .await?;
            status.last_run_revision = Some(sha.clone());
            status.last_run_generation = build.metadata.generation;
            tracing::info!(build = %name, namespace = %namespace, buildrun = %run.name_any(), revision = %sha, ?trigger, "new run");
            if !runs.iter().any(|r| r.metadata.name == run.metadata.name) {
                runs.push(run);
            }
        }
    }
    answer_upload_request(&ctx, &build, &mut status, at).await?;
    decide::summarise(&mut status, &runs, at, generation);
    status.observed_generation = generation;
    let unchanged = build.status.as_ref().is_some_and(|old| {
        BuildStatus {
            last_webhook_at: None,
            ..old.clone()
        } == status
    });
    if !unchanged {
        apply_status(&builds, &build, &status).await?;
    }
    if !report_commits(&ctx, &build, &runs_api, &mut runs).await? {
        requeue = requeue.min(PENDING_RETRY);
    }
    // Keep the previous attempt until the Build records its successor.
    let limit = build
        .spec
        .history_limit
        .and_then(|l| usize::try_from(l).ok())
        .unwrap_or(decide::DEFAULT_HISTORY);
    for old in decide::prune(&runs, limit, generation) {
        runs_api
            .delete(&old, &DeleteParams::background())
            .await
            .map(drop)
            .or_else(not_found)?;
    }

    if let Some(run) = decide::notify_due(&build, &runs) {
        notify_targets(&ctx, &build, run).await?;
    }
    Ok(Action::requeue(requeue))
}

/// Resolves the ref, or reuses the last answer while it is fresh, and sets `SourceReady`.
async fn resolve_source(
    ctx: &Context,
    build: &Build,
    status: &mut BuildStatus,
    force: bool,
    interval: Duration,
    at: Timestamp,
) -> Option<String> {
    let generation = build.metadata.generation;
    let git = match &build.spec.source.kind {
        SourceKind::Git { git } => git,
        SourceKind::Archive { archive } => {
            let (ready, reason, message, digest) = decide::archive_source(archive);
            status.last_resolved_at = None;
            status.remote_revision.clone_from(&digest);
            status.resolved_ref = None;
            decide::set_condition(
                &mut status.conditions,
                ConditionType::SourceReady,
                ready,
                reason,
                &message,
                at,
                generation,
            );
            return digest;
        }
    };
    let resolved = if decide::needs_resolve(build.status.as_ref(), generation, force, interval, at)
    {
        match git_credentials(ctx, build).await {
            Err(refusal) => Err(refusal),
            Ok(credentials) => match ctx
                .resolver
                .resolve(&git.url, &git.git_ref, credentials.as_ref())
                .await
            {
                Ok(resolved) => {
                    status.last_resolved_at = Some(at);
                    status.resolved_ref = Some(resolved.name);
                    Ok(resolved.commit)
                }
                Err(e) => Err(Refusal::new(e.reason(), e.to_string())),
            },
        }
    } else {
        status
            .remote_revision
            .clone()
            .ok_or_else(|| Refusal::new(ConditionReason::ResolveFailed, String::new()))
    };
    match &resolved {
        Ok(sha) => {
            status.remote_revision = Some(sha.clone());
            decide::set_condition(
                &mut status.conditions,
                ConditionType::SourceReady,
                ConditionStatus::True,
                ConditionReason::Resolved,
                &decide::resolved_message(&git.git_ref, status.resolved_ref.as_deref(), sha),
                at,
                generation,
            );
        }
        Err(Refusal { reason, message }) => {
            status.remote_revision = None;
            status.resolved_ref = None;
            tracing::info!(build = %build.name_any(), %reason, message, "ref not resolved");
            decide::set_condition(
                &mut status.conditions,
                ConditionType::SourceReady,
                ConditionStatus::False,
                *reason,
                message,
                at,
                generation,
            );
        }
    }

    resolved.ok()
}

/// The credentials the `Build`'s `credentialsRef` names, from its namespace, or a token of its
/// GitHub App installation.
async fn git_credentials(
    ctx: &Context,
    build: &Build,
) -> Result<Option<GitCredentials>, Refusal<ConditionReason>> {
    let Some(git) = build.spec.source.git() else {
        return Ok(None);
    };
    if git.github_app.is_some() {
        let token = app_token(ctx, build, Access::Controller).await?;
        return Ok(Some(GitCredentials::Basic {
            username: "x-access-token".to_owned(),
            password: token,
        }));
    }
    let Some(secret_ref) = &git.credentials_ref else {
        return Ok(None);
    };
    let name = &secret_ref.name;
    let namespace = build.namespace().unwrap_or_default();
    let secret = Api::<Secret>::namespaced(ctx.client.clone(), &namespace)
        .get_opt(name)
        .await;
    let secret = match secret {
        Ok(secret) => secret,
        Err(e) => return Err(unreadable(ctx, &namespace, name, &e).await),
    };
    let secret = secret.ok_or_else(|| {
        Refusal::new(
            ConditionReason::CredentialsMissing,
            format!("no Secret `{name}` in `{namespace}`"),
        )
    })?;
    GitCredentials::from_secret(name, &secret).map(Some)
}

/// Why kube-apiserver refused a request in `namespace`, when the controller lacks a right of its
/// namespace role there. Any other refusal, such as a `ResourceQuota`, is `None`.
async fn not_allowed(
    ctx: &Context,
    namespace: &str,
    refusal: &kube::core::Status,
) -> Result<Option<String>, kube::Error> {
    if refusal.code != 403 {
        return Ok(None);
    }
    let missing = rights::missing(&ctx.client, namespace).await?;
    let role = ctx.settings.namespace_role.as_deref();
    Ok((!missing.is_empty()).then(|| rights::unbound(namespace, &missing, &refusal.message, role)))
}

/// Why the Git Secret `name` could not be read.
async fn unreadable(
    ctx: &Context,
    namespace: &str,
    name: &str,
    error: &kube::Error,
) -> Refusal<ConditionReason> {
    if let kube::Error::Api(refusal) = error
        && let Ok(Some(message)) = not_allowed(ctx, namespace, refusal).await
    {
        return Refusal::new(ConditionReason::NamespaceNotAllowed, message);
    }
    Refusal::new(
        ConditionReason::CredentialsUnreadable,
        format!("Secret `{name}`: {error}"),
    )
}

/// The plain Git credentials the Job mounts; a `githubApp` source gets its token later.
async fn git_credentials_for_job(
    ctx: &Context,
    build: &Build,
) -> Result<Option<GitCredentials>, Refusal<ConditionReason>> {
    if build.spec.source.github_app().is_some() {
        return Ok(None);
    }
    git_credentials(ctx, build).await
}

/// A token of the `Build`'s installation for its repository, once the namespace is allowed to use
/// the installation.
async fn app_token(
    ctx: &Context,
    build: &Build,
    access: Access,
) -> Result<String, Refusal<ConditionReason>> {
    let (Some(git), Some(app)) = (build.spec.source.git(), build.spec.source.github_app()) else {
        return Err(Refusal::new(
            ConditionReason::CredentialsMissing,
            "no githubApp source",
        ));
    };
    let namespace = build.namespace().unwrap_or_default();
    ctx.github.allowed(app.installation_id, &namespace).await?;
    let key = RepoKey::parse(&git.url)
        .map_err(|e| Refusal::new(ConditionReason::UnsupportedURL, e.to_string()))?;
    ctx.github.token(app.installation_id, &key, access).await
}

/// A commit has one status context per Build. Only its newest attempt can change it.
async fn report_commits(
    ctx: &Context,
    build: &Build,
    api: &Api<BuildRun>,
    runs: &mut [BuildRun],
) -> Result<bool, ControllerError> {
    let current = commit_target(build);
    if current.is_none()
        && !runs.iter().any(|r| {
            r.status
                .as_ref()
                .is_some_and(|s| s.github_status_pending.is_some())
        })
    {
        return Ok(true);
    }
    let mut delivered = true;
    let mut newest = std::collections::BTreeSet::new();
    runs.sort_by(|a, b| creation_order(b).cmp(&creation_order(a)));
    for run in runs {
        let Some(status) = &run.status else { continue };
        let terminal = decide::is_finished(status.phase);
        let destination = status
            .github_status_pending
            .as_ref()
            .or_else(|| current.as_ref().filter(|_| same_generation(run, build)));
        let Some(target) = destination else { continue };
        let superseded = !newest.insert((target.repository.clone(), run.spec.revision.clone()));
        if terminal && status.github_status_pending.is_some() {
            let state = match (status.phase, status.reason) {
                (Some(Phase::Succeeded), _) => State::Success,
                (_, Some(Reason::PlanFailed | Reason::BuildFailed)) => State::Failure,
                _ => State::Error,
            };
            let description = github::finished_description(&build.name_any(), status);
            if superseded
                || report(ctx, build, target, &run.spec.revision, state, &description).await
            {
                let mut sent = status.clone();
                sent.github_status_pending = None;
                *run = apply_run_status(api, run, sent).await?;
            } else {
                delivered = false;
            }
        } else if !terminal
            && !superseded
            && status.job_ref.is_some()
            && status.github_status_pending.is_none()
            && status.phase != Some(Phase::Unknown)
        {
            let target = target.clone();
            let mut pending = status.clone();
            pending.github_status_pending = Some(target.clone());
            *run = apply_run_status(api, run, pending).await?;
            report(
                ctx,
                build,
                &target,
                &run.spec.revision,
                State::Pending,
                "Building",
            )
            .await;
        }
    }
    Ok(delivered)
}

fn same_generation(run: &BuildRun, build: &Build) -> bool {
    recorded_generation(run).is_none_or(|g| Some(g) == build.metadata.generation)
}

fn commit_target(build: &Build) -> Option<CommitStatusTarget> {
    let git = build.spec.source.git()?;
    Some(CommitStatusTarget {
        installation_id: git.github_app.as_ref()?.installation_id,
        repository: RepoKey::of_build(&git.url).ok()?.to_string(),
    })
}

async fn report(
    ctx: &Context,
    build: &Build,
    target: &CommitStatusTarget,
    sha: &str,
    state: State,
    description: &str,
) -> bool {
    let namespace = build.namespace().unwrap_or_default();
    let Ok(key) = RepoKey::parse(&format!("https://{}", target.repository)) else {
        return false;
    };
    if ctx
        .github
        .allowed(target.installation_id, &namespace)
        .await
        .is_err()
    {
        return false;
    }
    let context = format!("zeabur-builder/{namespace}/{}", build.name_any());
    let body = github::status_body(
        state,
        &context,
        description,
        github::details_url(build.annotations()),
    );
    ctx.github
        .report(target.installation_id, &key, sha, &body)
        .await
}

fn not_found(e: kube::Error) -> Result<(), ControllerError> {
    if let kube::Error::Api(status) = &e
        && status.code == 404
    {
        return Ok(());
    }
    Err(e.into())
}

/// Creates a run of `sha`, carrying the `Build`'s `rebuild` value as the request it answers, with
/// the name [`decide::run_name`] gives it. If that run exists, returns it. If another run has the
/// name, the API server generates one.
async fn create_run(
    api: &Api<BuildRun>,
    build: &Build,
    sha: &str,
    git_ref: Option<String>,
    trigger: Trigger,
    sequence: u64,
) -> Result<BuildRun, ControllerError> {
    let name = build.name_any();
    let owner = build
        .controller_owner_ref(&())
        .ok_or(ControllerError::NoUid)?;
    let generation = build.metadata.generation.unwrap_or_default().to_string();
    let recorded = BTreeMap::from([
        (annotations::BUILD_GENERATION.to_owned(), generation),
        (annotations::RUN_SEQUENCE.to_owned(), sequence.to_string()),
    ]);
    let annotated: BTreeMap<String, String> = build
        .annotations()
        .get(annotations::REBUILD)
        .map(|v| (annotations::REBUILD.to_owned(), v.clone()))
        .into_iter()
        .chain(recorded)
        .collect();
    let run_name = decide::run_name(build, sha, sequence);
    let mut run = BuildRun {
        metadata: ObjectMeta {
            name: Some(run_name.clone()),
            namespace: build.namespace(),
            annotations: Some(annotated),
            labels: Some(BTreeMap::from([
                (labels::BUILD.to_owned(), name.clone()),
                (labels::MANAGED_BY.to_owned(), labels::MANAGER.to_owned()),
            ])),
            owner_references: Some(vec![owner]),
            ..ObjectMeta::default()
        },
        spec: BuildRunSpec {
            build_ref: name,
            revision: sha.to_owned(),
            git_ref,
            trigger: Some(trigger),
        },
        status: None,
    };
    if let Created::New(created) = write::create_once(api, &run).await? {
        return Ok(created);
    }
    if let Some(existing) = api.get_opt(&run_name).await?
        && existing.spec.revision == run.spec.revision
        && zeabur_builder_api::build_run::sequence(&existing) == Some(sequence)
        && existing.annotations().get(annotations::REBUILD)
            == run.annotations().get(annotations::REBUILD)
        && existing.annotations().get(annotations::BUILD_GENERATION)
            == run.annotations().get(annotations::BUILD_GENERATION)
        && existing
            .owner_references()
            .iter()
            .any(|o| o.controller == Some(true) && Some(&o.uid) == build.metadata.uid.as_ref())
    {
        return Ok(existing);
    }
    run.metadata.name = None;
    run.metadata.generate_name = Some(decide::run_prefix(build));
    match write::create_once(api, &run).await? {
        Created::New(created) => Ok(created),
        Created::Exists => Err(ControllerError::Kube(kube::Error::Service(
            "a BuildRun has the generated name; the next reconcile tries again".into(),
        ))),
    }
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(serde::Deserialize))]
struct JobPatch {
    metadata: ObjectMeta,
    spec: JobUpdate,
}

#[derive(Debug, Default, Serialize)]
#[cfg_attr(test, derive(serde::Deserialize))]
#[serde(rename_all = "camelCase")]
struct JobUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    suspend: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl_seconds_after_finished: Option<i32>,
}

async fn update_job(jobs: &Api<Job>, job: &Job, spec: JobUpdate) -> Result<(), ControllerError> {
    let patch = JobPatch {
        metadata: ObjectMeta {
            uid: job.uid(),
            resource_version: job.resource_version(),
            ..ObjectMeta::default()
        },
        spec,
    };
    jobs.patch(
        &job.name_any(),
        &PatchParams::default(),
        &Patch::Merge(patch),
    )
    .await
    .map(drop)
    .or_else(not_found)
}

async fn delete_job(jobs: &Api<Job>, job: &Job) -> Result<(), ControllerError> {
    let own = DeleteParams {
        propagation_policy: Some(PropagationPolicy::Background),
        preconditions: Some(Preconditions {
            uid: job.uid(),
            resource_version: job.resource_version(),
        }),
        ..DeleteParams::default()
    };
    jobs.delete(&job.name_any(), &own)
        .await
        .map(drop)
        .or_else(not_found)
}

async fn cancel_run(ctx: &Context, build: &Build, name: &str) -> Result<(), ControllerError> {
    let namespace = &build.namespace().unwrap_or_default();
    let runs: Api<BuildRun> = Api::namespaced(ctx.client.clone(), namespace);
    let Some(run) = runs.get_opt(name).await? else {
        return Ok(());
    };
    let phase = run.status.as_ref().and_then(|s| s.phase);
    if !decide::belongs_to(&run, build)
        || decide::is_finished(phase)
        || phase == Some(Phase::Unknown)
    {
        return Ok(());
    }
    let jobs: Api<Job> = Api::namespaced(ctx.client.clone(), namespace);
    if let Some(job) = jobs.get_opt(name).await?
        && decide::controls(&run, &job)
    {
        if decide::job_finished(&job) {
            return Ok(());
        }
        delete_job(&jobs, &job).await?;
    }
    let mut status = run.status.clone().unwrap_or_default();
    status.phase = Some(Phase::Cancelled);
    status.reason = Some(Reason::Cancelled);
    status.message = Some("a newer run replaced it".to_owned());
    status.completion_time = Some(now());
    status.github_status_pending = status.github_status_pending.or_else(|| {
        same_generation(&run, build)
            .then(|| commit_target(build))
            .flatten()
    });
    apply_run_status(&runs, &run, status).await?;
    Ok(())
}

async fn cleanup_job(
    jobs: &Api<Job>,
    run: &BuildRun,
    phase: Option<Phase>,
    ttl: i32,
) -> Result<Action, ControllerError> {
    if let Some(job) = jobs.get_opt(&run.name_any()).await?
        && decide::controls(run, &job)
    {
        if phase == Some(Phase::Cancelled) {
            delete_job(jobs, &job).await?;
        } else if job
            .spec
            .as_ref()
            .is_some_and(|s| s.ttl_seconds_after_finished.is_none())
        {
            update_job(
                jobs,
                &job,
                JobUpdate {
                    ttl_seconds_after_finished: Some(ttl),
                    ..JobUpdate::default()
                },
            )
            .await?;
        }
    }
    Ok(Action::await_change())
}

async fn resume_job(
    runs: &Api<BuildRun>,
    run: &BuildRun,
    jobs: &Api<Job>,
    job: &Job,
    status: BuildRunStatus,
) -> Result<Action, ControllerError> {
    // A cancellation before creation changes the run. A later deletion invalidates the Job version.
    let current = runs.get(&run.name_any()).await?;
    if current.uid() != run.uid()
        || current.resource_version() != run.resource_version()
        || current.metadata.deletion_timestamp.is_some()
    {
        return Ok(Action::await_change());
    }
    if run.status.as_ref().is_none_or(|s| s.job_ref.is_none()) {
        apply_run_status(
            runs,
            run,
            BuildRunStatus {
                phase: Some(Phase::Pending),
                reason: None,
                message: None,
                ..status
            },
        )
        .await?;
    }
    update_job(
        jobs,
        job,
        JobUpdate {
            suspend: Some(false),
            ..JobUpdate::default()
        },
    )
    .await?;
    Ok(Action::await_change())
}

async fn job_pod(
    client: &Client,
    namespace: &str,
    job: &Job,
) -> Result<Option<Pod>, ControllerError> {
    let Some(uid) = job.metadata.uid.as_deref() else {
        return Ok(None);
    };
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let selected =
        ListParams::default().labels(&format!("batch.kubernetes.io/controller-uid={uid}"));
    Ok(pods
        .list(&selected)
        .await?
        .items
        .into_iter()
        .filter(|p| {
            p.owner_references()
                .iter()
                .any(|o| o.controller == Some(true) && o.uid == uid)
        })
        .max_by_key(|p| p.metadata.creation_timestamp.as_ref().map(|t| t.0)))
}

async fn reconcile_run(
    mut run: Arc<BuildRun>,
    ctx: Arc<Context>,
) -> Result<Action, ControllerError> {
    if !ctx.leader.is_leader() {
        return Ok(Action::await_change());
    }
    let status = run.status.clone().unwrap_or_default();
    // A newer controller wrote a phase this one cannot read. Writing a status back would replace it
    // with `Unknown`.
    if status.phase == Some(Phase::Unknown) || run.metadata.deletion_timestamp.is_some() {
        return Ok(Action::await_change());
    }
    let namespace = run.namespace().unwrap_or_default();
    let name = run.name_any();
    let runs: Api<BuildRun> = Api::namespaced(ctx.client.clone(), &namespace);
    let jobs: Api<Job> = Api::namespaced(ctx.client.clone(), &namespace);

    if decide::is_finished(status.phase) {
        return cleanup_job(&jobs, &run, status.phase, ctx.settings.job_ttl_seconds).await;
    }
    let job = match jobs.get_opt(&name).await? {
        Some(job) if decide::controls(&run, &job) => Some(job),
        // The Job of an earlier run of this name, still being deleted.
        Some(_) => return Ok(Action::requeue(Duration::from_secs(5))),
        None => None,
    };
    let Some(job) = job else {
        if status.job_ref.is_some() {
            return finish(
                &ctx,
                &run,
                BuildRunStatus {
                    phase: Some(Phase::Cancelled),
                    reason: Some(Reason::Cancelled),
                    message: Some("the Job was deleted".to_owned()),
                    ..status
                },
            )
            .await;
        }
        return match Box::pin(start(&ctx, Arc::make_mut(&mut run), status)).await {
            Err(ControllerError::Kube(kube::Error::Api(e))) if e.code == 403 => {
                refused_by_rbac(&ctx, &run, &namespace, e).await
            }
            started => started,
        };
    };

    let status = decide::recorded(status, &job);
    if job.spec.as_ref().is_some_and(|s| s.suspend == Some(true)) && !decide::job_finished(&job) {
        return Box::pin(resume_job(&runs, &run, &jobs, &job, status)).await;
    }
    let pod = job_pod(&ctx.client, &namespace, &job).await?.map(Box::new);
    match decide::observe(&job, pod.as_deref()) {
        Observed::Running(phase) => {
            let next = BuildRunStatus {
                phase: Some(phase),
                reason: None,
                message: None,
                ..status
            };
            if run.status.as_ref() != Some(&next) {
                apply_run_status(&runs, &run, next).await?;
            }
            Ok(Action::await_change())
        }
        Observed::Finished(result) => {
            let finished = BuildRunStatus {
                github_status_pending: status.github_status_pending,
                job_ref: status.job_ref,
                buildkitd_instance: status.buildkitd_instance,
                start_time: status.start_time,
                ..*result
            };
            let mut finished = decide::from_job(finished, &job);
            if finished.phase == Some(Phase::Failed)
                && pod.as_ref().is_some_and(|p| decide::oom_killed(p, None))
            {
                finished.reason = Some(Reason::OutOfMemory);
                finished.message = Some(
                    "the build Job was killed for using more memory than its limit; raise \
                     builder.zeabur.com/build-memory on the namespace or the controller's \
                     --job-memory-limit"
                        .to_owned(),
                );
            } else if finished.phase == Some(Phase::Failed)
                && matches!(
                    finished.reason,
                    Some(Reason::BuildFailed | Reason::InfraError)
                )
                && let Some(message) = daemon_out_of_memory(&ctx, &namespace, &finished).await?
            {
                finished.reason = Some(Reason::OutOfMemory);
                finished.message = Some(message);
            }
            finish(&ctx, &run, finished).await
        }
    }
}

/// Why the run failed, if its buildkitd was killed for its memory since the run started.
async fn daemon_out_of_memory(
    ctx: &Context,
    namespace: &str,
    status: &BuildRunStatus,
) -> Result<Option<String>, ControllerError> {
    let Some(pod) = &status.buildkitd_instance else {
        return Ok(None);
    };
    let since = status.start_time;
    let pod = Api::<Pod>::namespaced(ctx.client.clone(), &ctx.settings.daemon.namespace)
        .get_opt(pod)
        .await?;
    let Some(pod) = pod.filter(|p| decide::oom_killed(p, since)) else {
        return Ok(None);
    };
    let limits = namespace_limits(ctx, namespace).await?;
    let wanted = daemon::memory_limit(&ctx.settings.daemon, namespace, &limits);
    Ok(Some(decide::daemon_out_of_memory(
        daemon::pod_memory_limit(&pod),
        wanted.as_deref(),
        ctx.settings.daemon.idle_after,
    )))
}

/// The name of a run's copy of the client certificates.
fn client_tls_name(run: &BuildRun) -> String {
    format!("{}{CLIENT_TLS_SUFFIX}", run.name_any())
}

async fn finish(
    ctx: &Context,
    run: &BuildRun,
    mut status: BuildRunStatus,
) -> Result<Action, ControllerError> {
    let namespace = run.namespace().unwrap_or_default();
    let name = run.name_any();
    status.completion_time = Some(now());
    if status.github_status_pending.is_none() {
        status.github_status_pending = Api::<Build>::namespaced(ctx.client.clone(), &namespace)
            .get_opt(&run.spec.build_ref)
            .await?
            .filter(|b| decide::belongs_to(run, b) && same_generation(run, b))
            .and_then(|b| commit_target(&b));
    }
    let status = decide::run_status(run, status, now());
    apply_status(
        &Api::<BuildRun>::namespaced(ctx.client.clone(), &namespace),
        run,
        &status,
    )
    .await?;
    let (type_, reason, note) = match status.phase {
        Some(Phase::Succeeded) => (
            EventType::Normal,
            "BuildSucceeded",
            format!(
                "pushed {} ({})",
                status.tags.first().map_or("", String::as_str),
                status.image_digest.as_deref().unwrap_or_default()
            ),
        ),
        _ => (
            EventType::Warning,
            "BuildFailed",
            format!(
                "{:?}: {}",
                status.reason.unwrap_or(Reason::InfraError),
                status.message.as_deref().unwrap_or_default()
            ),
        ),
    };
    tracing::info!(buildrun = %name, namespace = %namespace, reason, note, "finished");
    record(ctx, &run.object_ref(&()), type_, reason, "Build", &note).await;

    Ok(Action::await_change())
}

async fn record(
    ctx: &Context,
    object: &ObjectReference,
    type_: EventType,
    reason: &str,
    action: &str,
    note: &str,
) {
    let event = Event {
        type_,
        reason: reason.to_owned(),
        note: Some(note.chars().take(1000).collect()),
        action: action.to_owned(),
        secondary: None,
    };
    if let Err(e) = ctx.recorder.publish(&event, object).await {
        tracing::warn!(error = %e, "event not recorded");
    }
}

/// Sends a run's image to the `Build`'s notify targets, records each answer as an
/// Event on the `Build` and marks the run sent, whatever the answers: a failure never fails the
/// run nor is sent again. A crash between sending and marking sends once more.
async fn notify_targets(
    ctx: &Context,
    build: &Build,
    run: &BuildRun,
) -> Result<(), ControllerError> {
    let namespace = build.namespace().unwrap_or_default();
    let reference = build.object_ref(&());
    for target in &build.spec.notify {
        let sent = match target.kind {
            NotifyType::Keel => send_keel(ctx, &namespace, target, run).await,
        };
        match sent {
            Ok(pushed) => {
                let note = format!("sent {pushed} to {}", target.url);
                record(
                    ctx,
                    &reference,
                    EventType::Normal,
                    "BuildNotified",
                    "Notify",
                    &note,
                )
                .await;
            }
            Err(e) => {
                tracing::warn!(build = %build.name_any(), %namespace, url = %target.url, error = %e, "notify failed");
                let note = format!("{}: {e}", target.url);
                record(
                    ctx,
                    &reference,
                    EventType::Warning,
                    "NotifyFailed",
                    "Notify",
                    &note,
                )
                .await;
            }
        }
    }
    let status = BuildRunStatus {
        notified_at: Some(now()),
        ..run.status.clone().unwrap_or_default()
    };
    apply_run_status(
        &Api::<BuildRun>::namespaced(ctx.client.clone(), &namespace),
        run,
        status,
    )
    .await
    .map(drop)
}

/// Keel's native webhook; the image reference sent.
async fn send_keel(
    ctx: &Context,
    namespace: &str,
    target: &NotifyTarget,
    run: &BuildRun,
) -> Result<String, notify::NotifyError> {
    let payload = decide::keel_payload(run).ok_or(notify::NotifyError::NoImage)?;
    let credentials = match &target.secret_ref {
        Some(secret) => Some(basic_auth(ctx, namespace, &secret.name).await?),
        None => None,
    };
    let body = serde_json::to_vec(&payload)?;
    notify::post(&ctx.http, &target.url, credentials.as_ref(), &body).await?;
    Ok(format!("{}:{}", payload.name, payload.tag))
}

/// `username` and `password` of a Secret in the `Build`'s namespace.
async fn basic_auth(
    ctx: &Context,
    namespace: &str,
    name: &str,
) -> Result<Credentials, notify::NotifyError> {
    let secret = Api::<Secret>::namespaced(ctx.client.clone(), namespace)
        .get_opt(name)
        .await
        .map_err(|source| notify::NotifyError::ReadSecret {
            name: name.to_owned(),
            source,
        })?
        .ok_or_else(|| notify::NotifyError::NoSecret {
            name: name.to_owned(),
        })?;
    let data = secret.data.unwrap_or_default();
    let key = |key: &'static str| {
        data.get(key)
            .and_then(|v| String::from_utf8(v.0.clone()).ok())
            .ok_or_else(|| notify::NotifyError::SecretKey {
                name: name.to_owned(),
                key,
            })
    };
    Ok(Credentials {
        username: key("username")?,
        password: key("password")?,
    })
}

/// The runs that wait for a daemon or a slot, in `namespace` or in all namespaces: the ones to look
/// at again when a daemon changes or another run finishes.
fn waiting_in(store: &Store<BuildRun>, namespace: Option<&String>) -> Vec<ObjectRef<BuildRun>> {
    store
        .state()
        .iter()
        .filter(|r| namespace.is_none_or(|n| r.namespace().as_ref() == Some(n)))
        .filter(|r| decide::is_waiting(r))
        .map(|r| ObjectRef::from_obj(r.as_ref()))
        .collect()
}

async fn pending(
    ctx: &Context,
    run: &BuildRun,
    mut status: BuildRunStatus,
    reason: Reason,
    message: String,
) -> Result<Action, ControllerError> {
    status.phase = Some(Phase::Pending);
    status.reason = Some(reason);
    status.message = Some(message);
    let status = decide::run_status(run, status, now());
    if run.status.as_ref() != Some(&status) {
        let api =
            Api::<BuildRun>::namespaced(ctx.client.clone(), &run.namespace().unwrap_or_default());
        apply_status(&api, run, &status).await?;
    }
    Ok(Action::requeue(PENDING_RETRY))
}

/// The status of a run that failed for `reason`.
fn run_failed(reason: Reason, message: String) -> BuildRunStatus {
    BuildRunStatus {
        phase: Some(Phase::Failed),
        reason: Some(reason),
        message: Some(message),
        ..BuildRunStatus::default()
    }
}

/// A run that kube-apiserver refused in its namespace fails when the controller lacks a right of
/// its namespace role there. Any other refusal is retried.
async fn refused_by_rbac(
    ctx: &Context,
    run: &BuildRun,
    namespace: &str,
    refusal: Box<kube::core::Status>,
) -> Result<Action, ControllerError> {
    match not_allowed(ctx, namespace, &refusal).await? {
        Some(message) => finish(ctx, run, run_failed(Reason::NamespaceNotAllowed, message)).await,
        None => Err(kube::Error::Api(refusal).into()),
    }
}

/// A run without credentials for its source waits when a read failed, and fails otherwise.
async fn source_refused(
    ctx: &Context,
    run: &BuildRun,
    status: BuildRunStatus,
    Refusal { reason, message }: Refusal<ConditionReason>,
) -> Result<Action, ControllerError> {
    if matches!(
        reason,
        ConditionReason::CredentialsUnreadable | ConditionReason::ResolveFailed
    ) {
        return pending(ctx, run, status, Reason::InfraError, message).await;
    }
    let reason = if reason == ConditionReason::NamespaceNotAllowed {
        Reason::NamespaceNotAllowed
    } else {
        Reason::SourceFailed
    };
    finish(ctx, run, run_failed(reason, message)).await
}

/// [`pending`] with the reason and message of a refusal.
async fn refused(
    ctx: &Context,
    run: &BuildRun,
    status: BuildRunStatus,
    refusal: Refusal<Reason>,
) -> Result<Action, ControllerError> {
    pending(ctx, run, status, refusal.reason, refusal.message).await
}

/// The run's `Build` and its `ClusterBuilder`, or why one is missing.
async fn build_and_builder(
    ctx: &Context,
    run: &BuildRun,
) -> Result<Result<(Build, ClusterBuilder), Refusal<Reason>>, ControllerError> {
    let missing =
        |what: &str, name: &str| Refusal::new(Reason::InfraError, format!("no {what} `{name}`"));
    let builds: Api<Build> =
        Api::namespaced(ctx.client.clone(), &run.namespace().unwrap_or_default());
    let Some(build) = builds
        .get_opt(&run.spec.build_ref)
        .await?
        .filter(|build| decide::belongs_to(run, build))
    else {
        return Ok(Err(missing("Build", &run.spec.build_ref)));
    };
    let builder = Api::<ClusterBuilder>::all(ctx.client.clone())
        .get_opt(&build.spec.builder_ref)
        .await?;
    Ok(match builder {
        Some(builder) => Ok((build, builder)),
        None => Err(missing("ClusterBuilder", &build.spec.builder_ref)),
    })
}

/// Creates the run's Job, or says why there is none: it can't be made, or kube-apiserver takes no
/// such Job. The chart's admission policy also refuses a Job with a 422.
async fn create_job(
    ctx: &Context,
    namespace: &str,
    job: Result<Job, impl std::fmt::Display>,
) -> Result<Result<(), String>, ControllerError> {
    let job = match job {
        Ok(job) => job,
        Err(e) => return Ok(Err(e.to_string())),
    };
    match write::create_once(&Api::namespaced(ctx.client.clone(), namespace), &job).await {
        Ok(_) => Ok(Ok(())),
        Err(kube::Error::Api(refusal)) if refusal.code == 413 => Ok(Err(
            "The Job is too large. Shorten literal values in spec.env or reference Secret keys with valueFrom.".to_owned(),
        )),
        Err(kube::Error::Api(refusal)) if refusal.is_invalid() => Ok(Err(refusal.message)),
        Err(e) => Err(e.into()),
    }
}

/// The namespace's limits: the controller's, as its annotations change them.
async fn namespace_limits(
    ctx: &Context,
    namespace: &str,
) -> Result<decide::Limits, ControllerError> {
    let found = Api::<Namespace>::all(ctx.client.clone())
        .get_opt(namespace)
        .await?;
    let annotations = found.map_or_default(|n| n.annotations().clone());
    Ok(decide::limits(
        &annotations,
        ctx.settings.max_concurrent,
        &ctx.settings.daemon.resources,
        &ctx.settings.job_memory,
        &ctx.settings.ceiling,
    ))
}

/// Whether the run may start: a free slot in its namespace and the cluster, no Job or Pod of the
/// `Build`'s previous run left, and push credentials, which it returns; otherwise why it waits.
async fn admit(
    ctx: &Context,
    run: &BuildRun,
    build: &Build,
    owned: &decide::Owned,
    recent: &mut decide::Turns,
    limits: &decide::Limits,
) -> Result<Result<ByteString, Refusal<Reason>>, ControllerError> {
    let namespace = build.namespace().unwrap_or_default();
    let runs = Api::<BuildRun>::all(ctx.client.clone());
    let mut params = ListParams::default().fields(decide::UNFINISHED).limit(PAGE);
    let mut unfinished = Vec::new();
    loop {
        let page = runs.list(&params).await?;
        unfinished.extend(page.items);
        match page.metadata.continue_ {
            Some(next) if !next.is_empty() => params = params.continue_token(&next),
            _ => break,
        }
    }
    let counts = decide::contenders(
        &unfinished,
        run,
        ctx.runs.state().iter().map(AsRef::as_ref),
        recent,
    );
    // Pruning can remove every grant while the namespace still has runs in the queue.
    recent.retain(|ns, _| ns == &namespace || counts.contains_key(ns.as_str()));
    let mut overrides = BTreeMap::new();
    if counts
        .get(namespace.as_str())
        .is_none_or(|&(held, waiting)| {
            held + waiting < usize::try_from(limits.concurrent).unwrap_or(usize::MAX)
        })
    {
        for (&ns, &(held, waiting)) in &counts {
            if ns != namespace && waiting > 0 && held + waiting > 1 {
                overrides.insert(ns, namespace_limits(ctx, ns).await?.concurrent);
            }
        }
    }
    if let Err(full) = decide::admission(
        &counts,
        &namespace,
        limits.concurrent,
        ctx.settings.max_cluster_builds,
        &overrides,
    ) {
        return Ok(Err(full));
    }
    let selector = ListParams::default().labels(&format!("{}={}", labels::BUILD, build.name_any()));
    let jobs = Api::<Job>::namespaced(ctx.client.clone(), &namespace)
        .list(&selector)
        .await?;
    let pods = Api::<Pod>::namespaced(ctx.client.clone(), &namespace)
        .list(&selector)
        .await?;
    if let Some(previous) = decide::previous_running(&jobs.items, &pods.items, &run.name_any()) {
        return Ok(Err(Refusal::new(
            Reason::PreviousRunRunning,
            format!("waiting for the previous run {previous} to stop"),
        )));
    }
    registry_auth(ctx, build, owned).await
}

/// [`admit`], then the slot recorded in `status`, one run at a time: an admitted run holds its
/// slot through its daemon's start and its Job's creation.
async fn reserve(
    ctx: &Context,
    run: &mut BuildRun,
    build: &Build,
    owned: &decide::Owned,
    limits: &decide::Limits,
    status: &mut BuildRunStatus,
) -> Result<Result<ByteString, Refusal<Reason>>, ControllerError> {
    let mut recent = ctx.admitting.lock().await;
    let auth = match admit(ctx, run, build, owned, &mut recent, limits).await? {
        Ok(auth) => auth,
        Err(wait) => return Ok(Err(wait)),
    };
    let namespace = run.namespace().unwrap_or_default();
    status.buildkitd_instance = Some(zeabur_builder_core::daemon::pod(&namespace));
    if run
        .status
        .as_ref()
        .is_none_or(|s| s.buildkitd_instance.is_none())
    {
        status.reason = None;
        status.message = None;
        *run = apply_run_status(
            &Api::<BuildRun>::namespaced(ctx.client.clone(), &namespace),
            run,
            status.clone(),
        )
        .await?;
        recent.insert(namespace, now());
    }
    drop(recent);
    Ok(Ok(auth))
}

/// Records the Job a run waits on.
async fn job_created(
    ctx: &Context,
    run: &BuildRun,
    status: BuildRunStatus,
    pod: &str,
    tags: Vec<String>,
) -> Result<(), ControllerError> {
    let name = run.name_any();
    let next = BuildRunStatus {
        phase: Some(Phase::Pending),
        reason: None,
        message: None,
        job_ref: Some(name.clone()),
        buildkitd_instance: Some(pod.to_owned()),
        start_time: Some(now()),
        tags,
        ..status
    };
    apply_run_status(
        &Api::<BuildRun>::namespaced(ctx.client.clone(), &run.namespace().unwrap_or_default()),
        run,
        next,
    )
    .await
    .map(drop)
}

/// What a run needs that only the `Build` decides: a parseable Git URL, its tags, and its
/// repositories in the default registry.
fn static_checks(
    settings: &Settings,
    build: &Build,
    run: &BuildRun,
) -> Result<(Vec<String>, decide::Owned), Refusal<Reason>> {
    let infra = |e: &dyn std::fmt::Display| Refusal::new(Reason::InfraError, e.to_string());
    if let Some(git) = build.spec.source.git() {
        RepoKey::of_build(&git.url).map_err(|e| infra(&e))?;
    }
    let tags = decide::tags(build, run).map_err(|e| infra(&e))?;
    Ok((tags, decide::owned(build, &settings.default_registry)?))
}

/// Tells the run what the cluster's ceiling took away from its build.
async fn record_clamps(ctx: &Context, run: &BuildRun, limits: &decide::Limits) {
    for note in &limits.clamped {
        record(
            ctx,
            &run.object_ref(&()),
            EventType::Normal,
            "BuildLimited",
            "Build",
            note,
        )
        .await;
    }
}

/// The run's daemon cannot be scheduled. Frees an idle daemon of another namespace, and after the
/// grace period gives the slot back if another queued run can start now.
async fn short_of_resources(
    ctx: &Context,
    run: &BuildRun,
    mut status: BuildRunStatus,
    pod: &str,
    since: Timestamp,
    scheduler: &str,
) -> Result<Action, ControllerError> {
    let namespace = run.namespace().unwrap_or_default();
    let message = format!("{pod} cannot be scheduled: {scheduler}");
    if ctx.runs.wait_until_ready().await.is_err() {
        return pending(ctx, run, status, Reason::InsufficientResources, message).await;
    }
    let state = ctx.runs.state();
    let runs: Vec<&BuildRun> = state.iter().map(AsRef::as_ref).collect();
    let quiet = ctx.settings.pending_grace;
    {
        // Eviction and admission take turns, so no run is admitted to a daemon being scaled down.
        let _admitting = ctx.admitting.lock().await;
        daemon::free_one(&ctx.client, &ctx.settings.daemon, &runs, &namespace, quiet).await?;
    }
    if now().duration_since(since).unsigned_abs() < quiet {
        return pending(ctx, run, status, Reason::InsufficientResources, message).await;
    }
    let mut ready = BTreeMap::new();
    for ready_namespace in daemon::ready_namespaces(&ctx.client, &ctx.settings.daemon).await? {
        let limit = namespace_limits(ctx, &ready_namespace).await?.concurrent;
        ready.insert(ready_namespace, limit);
    }
    if decide::release_slot(&runs, run, &ready, since, now(), ctx.settings.pending_grace) {
        status.buildkitd_instance = None;
        status.slot_released_at = Some(now());
        let message = format!("{message}. Its slot went to a run that can start now");
        return pending(ctx, run, status, Reason::InsufficientResources, message).await;
    }
    pending(ctx, run, status, Reason::InsufficientResources, message).await
}

/// A run that gave its slot back stays marked while it waits for one.
fn still_released(run: &BuildRun, reason: Reason) -> Reason {
    let released =
        run.status.as_ref().and_then(|s| s.reason) == Some(Reason::InsufficientResources);
    if released && matches!(reason, Reason::QuotaExceeded | Reason::PreviousRunRunning) {
        Reason::InsufficientResources
    } else {
        reason
    }
}

/// The run's ready daemon, or what the run does while there is none.
async fn daemon_for(
    ctx: &Context,
    run: &BuildRun,
    status: BuildRunStatus,
    limits: &decide::Limits,
) -> Result<Result<daemon::Woken, Action>, ControllerError> {
    let namespace = run.namespace().unwrap_or_default();
    let registry_ca = current_ca(ctx)?;
    let wake = daemon::wake(
        &ctx.client,
        &ctx.settings.daemon,
        &namespace,
        limits,
        registry_ca.as_deref(),
    );
    let action = match wake.await {
        Ok(daemon::Wake::Ready(woken)) => return Ok(Ok(woken)),
        Ok(daemon::Wake::Starting(message)) => {
            pending(ctx, run, status, Reason::BuildkitdStarting, message).await?
        }
        Ok(daemon::Wake::NotReady { pod, since, cause }) => {
            let deadline = job_deadline(&ctx.settings);
            match decide::daemon_not_ready(&pod, since, cause.as_deref(), now(), deadline) {
                Ok(message) => {
                    pending(ctx, run, status, Reason::BuildkitdStarting, message).await?
                }
                Err(failed) => finish(ctx, run, *failed).await?,
            }
        }
        Ok(daemon::Wake::Short {
            pod,
            since,
            message,
        }) => short_of_resources(ctx, run, status, &pod, since, &message).await?,
        // The controller's settings make a buildkitd the API server refuses.
        Err(kube::Error::Api(e)) if e.code == 422 => {
            let failed = BuildRunStatus {
                phase: Some(Phase::Failed),
                reason: Some(Reason::InfraError),
                message: Some(format!(
                    "the buildkitd StatefulSet is invalid: {}",
                    e.message
                )),
                ..BuildRunStatus::default()
            };
            finish(ctx, run, failed).await?
        }
        Err(e) => return Err(e.into()),
    };
    Ok(Err(action))
}

async fn start(
    ctx: &Context,
    run: &mut BuildRun,
    mut status: BuildRunStatus,
) -> Result<Action, ControllerError> {
    let namespace = run.namespace().unwrap_or_default();
    let name = run.name_any();
    // A run that waits before admission gives its slot back.
    status.buildkitd_instance = None;
    let (build, builder) = match build_and_builder(ctx, run).await? {
        Ok(found) => found,
        Err(refusal) => return refused(ctx, run, status, refusal).await,
    };
    let (tags, owned) = match static_checks(&ctx.settings, &build, run) {
        Ok(checked) => checked,
        Err(Refusal { message, .. }) => {
            return finish(ctx, run, run_failed(Reason::InfraError, message)).await;
        }
    };

    let credentials = match git_credentials_for_job(ctx, &build).await {
        Ok(credentials) => credentials,
        Err(refusal) => return source_refused(ctx, run, status, refusal).await,
    };
    let image = decide::image(&build, &ctx.settings.default_registry);
    let saved_plan = decide::reused_plan(&build, &image);
    if let Err(refusal) = model_key(ctx, &builder, saved_plan.is_some(), &namespace).await? {
        return refused(ctx, run, status, refusal).await;
    }
    let git_secret = format!("{name}-git");
    let mut git_auth = match (&credentials, build.spec.source.credentials_ref()) {
        (Some(credentials), Some(secret)) => credentials.job_auth(&secret.name),
        _ => GitAuth::Anonymous,
    };

    let settings = &ctx.settings;
    let limits = namespace_limits(ctx, &namespace).await?;
    let registry_auth = match reserve(ctx, run, &build, &owned, &limits, &mut status).await? {
        Ok(auth) => auth,
        Err(Refusal { reason, message }) => {
            let reason = still_released(run, reason);
            return pending(ctx, run, status, reason, message).await;
        }
    };
    let woken = match daemon_for(ctx, run, status.clone(), &limits).await? {
        Ok(woken) => woken,
        Err(action) => return Ok(action),
    };
    if build.spec.source.github_app().is_some() {
        // Minted only now, so a run waiting for a slot does not mint a token every retry.
        match app_token(ctx, &build, Access::Fetch).await {
            Ok(token) => ensure_git_secret(ctx, run, &git_secret, token).await?,
            Err(refusal) => return source_refused(ctx, run, status, refusal).await,
        }
        git_auth = GitAuth::Basic {
            secret: &git_secret,
        };
    }
    tls::put_client(&ctx.client, run, &client_tls_name(run), &woken.client).await?;
    let registry_secret = format!("{name}-registry");
    ensure_registry_secret(ctx, run, &registry_secret, registry_auth).await?;

    let job = zeabur_builder_jobspec::job(&JobInputs {
        build_run: run,
        build: &build,
        builder_name: &build.spec.builder_ref,
        builder: &builder.spec,
        image: &image,
        registry: &settings.default_registry,
        registry_ca: current_ca(ctx)?.as_deref(),
        registry_http: settings.registry_http,
        tags: &tags,
        buildkitd_addr: &woken.address,
        job_image: &settings.job_image,
        git_auth,
        buildkit_tls_secret: &client_tls_name(run),
        registry_auth_secret: &registry_secret,
        deadline_seconds: settings.job_deadline_seconds,
        placement: &settings.daemon.placement,
        memory: &limits.job_memory,
        saved_plan: saved_plan.as_deref(),
    });
    if let Err(message) = create_job(ctx, &namespace, job).await? {
        return finish(ctx, run, run_failed(Reason::InfraError, message)).await;
    }
    job_created(ctx, run, status, &woken.pod, tags).await?;
    record_clamps(ctx, run, &limits).await;
    tracing::info!(buildrun = %name, namespace = %namespace, buildkitd = %woken.pod, image = %image, "job created");
    Ok(Action::await_change())
}

/// A run's registry credentials: the Secret of `spec.output.pushSecretRef`, else an empty Docker
/// config. A token for the `Build`'s image repository and archive repository
/// replaces any entry for the default registry. The message says what is missing.
async fn registry_auth(
    ctx: &Context,
    build: &Build,
    owned: &decide::Owned,
) -> Result<Result<ByteString, Refusal<Reason>>, ControllerError> {
    let settings = &ctx.settings;
    let base = match push_credentials(ctx, build).await? {
        Ok(base) => base,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let mut grants = Vec::new();
    if let Some(image) = &owned.image {
        grants.push((image.as_str(), registry::Access::PUSH));
    }
    if matches!(build.spec.source.kind, SourceKind::Archive { .. }) {
        grants.push((owned.source.as_str(), registry::Access::PULL));
    }
    if grants.is_empty() {
        return Ok(Ok(ByteString(base)));
    }
    let signer = match signer(ctx).await {
        Ok(signer) => signer,
        Err(e) => return Ok(Err(registry_missing(e.to_string()))),
    };
    let deadline = job_deadline(settings);
    let at = now();
    if let Some(image) = &owned.image {
        let until = at.checked_add(deadline + TOKEN_MARGIN)?;
        record_push(ctx, build, image, until).await?;
    }
    let token = signer.token(&grants, at, deadline + TOKEN_MARGIN);
    let config = registry::with_token(&base, &owned.host, &token)?;
    Ok(Ok(ByteString(config)))
}

/// The refusal for push credentials or a token key that are missing or unusable.
fn registry_missing(message: String) -> Refusal<Reason> {
    Refusal::new(Reason::RegistryCredentialsMissing, message)
}

/// For a run whose planner calls a model, whether the Secret or the service account it signs in
/// with is in the run's namespace. A run that restores a saved plan calls no model.
async fn model_key(
    ctx: &Context,
    builder: &ClusterBuilder,
    restores_plan: bool,
    namespace: &str,
) -> Result<Result<(), Refusal<Reason>>, ControllerError> {
    let Some(auth) = decide::model_auth(&builder.spec, restores_plan) else {
        return Ok(Ok(()));
    };
    match auth.credential() {
        Credential::Secret(secret_ref) => {
            let secret = Api::<Secret>::namespaced(ctx.client.clone(), namespace)
                .get_opt(&secret_ref.name)
                .await?;
            Ok(decide::model_key(secret_ref, namespace, secret.as_ref()))
        }
        Credential::ServiceAccount(name) => {
            let account = Api::<ServiceAccount>::namespaced(ctx.client.clone(), namespace)
                .get_metadata_opt(name)
                .await?;
            Ok(decide::model_service_account(
                name,
                namespace,
                account.is_some(),
            ))
        }
    }
}

/// The `.dockerconfigjson` of the Secret that `spec.output.pushSecretRef` names, in the `Build`'s
/// namespace. It must carry the label `builder.zeabur.com/push-credentials: "true"`, so a
/// `Build` cannot point the controller at any Secret.
async fn push_credentials(
    ctx: &Context,
    build: &Build,
) -> Result<Result<Vec<u8>, Refusal<Reason>>, ControllerError> {
    let Some(secret_ref) = build
        .spec
        .output
        .as_ref()
        .and_then(|o| o.push_secret_ref.as_ref())
    else {
        return Ok(Ok(EMPTY_DOCKER_CONFIG.to_vec()));
    };
    let name = &secret_ref.name;
    let namespace = build.namespace().unwrap_or_default();
    let Some(secret) = Api::<Secret>::namespaced(ctx.client.clone(), &namespace)
        .get_opt(name)
        .await?
    else {
        return Ok(Err(registry_missing(format!(
            "no Secret `{name}` in `{namespace}`"
        ))));
    };
    Ok(registry::push_config(name, &secret).map_err(|e| registry_missing(e.to_string())))
}

/// For a `Build` the controller has not acted on yet, deletes what an earlier `Build` of the same
/// name left in its repositories, before any token names them. Its first status write records
/// that it is done. Until then the record of its own pushes, under its UID, keeps them.
async fn claim_repositories(ctx: &Context, build: &Build) -> Result<(), ControllerError> {
    let new = build
        .status
        .as_ref()
        .and_then(|s| s.observed_generation)
        .is_none();
    if !new {
        return Ok(());
    }
    let namespace = build.namespace().unwrap_or_default();
    let uid = build
        .metadata
        .uid
        .as_deref()
        .ok_or(ControllerError::NoUid)?;
    clear_repositories(ctx, &namespace, &build.name_any(), Some(uid))
        .await
        .map(drop)
}

/// Issues an upload token when `builder.zeabur.com/upload-token-request` has a value the status
/// has not answered.
async fn answer_upload_request(
    ctx: &Context,
    build: &Build,
    status: &mut BuildStatus,
    at: Timestamp,
) -> Result<(), ControllerError> {
    if matches!(build.spec.source.kind, SourceKind::Archive { .. })
        && let Some(request) = build.annotations().get(annotations::UPLOAD_TOKEN_REQUEST)
        && !request.is_empty()
        && request.len() <= MAX_UPLOAD_REQUEST
        && status.upload_token.as_ref().map(|t| &t.request) != Some(request)
    {
        match upload_token(ctx, build, request, at).await {
            Ok(token) => status.upload_token = Some(token),
            Err(ControllerError::Kube(kube::Error::Api(refusal))) => {
                let namespace = build.namespace().unwrap_or_default();
                let Some(message) = not_allowed(ctx, &namespace, &refusal).await? else {
                    return Err(kube::Error::Api(refusal).into());
                };
                decide::set_condition(
                    &mut status.conditions,
                    ConditionType::SourceReady,
                    ConditionStatus::False,
                    ConditionReason::NamespaceNotAllowed,
                    &message,
                    at,
                    build.metadata.generation,
                );
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// The key that signs registry tokens, or what is missing.
async fn signer(ctx: &Context) -> Result<Signer, registry::RegistryError> {
    let (namespace, name) = &ctx.settings.registry_token_key;
    registry::read_signer(&ctx.client, namespace, name).await
}

/// Writes the `Build`'s upload Secret: a token that pushes to and pulls from its archive
/// repository, as a Docker config and in the key `token`, and the registry's CA.
async fn upload_token(
    ctx: &Context,
    build: &Build,
    request: &str,
    at: Timestamp,
) -> Result<UploadToken, ControllerError> {
    let namespace = build.namespace().unwrap_or_default();
    let name = build.name_any();
    let [source, _] = decide::repositories(&ctx.settings.default_registry, &namespace, &name);
    let signer = signer(ctx).await?;
    let expires = at.checked_add(UPLOAD_TTL)?;
    record_push(ctx, build, &source, expires).await?;
    let token = signer.token(&[(source.as_str(), registry::Access::PUSH)], at, UPLOAD_TTL);
    let host = decide::registry_host(&ctx.settings.default_registry);
    let secret_name = format!("{name}-upload");
    let data = upload_data(host, token);
    let secrets: Api<Secret> = Api::namespaced(ctx.client.clone(), &namespace);
    let secret = Secret {
        metadata: ObjectMeta {
            name: Some(secret_name.clone()),
            namespace: Some(namespace.clone()),
            labels: Some(BTreeMap::from([
                (labels::BUILD.to_owned(), name.clone()),
                (labels::MANAGED_BY.to_owned(), labels::MANAGER.to_owned()),
            ])),
            owner_references: build.controller_owner_ref(&()).map(|o| vec![o]),
            ..ObjectMeta::default()
        },
        type_: Some("kubernetes.io/dockerconfigjson".to_owned()),
        data: Some(data),
        ..Secret::default()
    };
    // A Secret of that name that no Build of this name labelled is someone else's. Each write
    // holds only if the Secret is still as checked; otherwise the next reconcile checks again.
    match secrets.get_opt(&secret_name).await? {
        Some(found) if found.labels().get(labels::BUILD) != Some(&name) => {
            return Err(ControllerError::UploadSecretForeign { name: secret_name });
        }
        Some(found) => {
            let renewed = Secret {
                metadata: ObjectMeta {
                    name: Some(secret_name.clone()),
                    resource_version: found.metadata.resource_version,
                    ..ObjectMeta::default()
                },
                data: secret.data,
                ..Secret::default()
            };
            write::merge_at(&secrets, &renewed).await?;
        }
        None => {
            if matches!(
                write::create_once(&secrets, &secret).await?,
                Created::Exists
            ) {
                return Err(ControllerError::Kube(kube::Error::Service(
                    format!("Secret `{secret_name}` appeared after it was checked").into(),
                )));
            }
        }
    }
    tracing::info!(build = %name, namespace = %namespace, request, "upload token issued");
    Ok(UploadToken {
        request: request.to_owned(),
        secret_name,
        expires_at: expires,
    })
}

/// The upload Secret's data: `token` for `host` as a Docker config and bare. The registry's CA
/// is in the Secret [`registry_ca::PUBLISHED`].
fn upload_data(host: &str, token: String) -> BTreeMap<String, ByteString> {
    BTreeMap::from([
        (
            ".dockerconfigjson".to_owned(),
            ByteString(registry::docker_config(host, &token)),
        ),
        ("token".to_owned(), ByteString(token.into_bytes())),
    ])
}

/// The default registry's CA to trust now: `None` when it needs none, an error before the
/// controller has read it.
fn current_ca(ctx: &Context) -> Result<Option<String>, ControllerError> {
    ctx.registry_ca
        .as_ref()
        .map(|current| {
            current
                .borrow()
                .clone()
                .ok_or(ControllerError::RegistryCaUnread)
        })
        .transpose()
}

/// The default registry's API, trusting its CA as the controller read it last.
fn registry(ctx: &Context) -> Result<Registry, ControllerError> {
    let ca = current_ca(ctx)?;
    Ok(Registry::new(
        remote::http_client_with(ca.as_deref())?,
        decide::registry_host(&ctx.settings.default_registry),
        ctx.settings.registry_http,
    ))
}

/// The records, in the controller's namespace.
fn records(ctx: &Context) -> Api<ConfigMap> {
    Api::namespaced(ctx.client.clone(), &ctx.settings.namespace)
}

/// Records that `repository` gets a token for `build` that pushes to it until `until`.
async fn record_push(
    ctx: &Context,
    build: &Build,
    repository: &str,
    until: Timestamp,
) -> Result<(), ControllerError> {
    let namespace = build.namespace().unwrap_or_default();
    let owner = record::Owner {
        uid: build.metadata.uid.clone().ok_or(ControllerError::NoUid)?,
        registry: decide::registry_host(&ctx.settings.default_registry).to_owned(),
    };
    record::add(
        &records(ctx),
        &namespace,
        &build.name_any(),
        &owner,
        repository,
        until,
    )
    .await?;
    Ok(())
}

/// Deletes the repositories in the default registry that an earlier `Build` `namespace/name`
/// pushed to, and says whether it did. `claimant` is the UID of the `Build` of that name now, or
/// `None` when there is none; if the API server knows another one, nothing is deleted. The record
/// goes once no token pushes to them any more. Until then it becomes the claimant's.
async fn clear_repositories(
    ctx: &Context,
    namespace: &str,
    name: &str,
    claimant: Option<&str>,
) -> Result<bool, ControllerError> {
    let _clearing = ctx.clearing.lock().await;
    let records = records(ctx);
    let host = decide::registry_host(&ctx.settings.default_registry);
    let Some((record, version)) = record::get(&records, namespace, name)
        .await?
        .filter(|(record, _)| record.left_by_another(claimant, host))
    else {
        return Ok(false);
    };
    let now_there = Api::<Build>::namespaced(ctx.client.clone(), namespace)
        .get_metadata_opt(name)
        .await?
        .and_then(|b| b.metadata.uid);
    if now_there.as_deref() != claimant {
        return Ok(false);
    }
    // A push token the registry still accepted when the pass started could add a tag it misses.
    let started = now();
    if !record.repositories.is_empty() {
        let signer = signer(ctx).await?;
        let grants: Vec<_> = record
            .repositories
            .iter()
            .map(|r| (r.as_str(), registry::Access::DELETE))
            .collect();
        let token = signer.token(&grants, now(), DELETE_TTL);
        let registry = registry(ctx)?;
        for repository in &record.repositories {
            registry.delete_repository(repository, &token).await?;
        }
    }
    if decide::tokens_expired(record.tokens_until, started) {
        record::remove(&records, namespace, name, &version).await?;
    } else if let Some(uid) = claimant {
        record::hand_over(&records, record, version, uid).await?;
    }
    Ok(true)
}

/// Clears the repositories of a `Build` unless one of that name exists again.
async fn clear_if_gone(ctx: &Context, namespace: &str, name: &str) -> Result<(), ControllerError> {
    if clear_repositories(ctx, namespace, name, None).await? {
        tracing::info!(
            namespace,
            build = name,
            "deleted the repositories of a deleted Build"
        );
    }
    Ok(())
}

/// Every `Build`, as namespace and name.
async fn all_builds(
    client: &Client,
) -> Result<std::collections::HashSet<(String, String)>, ControllerError> {
    let api = Api::<Build>::all(client.clone());
    let mut params = ListParams::default().limit(PAGE);
    let mut all = std::collections::HashSet::new();
    loop {
        let page = api.list_metadata(&params).await?;
        all.extend(
            page.items
                .into_iter()
                .map(|b| (b.namespace().unwrap_or_default(), b.name_any())),
        );
        match page.metadata.continue_ {
            Some(next) if !next.is_empty() => params = params.continue_token(&next),
            _ => return Ok(all),
        }
    }
}

/// Deletes the recorded repositories of every `Build` that no longer exists.
async fn sweep_registry(ctx: &Context) -> Result<(), ControllerError> {
    let records = record::list(&records(ctx), PAGE).await?;
    let builds = all_builds(&ctx.client).await?;
    let mut result = Ok(());
    for record in records {
        if !builds.contains(&(record.namespace.clone(), record.name.clone()))
            && let Err(error) = clear_if_gone(ctx, &record.namespace, &record.name).await
        {
            tracing::warn!(%error, namespace = %record.namespace, build = %record.name, "deleting repositories");
            result = Err(error);
        }
    }
    result
}

/// Deletes the repositories of deleted `Build`s: on each delete event, and by a sweep at start and
/// every [`SWEEP`], which also catches events missed while the controller was down. A failed
/// sweep, such as one a network policy refuses while it does not yet admit a new Pod, tries again
/// after [`SWEEP_RETRY`].
async fn janitor(ctx: Arc<Context>) {
    let events = watcher(
        Api::<Build>::all(ctx.client.clone()),
        watcher::Config::default(),
    )
    .default_backoff();
    let mut events = std::pin::pin!(events);
    let mut next_sweep = tokio::time::Instant::now();
    loop {
        tokio::select! {
            event = events.next() => match event {
                Some(Ok(watcher::Event::Delete(build))) if ctx.leader.is_leader() => {
                    let namespace = build.namespace().unwrap_or_default();
                    let name = build.name_any();
                    if let Err(error) = clear_if_gone(&ctx, &namespace, &name).await {
                        tracing::warn!(%error, namespace, build = name, "deleting repositories; the sweep tries again");
                    }
                }
                Some(Err(error)) => tracing::warn!(%error, "watching Builds for deletion"),
                None => return,
                Some(Ok(_)) => {}
            },
            () = tokio::time::sleep_until(next_sweep) => {
                if !ctx.leader.is_leader() {
                    next_sweep += SWEEP_RETRY;
                    continue;
                }
                let wait = match sweep_registry(&ctx).await {
                    Ok(()) => SWEEP,
                    Err(error) => {
                        tracing::warn!(%error, "sweeping the registry; trying again soon");
                        SWEEP_RETRY
                    }
                };
                next_sweep = tokio::time::Instant::now() + wait;
            }
        }
    }
}

/// The run's installation token, as a `kubernetes.io/basic-auth` Secret owned by the `BuildRun`,
/// which Kubernetes deletes with it.
async fn ensure_git_secret(
    ctx: &Context,
    run: &BuildRun,
    name: &str,
    token: String,
) -> Result<(), ControllerError> {
    let namespace = run.namespace().unwrap_or_default();
    let secret = Secret {
        metadata: ObjectMeta {
            name: Some(name.to_owned()),
            namespace: Some(namespace.clone()),
            labels: Some(BTreeMap::from([
                (labels::BUILD_RUN.to_owned(), run.name_any()),
                (labels::MANAGED_BY.to_owned(), labels::MANAGER.to_owned()),
            ])),
            owner_references: run.controller_owner_ref(&()).map(|o| vec![o]),
            ..ObjectMeta::default()
        },
        type_: Some("kubernetes.io/basic-auth".to_owned()),
        string_data: Some(BTreeMap::from([
            ("username".to_owned(), "x-access-token".to_owned()),
            ("password".to_owned(), token),
        ])),
        ..Secret::default()
    };
    write::run_secret(&Api::namespaced(ctx.client.clone(), &namespace), &secret).await?;
    Ok(())
}

/// The run's copy of the push credentials, owned by the `BuildRun`, which Kubernetes deletes with
/// it.
async fn ensure_registry_secret(
    ctx: &Context,
    run: &BuildRun,
    name: &str,
    config: ByteString,
) -> Result<(), ControllerError> {
    let namespace = run.namespace().unwrap_or_default();
    let secret = Secret {
        metadata: ObjectMeta {
            name: Some(name.to_owned()),
            namespace: Some(namespace.clone()),
            labels: Some(BTreeMap::from([
                (labels::BUILD_RUN.to_owned(), run.name_any()),
                (labels::MANAGED_BY.to_owned(), labels::MANAGER.to_owned()),
            ])),
            owner_references: run.controller_owner_ref(&()).map(|o| vec![o]),
            ..ObjectMeta::default()
        },
        type_: Some("kubernetes.io/dockerconfigjson".to_owned()),
        data: Some(BTreeMap::from([(".dockerconfigjson".to_owned(), config)])),
        ..Secret::default()
    };
    write::run_secret(&Api::namespaced(ctx.client.clone(), &namespace), &secret).await?;
    Ok(())
}

#[cfg(test)]
mod owned_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_upload_secret_holds_the_token_and_no_ca() {
        let data = upload_data("zot.zot.svc:5000", "t".to_owned());
        assert_eq!(
            data.keys().map(String::as_str).collect::<Vec<_>>(),
            [".dockerconfigjson", "token"]
        );
        assert_eq!(data.get("token"), Some(&ByteString(b"t".to_vec())));
    }

    #[test]
    fn jitter_stays_within_ten_percent() {
        let minute = Duration::from_mins(1);
        for name in ["a", "api", "a-much-longer-build-name"] {
            let d = jitter(minute, name);
            assert!(d >= minute && d <= Duration::from_secs(66), "{d:?}");
        }
    }
}
