//! `Build`: what to build, and the newest image of it.

#![cfg_attr(
    feature = "schema",
    expect(
        unreachable_pub,
        reason = "the KubeSchema derive re-emits these types inside a private module"
    )
)]

use jiff::Timestamp;
use kube_derive::CustomResource;
#[cfg(feature = "schema")]
use kube_derive::KubeSchema;
#[cfg(feature = "schema")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::common::{Condition, SecretKeyRef, SecretRef, is_default};
#[cfg(feature = "schema")]
use crate::common::{DURATION_PATTERN, MAX_NAME, MAX_REVISION, REVISION_PATTERN};

/// Longest repository URL.
pub const MAX_URL: usize = 2048;
/// Longest Git ref.
pub const MAX_REF: usize = 255;
/// Longest resolved ref, with its `refs/heads/` prefix.
pub const MAX_RESOLVED_REF: usize = 1024;
/// Longest path inside the repository.
pub const MAX_PATH: usize = 1024;
/// Longest image repository.
pub const MAX_IMAGE: usize = 512;
/// Longest tag template.
pub const MAX_TAG_TEMPLATE: usize = 256;
/// Most extra tags.
pub const MAX_EXTRA_TAGS: usize = 8;
/// Most build variables.
pub const MAX_ENV: usize = 128;
/// Most notification targets.
pub const MAX_NOTIFY: usize = 8;
/// Most base images remembered.
pub const MAX_BASE_IMAGES: usize = 10;

/// The most exposed ports a `Build` or `BuildRun` records.
pub const MAX_EXPOSED_PORTS: usize = 32;
/// Longest hash of a `Build`'s settings: a SHA-256 in hex.
pub const MAX_SPEC_HASH: usize = 64;
/// Most conditions.
pub const MAX_CONDITIONS: usize = 8;
/// A relative path whose segments do not start with `.`, so it cannot climb out with `..`.
pub const RELATIVE_PATH_PATTERN: &str =
    r"^[A-Za-z0-9_@+-][A-Za-z0-9._@+-]*(/[A-Za-z0-9_@+-][A-Za-z0-9._@+-]*)*$";

/// A Git ref to follow, or an uploaded archive, and the image to keep built from it.
///
/// ```yaml
/// apiVersion: builder.zeabur.com/v1alpha1
/// kind: Build
/// metadata: {name: api, namespace: team-a}
/// spec:
///   source: {type: git, git: {url: https://github.com/acme/api, ref: main}}
///   builderRef: railpack
/// ```
#[derive(CustomResource, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(KubeSchema))]
#[kube(
    group = "builder.zeabur.com",
    version = "v1alpha1",
    kind = "Build",
    namespaced,
    status = "BuildStatus",
    shortname = "zbbuild",
    category = "zeabur-builder",
    printcolumn(name = "Builder", type_ = "string", json_path = ".spec.builderRef"),
    printcolumn(name = "Source", type_ = "string", json_path = ".spec.source.type"),
    printcolumn(
        name = "Revision",
        type_ = "string",
        json_path = ".status.lastSuccessfulRun.revision"
    ),
    printcolumn(
        name = "Ready",
        type_ = "string",
        json_path = ".status.conditions[?(@.type==\"Ready\")].status"
    ),
    printcolumn(
        name = "Image",
        type_ = "string",
        json_path = ".status.lastSuccessfulRun.image",
        priority = 1
    ),
    printcolumn(
        name = "Age",
        type_ = "date",
        json_path = ".metadata.creationTimestamp"
    ),
    doc = "A Git ref or an uploaded archive that Zeabur Builder keeps built into a container image."
)]
#[cfg_attr(not(feature = "schema"), kube(schema = "disabled"))]
#[cfg_attr(feature = "schema", kube(
    validation = Rule::new("self.metadata.name.size() <= 63").message("the name of a Build has at most 63 characters")
))]
#[cfg_attr(feature = "schema", x_kube(
    validation = Rule::new("self.source.type != 'archive' || !has(self.triggers.webhook)").message("an archive source has no webhook trigger")
))]
#[serde(rename_all = "camelCase")]
pub struct BuildSpec {
    /// Where the source comes from.
    pub source: SourceSpec,
    /// The `ClusterBuilder`.
    #[cfg_attr(feature = "schema", schemars(length(min = 1, max = MAX_NAME)))]
    pub builder_ref: String,
    /// Where to push. Default: `<defaultRegistry>/<namespace>/<name>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<OutputSpec>,
    /// Build variables, always passed as `BuildKit` secrets, never as build arguments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_ENV)))]
    pub env: Vec<EnvVar>,
    /// What starts a build.
    // schemars writes no default for a field it may skip; the API server fills it in from this.
    #[serde(default, skip_serializing_if = "is_default")]
    #[cfg_attr(feature = "schema", schemars(extend("default" = {})))]
    pub triggers: TriggerSpec,
    /// What a new `BuildRun` does to an unfinished one.
    #[serde(default, skip_serializing_if = "is_default")]
    #[cfg_attr(feature = "schema", schemars(extend("default" = "Replace")))]
    pub concurrency: Concurrency,
    /// Finished `BuildRun`s to keep. Default 10. Always keep the newest success
    /// and the newest attempts overall and for the current settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1, max = 100)))]
    pub history_limit: Option<i32>,
    /// Who to tell after a successful build.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_NOTIFY)))]
    pub notify: Vec<NotifyTarget>,
    /// Stop automatic builds. `BuildRun`s created by hand still run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub suspend: bool,
}

/// The source: a Git repository or an uploaded archive, and where the build context is in it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SourceSpec {
    /// Git or archive.
    #[serde(flatten)]
    pub kind: SourceKind,
    /// The build context inside the source, for monorepos.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_PATH), regex(pattern = RELATIVE_PATH_PATTERN)))]
    pub context_dir: Option<String>,
    /// The Dockerfile, relative to the context, for the `dockerfile` builder. Default
    /// `Dockerfile`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_PATH), regex(pattern = RELATIVE_PATH_PATTERN)))]
    pub dockerfile: Option<String>,
}

/// Where the source comes from.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(tag = "type", rename_all = "camelCase")]
#[cfg_attr(feature = "schema", schemars(transform = crate::union::tagged))]
pub enum SourceKind {
    /// A Git repository.
    Git {
        /// The repository, its ref and how to reach it.
        git: GitSource,
    },
    /// An archive pushed as an OCI artifact to `<registry>/<namespace>/<name>/source`
    /// (`docs/builds/archive-source.mdx`). A `BuildRun` without a revision takes the upload.
    Archive,
}

impl SourceSpec {
    /// The build context inside the source, `.` for its root.
    #[must_use]
    pub fn context(&self) -> &str {
        match self.context_dir.as_deref().map(|dir| dir.trim_matches('/')) {
            None | Some("") => ".",
            Some(dir) => dir,
        }
    }

    /// The Git repository, unless the source is an archive.
    #[must_use]
    pub const fn git(&self) -> Option<&GitSource> {
        match &self.kind {
            SourceKind::Git { git } => Some(git),
            SourceKind::Archive => None,
        }
    }

    /// The GitHub App installation a Git source is reached through.
    #[must_use]
    pub fn github_app(&self) -> Option<&GitHubAppSource> {
        self.git().and_then(|git| git.github_app.as_ref())
    }

    /// The Secret a plain Git source authenticates with.
    #[must_use]
    pub fn credentials_ref(&self) -> Option<&SecretRef> {
        self.git().and_then(|git| git.credentials_ref.as_ref())
    }
}

/// An installation of the cluster's GitHub App.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct GitHubAppSource {
    /// The installation's id, from `https://github.com/settings/installations/<id>`.
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub installation_id: i64,
    /// The commit statuses that report the runs to GitHub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_status: Option<CommitStatus>,
}

/// How the commit statuses of a `Build`'s runs look on GitHub.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CommitStatus {
    /// The page the statuses link to as their details, such as a dashboard's page of this
    /// `Build`.
    #[serde(rename = "targetURL")]
    #[cfg_attr(feature = "schema", schemars(length(min = 1, max = MAX_URL), regex(pattern = "^https?://[^/]")))]
    pub target_url: String,
}

/// A Git repository and ref, and how to reach it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(KubeSchema))]
#[cfg_attr(feature = "schema", x_kube(
    validation = Rule::new("!(has(self.credentialsRef) && has(self.githubApp))").message("set at most one of credentialsRef and githubApp"),
    validation = Rule::new("!has(self.githubApp) || self.url.startsWith('https://')").message("a githubApp source needs an https URL"),
    validation = Rule::new(r"!self.url.matches('(?i)^(https?://[^/]*|[^/]*://[^/]*:[^/]*)@')").message("url has a user name or password in it: put them in a Secret and name it in credentialsRef"),
))]
#[serde(rename_all = "camelCase")]
pub struct GitSource {
    /// `https://`, `ssh://` or `user@host:path`, without a user name or password for `https` and
    /// without a password for SSH: those go in the Secret of `credentialsRef`.
    #[cfg_attr(feature = "schema", schemars(length(min = 1, max = MAX_URL)))]
    pub url: String,
    /// A branch or tag; no wildcards. Default `HEAD`: the repository's default branch, which is
    /// resolved again on every poll, so a renamed default branch is followed.
    #[cfg_attr(feature = "schema", schemars(length(min = 1, max = MAX_REF)))]
    #[serde(rename = "ref", default = "default_ref")]
    pub git_ref: String,
    /// Credentials for a plain Git server: a `kubernetes.io/ssh-auth` Secret (with `known_hosts`)
    /// or a `kubernetes.io/basic-auth` one, labelled `builder.zeabur.com/git-credentials: "true"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials_ref: Option<SecretRef>,
    /// Reach the repository through an installation of the cluster's GitHub App, which a cluster
    /// admin has allowed for this namespace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_app: Option<GitHubAppSource>,
}

fn default_ref() -> String {
    "HEAD".to_owned()
}

/// The image to push.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct OutputSpec {
    /// The image repository, without a tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_IMAGE), regex(pattern = r"^[a-z0-9]([a-z0-9._:/-]*[a-z0-9])?$")))]
    pub image: Option<String>,
    /// The tag: `{{.Field}}` with `.Branch`, `.ShortSHA`, `.SHA`, `.UnixTime` and `.BuildRun`.
    /// Default `{{.Branch}}-{{.UnixTime}}-{{.ShortSHA}}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_TAG_TEMPLATE)))]
    pub tag_template: Option<String>,
    /// Fixed tags pushed as well, such as `latest`. Rollout tools should not rely on them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "schema", schemars(
        length(max = MAX_EXTRA_TAGS),
        inner(length(max = 128), regex(pattern = r"^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$"))
    ))]
    pub extra_tags: Vec<String>,
    /// Push credentials for an image outside the default registry: a
    /// `kubernetes.io/dockerconfigjson` Secret in the same namespace, labelled
    /// `builder.zeabur.com/push-credentials: "true"`. The default registry gets a token
    /// instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_secret_ref: Option<SecretRef>,
}

/// A build variable.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(KubeSchema))]
#[cfg_attr(feature = "schema", x_kube(
    validation = Rule::new("has(self.value) != has(self.valueFrom)").message("set exactly one of value and valueFrom")
))]
#[serde(rename_all = "camelCase")]
pub struct EnvVar {
    /// The name, as the build sees it.
    #[cfg_attr(
        feature = "schema",
        schemars(
            length(min = 1, max = 128),
            regex(pattern = "^[A-Za-z_][A-Za-z0-9_]*$")
        )
    )]
    pub name: String,
    /// A literal value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = 32768)))]
    pub value: Option<String>,
    /// A value from a Secret in the same namespace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_from: Option<EnvVarSource>,
}

/// Where a variable's value comes from.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct EnvVarSource {
    /// A key of a Secret.
    pub secret_key_ref: SecretKeyRef,
}

/// What starts a build.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TriggerSpec {
    /// Push events from a repository webhook, signed with a secret this `Build` names. A
    /// `githubApp` source also wakes on the App's push events, without this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook: Option<WebhookTrigger>,
    /// How often to check the ref. Default `1m`; `10m`, as a safety net, for a `githubApp`
    /// source when the controller receives webhooks. Less than `5s` counts as `5s`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = 32), regex(pattern = DURATION_PATTERN)))]
    pub poll_interval: Option<String>,
}

/// A repository webhook.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct WebhookTrigger {
    /// The shared secret, in a Secret in the same namespace: the webhook's secret on GitHub,
    /// Gitea, Forgejo and Bitbucket, its secret token or signing token on GitLab, and a
    /// `whsec_` key for the generic form.
    pub secret_ref: SecretKeyRef,
}

/// What a new commit does to a build in progress.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
pub enum Concurrency {
    /// Cancel it and build the new commit.
    #[default]
    Replace,
    /// Let it finish, then build the new commit.
    Queue,
}

/// A notification after a successful build.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct NotifyTarget {
    /// The receiver.
    #[serde(rename = "type")]
    pub kind: NotifyType,
    /// Where to POST.
    #[cfg_attr(feature = "schema", schemars(length(min = 1, max = MAX_URL), regex(pattern = "^https?://")))]
    pub url: String,
    /// A token or HMAC key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref: Option<SecretRef>,
}

/// Notification receivers.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
pub enum NotifyType {
    /// Keel's native webhook, `{"name", "tag"}`.
    #[serde(rename = "keel")]
    Keel,
}

/// What the controller knows about a `Build`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BuildStatus {
    /// The generation last acted on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    /// What the source holds now, and what was built from it.
    #[serde(default, skip_serializing_if = "SourceStatus::is_empty")]
    pub source: SourceStatus,
    /// The newest `BuildRun`, whoever created it, finished or not. It stays here when that run is
    /// deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<LastRun>,
    /// The newest successful `BuildRun` by creation, also after later failures. An older run that
    /// finishes late does not replace it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_successful_run: Option<SuccessfulRun>,
    /// The plan of the newest successful run whose `agent` planner ran. A new run reuses it while
    /// the `Build` names the builder and the `contextDir` it was made for, unless the source has a
    /// `Dockerfile` there or the run's `cachePolicy` is `Ignore`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<SavedPlan>,
    /// `Ready`, `Reconciling` and `Stalled` as kstatus reads them, with `SourceReady` and
    /// `BuilderReady` as the causes. For the current settings, `Ready` follows the newest
    /// attempt by creation, the run in `lastRun` when that one has these settings. It is `Unknown`
    /// while that attempt is unfinished or absent, `True` on success and `False` on failure or
    /// cancellation. `Reconciling` names the newest unfinished attempt of these settings while any
    /// remain. It is `False` once all finish and absent before the first attempt.
    /// A `Build` with no `observedGeneration` is a
    /// new one, and its first status write marks that the controller has cleared its repositories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_CONDITIONS)))]
    pub conditions: Vec<Condition>,
}

/// What a `Build`'s source holds.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SourceStatus {
    /// The commit the ref points at, or the digest of the archive uploaded last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_REVISION), regex(pattern = REVISION_PATTERN)))]
    pub revision: Option<String>,
    /// The full name of the ref `revision` came from, such as `refs/heads/master` when the
    /// `Build` names `HEAD`.
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_RESOLVED_REF)))]
    pub git_ref: Option<String>,
    /// When the ref was last resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>", extend("format" = "date-time")))]
    pub resolved_time: Option<Timestamp>,
    /// When a webhook last woke this `Build`; written by the receiver only. Later than
    /// `resolvedTime`: the ref is asked again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>", extend("format" = "date-time")))]
    pub webhook_time: Option<Timestamp>,
    /// The last build of what the source held. A `BuildRun` that names a revision itself does not
    /// count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt: Option<Attempt>,
}

impl SourceStatus {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A revision of the source that a `BuildRun` was created for. The revision is not built again
/// on its own, also after a failure or when that run is deleted.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Attempt {
    /// The commit or the archive's digest.
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_REVISION), regex(pattern = REVISION_PATTERN)))]
    pub revision: String,
    /// When its `BuildRun` was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>", extend("format" = "date-time")))]
    pub time: Option<Timestamp>,
}

/// The newest `BuildRun` of a `Build`, also when it was deleted.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LastRun {
    /// Its name.
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_NAME)))]
    pub name: String,
    /// The commit or archive digest it builds, once it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_REVISION), regex(pattern = REVISION_PATTERN)))]
    pub revision: Option<String>,
    /// When it was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>", extend("format" = "date-time")))]
    pub time: Option<Timestamp>,
    /// The `specHash` of the last run that read the settings. Settings with another hash build
    /// the revision again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_SPEC_HASH)))]
    pub spec_hash: Option<String>,
}

/// The newest successful `BuildRun` of a `Build`, and its image.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SuccessfulRun {
    /// Its name.
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_NAME)))]
    pub name: String,
    /// The commit or archive digest it built.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_REVISION), regex(pattern = REVISION_PATTERN)))]
    pub revision: Option<String>,
    /// Its image, `<repository>:<tag>@<digest>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = 1024)))]
    pub image: Option<String>,
    /// Ports the image declares in its `ExposedPorts`, as the image config writes them
    /// (`3000/tcp`, `53/udp`), sorted. Empty when it declares none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_EXPOSED_PORTS), inner(length(max = 32))))]
    pub exposed_ports: Vec<String>,
}

/// A plan a run saved: the files its `agent` planner wrote, pushed as an image beside the `Build`'s
/// images.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SavedPlan {
    /// The plan artifact, `<repository>@<digest>`.
    #[cfg_attr(feature = "schema", schemars(length(max = 1024)))]
    pub image: String,
    /// The `ClusterBuilder` whose planner wrote it.
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_NAME)))]
    pub builder: String,
    /// The build context in the source it was written for, `.` for the root. Builder v0.4.1 and
    /// earlier did not record it; such a plan is used for any context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = MAX_PATH)))]
    pub context_dir: Option<String>,
}

/// The `reason` of a `Build` or `ClusterBuilder` condition, written as its name.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConditionReason {
    /// `SourceReady`: no archive has been uploaded yet.
    WaitingForUpload,
    /// `SourceReady`: an archive has been uploaded.
    Archive,
    /// `SourceReady`: the ref resolved to a commit.
    Resolved,
    /// `SourceReady`: the repository has no such ref.
    RefNotFound,
    /// `SourceReady`: the server refused the credentials or the repository.
    AuthFailed,
    /// `SourceReady`: the repository URL is not one the builder can fetch.
    UnsupportedURL,
    /// `SourceReady`: the credentials the source names are missing.
    CredentialsMissing,
    /// `SourceReady`: the credentials do not fit the URL, or do not parse.
    CredentialsInvalid,
    /// `SourceReady`: the credentials' Secret could not be read.
    CredentialsUnreadable,
    /// `SourceReady`: the controller lacks a right of its namespace role in the namespace.
    NamespaceNotAllowed,
    /// `SourceReady`: the SSH host key is not in `known_hosts`.
    HostKeyMismatch,
    /// `SourceReady`: the ref could not be asked, or the answer was not understood.
    ResolveFailed,
    /// `SourceReady`: the GitHub App's Secret is missing or unusable.
    GitHubAppMissing,
    /// `SourceReady`: the namespace may not use the App installation.
    InstallationNotAllowed,
    /// `BuilderReady`: the `ClusterBuilder` exists.
    Found,
    /// `BuilderReady`: there is no such `ClusterBuilder`.
    BuilderNotFound,
    /// `Ready`: no attempt exists for the current settings.
    NotBuilt,
    /// `Reconciling` is `True` while any current attempt is unfinished.
    /// `Ready` is `Unknown` while the newest current attempt is unfinished.
    Building,
    /// `Ready`: the newest attempt of the current settings succeeded.
    Succeeded,
    /// `Ready`: the newest attempt of the current settings failed without a reason.
    Failed,
    /// `Ready`: the `Build` is being deleted, and the registry has not deleted its images.
    ImagesNotDeleted,
    /// A reason this version does not know.
    #[serde(other)]
    Unknown,
}

impl std::fmt::Display for ConditionReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::build_run::{Phase, Reason};

    /// A client that sets neither field writes neither, and the definition's defaults fill them in.
    #[test]
    fn default_triggers_and_concurrency_are_left_out() {
        let written = serde_json::json!({
            "source": {"type": "git", "git": {"url": "https://github.com/acme/api", "ref": "main"}},
            "builderRef": "railpack",
        });
        let spec: BuildSpec = serde_json::from_value(written.clone()).unwrap();
        assert_eq!(spec.triggers, TriggerSpec::default());
        assert_eq!(spec.concurrency, Concurrency::Replace);
        assert_eq!(serde_json::to_value(&spec).unwrap(), written);
    }

    #[test]
    fn a_condition_reason_is_written_as_its_name() {
        for (reason, written) in [
            (ConditionReason::WaitingForUpload, "WaitingForUpload"),
            (ConditionReason::UnsupportedURL, "UnsupportedURL"),
            (ConditionReason::GitHubAppMissing, "GitHubAppMissing"),
            (ConditionReason::BuilderNotFound, "BuilderNotFound"),
            (ConditionReason::NotBuilt, "NotBuilt"),
        ] {
            assert_eq!(reason.to_string(), written);
            assert_eq!(serde_json::to_value(reason).unwrap(), json!(written));
        }
    }

    #[test]
    fn a_run_reason_is_written_as_its_name() {
        assert_eq!(Reason::OutOfMemory.to_string(), "OutOfMemory");
        assert_eq!(Phase::Succeeded.to_string(), "Succeeded");
    }
}
