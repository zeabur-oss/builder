//! The build Job, as a pure function of a `BuildRun` and what the controller resolved for it, and
//! in [`buildkitd`] the daemon it builds on. [`steps`] decides what the containers run, and
//! [`job`] makes them a Pod.
//!
//! One Job per `BuildRun`, `backoffLimit: 0`: retrying is the controller's decision. Its Pod:
//!
//! | container | image | does |
//! |---|---|---|
//! | `fetch` (init) | job image | `git fetch --depth=1 <url> <sha>` into `/workspace/src`, checks `HEAD`, then fetches the submodules at their recorded commits; for an archive source, `zeabur-builder-job fetch archive` |
//! | `plan` (init) | Railpack's planner image, or the job image for the agent | Railpack or the agent writes `/workspace/plan`; absent for `dockerfile`. When the controller hands it a saved plan (`JobInputs::saved_plan`), the job image's `zeabur-builder-job plan restore` unpacks it there instead |
//! | `build` | job image | `zeabur-builder-job build <file>`, a [`BuildPlan`](zeabur_builder_core::build_plan::BuildPlan) as JSON from the Pod's annotation; after a planner ran, it pushes `/workspace/plan` as the plan artifact |
//!
//! A Railpack build runs `buildctl` twice: Railpack's image, pushed by digest only, then a
//! Dockerfile build `FROM` it that makes it run as a non-root user and pushes the tags
//! ([`zeabur_builder_core::railpack`]). The first leaves an untagged manifest in the repository
//! for the registry's garbage collection.
//!
//! The job image is `moby/buildkit` (for `buildctl` and `git`) plus `zeabur-builder-job`, a small
//! static wrapper that runs the `buildctl` command it is given with `--progress rawjson`, prints
//! the progress for people, counts cached steps, reads the image digest from `buildctl`'s metadata
//! file and writes the termination message ([`zeabur_builder_core::result`]). The `buildctl`
//! arguments are built here, so they are reviewed and tested with the rest of the Job.
//!
//! An archive source is fetched from [`archive::repository`](zeabur_builder_core::archive::repository) of the run's own namespace and
//! `Build`, with the namespace's push credentials, the registry's CA and the run's digest. The
//! `Build` names no repository, so a run never reads another namespace's archive.
//!
//! Every user-controlled value (URL, revision, paths, variable names) reaches a shell only as a
//! positional parameter (`"$1"`), never inside the script text, and has `$` doubled, because the
//! kubelet expands `$(VAR)` in `command` and `args`.
//!
//! The Pod runs as a non-root user with a read-only root filesystem, no capabilities and no
//! service account token: `RUN` steps execute in buildkitd, so the Job needs no
//! privileges. Every container has the same memory request and limit ([`JobMemory`]). The
//! `plan` container of a planner that sets `resources` gets those instead.

pub mod buildkitd;
pub mod run;
pub mod steps;

use std::collections::BTreeMap;

use k8s_openapi::api::batch::v1::{Job, JobSpec};
use k8s_openapi::api::core::v1::{
    Capabilities, Container, DownwardAPIVolumeFile, DownwardAPIVolumeSource, EmptyDirVolumeSource,
    EnvVar, EnvVarSource, KeyToPath, ObjectFieldSelector, PersistentVolumeClaimVolumeSource,
    PodSecurityContext, PodSpec, PodTemplateSpec, ProjectedVolumeSource, ResourceRequirements,
    SeccompProfile, SecretKeySelector, SecretVolumeSource, SecurityContext,
    ServiceAccountTokenProjection, Toleration, Volume, VolumeMount, VolumeProjection,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
pub use steps::REGISTRY_CA_ENV;
use steps::{
    Arg, BUILD_PLAN_FILE, Buildkit, EnvValue, ModelToken, Mount, RunInputs, Step, StepResult,
    WORKSPACE,
};
use zeabur_builder_api::build::Build;
use zeabur_builder_api::build_run::BuildRun;
use zeabur_builder_api::cluster_builder::{ClusterBuilderSpec, ResourceList, Resources};
use zeabur_builder_api::{annotations, labels};
use zeabur_builder_core::repo::RepoUrlError;

/// The user the Pod runs as; `moby/buildkit` would otherwise run as root.
pub const RUN_AS: i64 = 1000;

/// How long a projected model token lasts; the kubelet renews it before it expires.
const MODEL_TOKEN_SECONDS: i64 = 3600;

/// The nodes build Jobs and buildkitd Pods run on. Empty: wherever the scheduler puts them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Placement {
    /// Labels the node must have, such as `builder.zeabur.com/builds: "true"`.
    pub node_selector: BTreeMap<String, String>,
    /// Taints the Pods tolerate, such as the build node's.
    pub tolerations: Vec<Toleration>,
}

impl Placement {
    fn node_selector(&self) -> Option<BTreeMap<String, String>> {
        (!self.node_selector.is_empty()).then(|| self.node_selector.clone())
    }

    fn tolerations(&self) -> Option<Vec<Toleration>> {
        (!self.tolerations.is_empty()).then(|| self.tolerations.clone())
    }
}

/// The memory of each container of the build Job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobMemory {
    /// `requests.memory`, or `limit` when that is lower.
    pub request: String,
    /// `limits.memory`.
    pub limit: String,
}

impl JobMemory {
    fn requirements(&self) -> ResourceRequirements {
        let request = buildkitd::within(Some(&self.request), Some(&self.limit))
            .unwrap_or_else(|| self.request.clone());
        let memory = |quantity: String| BTreeMap::from([("memory".to_owned(), Quantity(quantity))]);
        ResourceRequirements {
            requests: Some(memory(request)),
            limits: Some(memory(self.limit.clone())),
            ..ResourceRequirements::default()
        }
    }
}

/// How `fetch` authenticates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitAuth<'a> {
    /// A public repository.
    Anonymous,
    /// A `kubernetes.io/basic-auth` Secret (`username`, `password`), such as a GitHub App
    /// installation token minted for this run.
    Basic {
        /// The Secret.
        secret: &'a str,
    },
    /// A `kubernetes.io/ssh-auth` Secret with `ssh-privatekey` and `known_hosts`.
    Ssh {
        /// The Secret.
        secret: &'a str,
    },
}

/// What the controller resolved for one `BuildRun`.
#[derive(Debug, Clone, Copy)]
pub struct JobInputs<'a> {
    /// The run. Its name, namespace and UID must be set.
    pub build_run: &'a BuildRun,
    /// Its `Build`.
    pub build: &'a Build,
    /// The `ClusterBuilder`'s name, for the label.
    pub builder_name: &'a str,
    /// The `ClusterBuilder`.
    pub builder: &'a ClusterBuilderSpec,
    /// The image repository to push to, without a tag.
    pub image: &'a str,
    /// The default registry, which holds the archives of archive sources.
    pub registry: &'a str,
    /// The default registry's CA, PEM, when a public CA did not sign its certificate.
    pub registry_ca: Option<&'a str>,
    /// Whether the default registry speaks plain HTTP. Only for a test cluster.
    pub registry_http: bool,
    /// The rendered tags, the first one from the template.
    pub tags: &'a [String],
    /// The namespace's buildkitd, `tcp://buildkitd-<ns>-0.buildkitd-<ns>.<builder ns>.svc:1234`.
    pub buildkitd_addr: &'a str,
    /// The job image.
    pub job_image: &'a str,
    /// How `fetch` authenticates.
    pub git_auth: GitAuth<'a>,
    /// The client certificate Secret: `ca.pem`, `cert.pem`, `key.pem` (`buildctl --tlsdir`).
    pub buildkit_tls_secret: &'a str,
    /// The `kubernetes.io/dockerconfigjson` Secret to push with.
    pub registry_auth_secret: &'a str,
    /// `activeDeadlineSeconds`: how long the whole Job may take.
    pub deadline_seconds: i64,
    /// The nodes the Job runs on.
    pub placement: &'a Placement,
    /// The memory of each container.
    pub memory: &'a JobMemory,
    /// The resources of one build, when builds that [`steps::uses_forge`] can take run on Kiri
    /// Forge in the Job.
    pub forge: Option<&'a buildkitd::Resources>,
    /// The digest of the saved plan in `image` the Job restores instead of running the planner.
    /// The controller passes it when `Build.status.plan` names this builder and `image`.
    pub saved_plan: Option<&'a str>,
}

/// Why a Job cannot be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JobError {
    /// The `BuildRun` has no name, namespace or UID yet.
    #[error("the BuildRun has no {0}")]
    Metadata(&'static str),
    /// The `BuildRun`'s name does not fit the `job-name` label (63 characters).
    #[error("the BuildRun name `{0}` is longer than 63 characters")]
    Name(String),
    /// A literal build variable is too long for the container environment.
    #[error("Shorten the value of {name} in spec.env to at most {max} bytes.")]
    EnvTooLong {
        /// The build variable.
        name: String,
        /// Bytes available for its value.
        max: usize,
    },
    /// No tag to push.
    #[error("no tags to push")]
    NoTags,
    /// The revision is not a full commit SHA for a Git source, or not a digest for an archive.
    #[error("the revision `{0}` does not fit the source")]
    Revision(String),
    /// The repository URL is not one `fetch` may use.
    #[error(transparent)]
    Url(#[from] RepoUrlError),
}

/// Builds the Job.
///
/// # Errors
///
/// When the `BuildRun` lacks metadata or has a name too long for a Job, the revision does not fit
/// the source, the repository URL is not one `fetch` may use, or a literal build variable is
/// too long for the container environment.
pub fn job(inputs: &JobInputs<'_>) -> Result<Job, JobError> {
    let meta = &inputs.build_run.metadata;
    let name = meta.name.as_deref().ok_or(JobError::Metadata("name"))?;
    let namespace = meta
        .namespace
        .as_deref()
        .ok_or(JobError::Metadata("namespace"))?;
    let uid = meta.uid.as_deref().ok_or(JobError::Metadata("uid"))?;
    if name.len() > 63 {
        return Err(JobError::Name(name.to_owned()));
    }
    let steps = steps::steps(&RunInputs {
        build_run: inputs.build_run,
        build: inputs.build,
        builder: inputs.builder,
        image: inputs.image,
        registry: inputs.registry,
        registry_ca: inputs.registry_ca,
        registry_http: inputs.registry_http,
        forge: inputs.forge.is_some(),
        tags: inputs.tags,
        buildkit: Buildkit::Tls {
            addr: inputs.buildkitd_addr,
        },
        job_image: inputs.job_image,
        git_credentials: !matches!(inputs.git_auth, GitAuth::Anonymous),
        saved_plan: inputs.saved_plan,
        review: false,
    })?;

    let labels = BTreeMap::from([
        (
            labels::BUILD.to_owned(),
            inputs.build_run.spec.build_ref.clone(),
        ),
        (labels::BUILD_RUN.to_owned(), name.to_owned()),
        (labels::BUILDER.to_owned(), inputs.builder_name.to_owned()),
        (labels::MANAGED_BY.to_owned(), labels::MANAGER.to_owned()),
    ]);
    let annotations = BTreeMap::from([(annotations::REVISION.to_owned(), steps.revision.clone())]);

    let resources = inputs.memory.requirements();
    let fetch = container("fetch", &steps.fetch, resources.clone());
    let plan = steps.plan.as_ref().map(|step| {
        container(
            "plan",
            step,
            plan_requirements(step.resources.as_ref(), inputs.memory),
        )
    });
    let init_containers = [Some(fetch), plan].into_iter().flatten().collect();
    let mut pod_annotations = annotations.clone();
    pod_annotations.insert(
        annotations::BUILD_PLAN.to_owned(),
        serde_json::to_string(&steps.build_plan).unwrap_or_default(),
    );
    let forge = forge(inputs);
    let build = match forge {
        Some(resources) => forge_container(&steps.build, resources),
        None => container("build", &steps.build, resources),
    };
    let token = steps.model_token.as_ref();

    let pod = PodSpec {
        restart_policy: Some("Never".to_owned()),
        automount_service_account_token: Some(false),
        service_account_name: token.map(|token| token.service_account.clone()),
        enable_service_links: Some(false),
        host_users: forge.map(|_| false),
        security_context: Some(pod_security()),
        init_containers: Some(init_containers),
        containers: vec![build],
        volumes: Some(volumes(inputs, token)),
        node_selector: inputs.placement.node_selector(),
        tolerations: inputs.placement.tolerations(),
        ..PodSpec::default()
    };

    Ok(Job {
        metadata: ObjectMeta {
            name: Some(name.to_owned()),
            namespace: Some(namespace.to_owned()),
            labels: Some(labels.clone()),
            annotations: Some(annotations),
            owner_references: Some(vec![OwnerReference {
                api_version: format!("{}/v1alpha1", zeabur_builder_api::GROUP),
                kind: "BuildRun".to_owned(),
                name: name.to_owned(),
                uid: uid.to_owned(),
                controller: Some(true),
                block_owner_deletion: Some(true),
            }]),
            ..ObjectMeta::default()
        },
        spec: Some(JobSpec {
            backoff_limit: Some(0),
            active_deadline_seconds: Some(inputs.deadline_seconds),
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(labels),
                    annotations: Some(pod_annotations),
                    ..ObjectMeta::default()
                }),
                spec: Some(pod),
            },
            ..JobSpec::default()
        }),
        status: None,
    })
}

/// A step as a hardened container. The kubelet expands `$(VAR)` in `command`, `args` and `env`,
/// so a user's value has `$` doubled and [`Arg::Env`] becomes `$(VAR)`.
fn container(name: &str, step: &Step, resources: ResourceRequirements) -> Container {
    let args = |args: &[Arg]| -> Vec<String> {
        args.iter()
            .map(|arg| match arg {
                Arg::Raw(text) => text.clone(),
                Arg::Value(value) => literal(value),
                Arg::Env { prefix, var } => format!("{prefix}$({var})"),
            })
            .collect()
    };
    let env = step
        .env
        .iter()
        .map(|var| match &var.value {
            EnvValue::Raw(value) => env(&var.name, value),
            EnvValue::Value(value) => env(&var.name, &literal(value)),
            EnvValue::Secret { name, key } => EnvVar {
                name: var.name.clone(),
                value: None,
                value_from: Some(EnvVarSource {
                    secret_key_ref: Some(SecretKeySelector {
                        name: name.clone(),
                        key: key.clone(),
                        optional: Some(false),
                    }),
                    ..EnvVarSource::default()
                }),
            },
        })
        .collect();
    let mut mounts = workspace_mounts();
    mounts.extend(step.mounts.iter().map(|m| mount(volume_name(*m), m.path())));
    let (policy, path) = match step.result {
        StepResult::Logs => ("FallbackToLogsOnError", None),
        StepResult::File => ("File", Some("/dev/termination-log".to_owned())),
    };
    Container {
        name: name.to_owned(),
        image: Some(step.image.clone()),
        command: Some(args(&step.command)),
        args: (!step.args.is_empty()).then(|| args(&step.args)),
        env: Some(env),
        volume_mounts: Some(mounts),
        resources: Some(resources),
        termination_message_policy: Some(policy.to_owned()),
        termination_message_path: path,
        ..hardened()
    }
}

/// The resources of a build that runs on Kiri Forge.
fn forge<'a>(inputs: &JobInputs<'a>) -> Option<&'a buildkitd::Resources> {
    inputs.forge.filter(|_| steps::uses_forge(inputs.builder))
}

/// The claim, in the build namespace, of Kiri Forge's state.
const FORGE_CACHE: &str = "builder-cache";

/// The `build` container with Kiri Forge: root in the Pod's user namespace with buildkitd's rights,
/// since `RUN` steps now run in it, and with the resources of one build.
fn forge_container(step: &Step, resources: &buildkitd::Resources) -> Container {
    let mut container = container("build", step, buildkitd::requirements(resources, 1));
    container.security_context = Some(SecurityContext {
        run_as_non_root: Some(false),
        run_as_user: Some(0),
        run_as_group: Some(0),
        ..buildkitd::security_context()
    });
    container
        .volume_mounts
        .get_or_insert_default()
        .push(mount_rw(FORGE_CACHE, steps::FORGE_STATE));
    container
}

/// The Pod volume of a mount.
const fn volume_name(mount: Mount) -> &'static str {
    match mount {
        Mount::GitCredentials => "git-credentials",
        Mount::BuildkitTls => "buildkit-client-tls",
        // `job` always reaches buildkitd over TLS. A Pod has no socket to share.
        Mount::BuildkitSocket => "buildkit-socket",
        Mount::RegistryAuth => "registry-auth",
        Mount::BuildPlan => "build-plan",
        Mount::ModelToken => "model-token",
    }
}

/// The `plan` container's requests and limits: the planner's `resources`, with the Job memory when
/// they set no memory. Without `resources`, and for a restored plan, the Job memory alone.
fn plan_requirements(resources: Option<&Resources>, memory: &JobMemory) -> ResourceRequirements {
    let Some(resources) = resources else {
        return memory.requirements();
    };
    let quantities = |list: Option<&ResourceList>| -> BTreeMap<String, Quantity> {
        list.into_iter()
            .flat_map(|list| [("cpu", &list.cpu), ("memory", &list.memory)])
            .filter_map(|(name, quantity)| Some((name.to_owned(), quantity.clone()?)))
            .collect()
    };
    let mut requests = quantities(resources.requests.as_ref());
    let mut limits = quantities(resources.limits.as_ref());
    if !requests.contains_key("memory") && !limits.contains_key("memory") {
        let job = memory.requirements();
        requests.extend(job.requests.unwrap_or_default());
        limits.extend(job.limits.unwrap_or_default());
    }
    ResourceRequirements {
        requests: (!requests.is_empty()).then_some(requests),
        limits: (!limits.is_empty()).then_some(limits),
        ..ResourceRequirements::default()
    }
}

fn token_volume(token: &ModelToken) -> Volume {
    Volume {
        name: "model-token".to_owned(),
        projected: Some(ProjectedVolumeSource {
            sources: Some(vec![VolumeProjection {
                service_account_token: Some(ServiceAccountTokenProjection {
                    audience: Some(token.audience.clone()),
                    expiration_seconds: Some(MODEL_TOKEN_SECONDS),
                    path: "token".to_owned(),
                }),
                ..VolumeProjection::default()
            }]),
            default_mode: Some(0o440),
        }),
        ..Volume::default()
    }
}

/// Doubles `$` so the kubelet passes the value through unexpanded.
fn literal(value: &str) -> String {
    value.replace('$', "$$")
}

/// The pod's volumes. Its only service account token is `token`, for a model provider's
/// audience.
fn volumes(inputs: &JobInputs<'_>, token: Option<&ModelToken>) -> Vec<Volume> {
    let mut volumes = vec![empty_dir("workspace"), empty_dir("tmp")];
    match inputs.git_auth {
        GitAuth::Anonymous => {}
        GitAuth::Basic { secret } | GitAuth::Ssh { secret } => {
            volumes.push(secret_volume("git-credentials", secret, None));
        }
    }
    if forge(inputs).is_some() {
        volumes.push(Volume {
            name: FORGE_CACHE.to_owned(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: FORGE_CACHE.to_owned(),
                read_only: None,
            }),
            ..Volume::default()
        });
    } else {
        volumes.push(secret_volume(
            "buildkit-client-tls",
            inputs.buildkit_tls_secret,
            None,
        ));
    }
    volumes.push(secret_volume(
        "registry-auth",
        inputs.registry_auth_secret,
        Some(vec![KeyToPath {
            key: ".dockerconfigjson".to_owned(),
            path: "config.json".to_owned(),
            mode: None,
        }]),
    ));
    volumes.push(build_plan_volume());
    volumes.extend(token.map(token_volume));
    volumes
}

/// The Pod's [`annotations::BUILD_PLAN`] as a file.
fn build_plan_volume() -> Volume {
    Volume {
        name: "build-plan".to_owned(),
        downward_api: Some(DownwardAPIVolumeSource {
            items: Some(vec![DownwardAPIVolumeFile {
                path: BUILD_PLAN_FILE.to_owned(),
                field_ref: Some(ObjectFieldSelector {
                    field_path: format!("metadata.annotations['{}']", annotations::BUILD_PLAN),
                    ..ObjectFieldSelector::default()
                }),
                ..DownwardAPIVolumeFile::default()
            }]),
            ..DownwardAPIVolumeSource::default()
        }),
        ..Volume::default()
    }
}

fn pod_security() -> PodSecurityContext {
    PodSecurityContext {
        run_as_non_root: Some(true),
        run_as_user: Some(RUN_AS),
        run_as_group: Some(RUN_AS),
        fs_group: Some(RUN_AS),
        seccomp_profile: Some(SeccompProfile {
            type_: "RuntimeDefault".to_owned(),
            ..SeccompProfile::default()
        }),
        ..PodSecurityContext::default()
    }
}

fn workspace_mounts() -> Vec<VolumeMount> {
    vec![mount_rw("workspace", WORKSPACE), mount_rw("tmp", "/tmp")]
}

fn hardened() -> Container {
    Container {
        security_context: Some(SecurityContext {
            allow_privilege_escalation: Some(false),
            read_only_root_filesystem: Some(true),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".to_owned()]),
                add: None,
            }),
            ..SecurityContext::default()
        }),
        ..Container::default()
    }
}

fn env(name: &str, value: &str) -> EnvVar {
    EnvVar {
        name: name.to_owned(),
        value: Some(value.to_owned()),
        value_from: None,
    }
}

fn empty_dir(name: &str) -> Volume {
    Volume {
        name: name.to_owned(),
        empty_dir: Some(EmptyDirVolumeSource::default()),
        ..Volume::default()
    }
}

fn secret_volume(name: &str, secret: &str, items: Option<Vec<KeyToPath>>) -> Volume {
    Volume {
        name: name.to_owned(),
        secret: Some(SecretVolumeSource {
            secret_name: Some(secret.to_owned()),
            items,
            default_mode: Some(0o440),
            optional: Some(false),
        }),
        ..Volume::default()
    }
}

fn mount(name: &str, path: &str) -> VolumeMount {
    VolumeMount {
        name: name.to_owned(),
        mount_path: path.to_owned(),
        read_only: Some(true),
        ..VolumeMount::default()
    }
}

fn mount_rw(name: &str, path: &str) -> VolumeMount {
    VolumeMount {
        name: name.to_owned(),
        mount_path: path.to_owned(),
        ..VolumeMount::default()
    }
}

#[cfg(test)]
mod tests;
