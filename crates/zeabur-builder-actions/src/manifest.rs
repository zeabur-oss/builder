//! The run a workflow asks for: its `Build`, the builder it names, its `BuildRun` and where it
//! pushes. Pure: the event and the files it reads are passed in.
//!
//! The `Build` is the one the controller reads, minus what the workflow decides instead:
//! triggers, concurrency, history and notifications belong to the workflow's `on:` and its
//! `concurrency:`, and credentials come from `actions/checkout` and `github.token`. The API server
//! checks a `Build`'s fields against the CRD in a cluster. [`check`] applies the same limits, and
//! the patterns the build reads paths and names with.

use std::sync::LazyLock;

use jiff::Timestamp;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use regex::Regex;
use serde::Deserialize;
use zeabur_builder_api::build::{
    Build, BuildSpec, Concurrency, GitSource, MAX_ENV, MAX_EXTRA_TAGS, MAX_PATH, MAX_TAG_TEMPLATE,
    OutputSpec, RELATIVE_PATH_PATTERN, SourceKind, SourceSpec, TriggerSpec,
};
use zeabur_builder_api::build_run::{BuildRun, BuildRunSpec, Trigger};
use zeabur_builder_api::cluster_builder::{
    AgentPlanner, ClusterBuilderSpec, Frontend, FrontendSpec, ModelAuth, ModelSpec, Planner,
    PlannerSpec, agent_timeout,
};
use zeabur_builder_api::common::SecretKeyRef;
use zeabur_builder_core::repo::RepoKey;
use zeabur_builder_jobspec::run;

/// The API version and kind of a `Build` manifest.
pub(crate) const API_VERSION: &str = "builder.zeabur.com/v1alpha1";
/// The registry a workflow publishes to with `github.token`.
pub(crate) const GHCR: &str = "ghcr.io";
/// The secret and key the agent's model key is read from.
pub(crate) const MODEL_SECRET: (&str, &str) = ("model", "key");

static RELATIVE_PATH: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(RELATIVE_PATH_PATTERN).ok());
/// `metadata.name`: one path component of an image repository.
static NAME: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9]+(?:[._-][a-z0-9]+)*$").ok());
/// An image repository path below the registry host.
static REPOSITORY: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9]+(?:(?:[._/]|__|-+)[a-z0-9]+)*$").ok());
static TAG: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$").ok());
static VARIABLE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]{0,127}$").ok());

fn matches(pattern: &LazyLock<Option<Regex>>, value: &str) -> bool {
    pattern.as_ref().is_some_and(|re| re.is_match(value))
}

/// What the workflow run is, from the runner's `GITHUB_*` variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Event {
    /// `owner/name`, as GitHub spells it.
    pub(crate) repository: String,
    /// `GITHUB_REPOSITORY_OWNER`.
    pub(crate) owner: String,
    /// The commit.
    pub(crate) sha: String,
    /// `refs/heads/…`.
    pub(crate) git_ref: String,
    /// The repository's default branch.
    pub(crate) default_branch: String,
    /// `GITHUB_RUN_ID`.
    pub(crate) run_id: String,
    /// `push`, `schedule` or `workflow_dispatch`.
    pub(crate) name: String,
}

/// How a workflow without a manifest picks its builder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Mode {
    /// The root Dockerfile, else Railpack.
    Auto,
    /// The root Dockerfile.
    Dockerfile,
    /// Railpack.
    Railpack,
    /// The agent, unless the root Dockerfile exists.
    Agent,
}

/// The builder a mode uses. A root Dockerfile always wins over the agent, so a model is never
/// asked to write a Dockerfile the repository has.
pub(crate) const fn builder_ref(mode: Mode, has_dockerfile: bool) -> &'static str {
    match (mode, has_dockerfile) {
        (Mode::Dockerfile, _) | (Mode::Auto | Mode::Agent, true) => "dockerfile",
        (Mode::Auto | Mode::Railpack, false) | (Mode::Railpack, true) => "railpack",
        (Mode::Agent, false) => "agent",
    }
}

/// Why a manifest cannot run here.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ManifestError {
    #[error("the manifest is not valid JSON or YAML converted to JSON: {0}")]
    Parse(String),
    #[error("expected a {API_VERSION} Build")]
    Kind,
    #[error("metadata.name must be lowercase letters, digits and . _ -")]
    Name,
    #[error("{0} is configured in the workflow, not in this Build")]
    WorkflowField(&'static str),
    #[error("build from the checked-out commit: source.type must be git")]
    Archive,
    #[error("actions/checkout provides the credentials. Remove {0}")]
    Credentials(&'static str),
    #[error("source.git.url must be this repository, {0}")]
    Url(String),
    #[error("source.git.ref must be the event's ref, {0}")]
    Ref(String),
    #[error("{0} must be a relative path inside the repository")]
    Path(&'static str),
    #[error("output.image must be an untagged repository under ghcr.io/{0}/")]
    Image(String),
    #[error("github.token publishes to GHCR. Remove output.pushSecretRef")]
    PushSecret,
    #[error("invalid output.tagTemplate: {0}")]
    TagTemplate(String),
    #[error("output.extraTags holds at most {MAX_EXTRA_TAGS} tags of letters, digits and . _ -")]
    Tag,
    #[error("spec.env holds at most {MAX_ENV} variables with unique names")]
    Env,
    #[error("spec.env `{0}` needs exactly one of value and valueFrom")]
    EnvValue(String),
    #[error("the agent needs a provider and a model")]
    Model,
    #[error("unknown builder `{0}`: use dockerfile, railpack or agent")]
    Builder(String),
}

/// The type of a manifest.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Head {
    #[serde(default)]
    api_version: String,
    #[serde(default)]
    kind: String,
}

/// Reads a `Build` manifest, already JSON.
///
/// # Errors
///
/// When it is not a `Build` of this API version.
pub(crate) fn parse(json: &str) -> Result<Build, ManifestError> {
    let head: Head = serde_json::from_str(json).map_err(|e| ManifestError::Parse(e.to_string()))?;
    if head.api_version != API_VERSION || head.kind != "Build" {
        return Err(ManifestError::Kind);
    }
    serde_json::from_str(json).map_err(|e| ManifestError::Parse(e.to_string()))
}

/// The `Build` of a workflow without a manifest: the repository root, pushed to
/// `ghcr.io/<owner>/<name>` with the controller's default tag,
/// [`DEFAULT_TEMPLATE`](zeabur_builder_core::tag::DEFAULT_TEMPLATE) (`<branch>-<unix time>-<short
/// SHA>`, which sorts by time for Keel, Flux and Argo CD Image Updater), and `latest`.
pub(crate) fn default_build(event: &Event, builder_ref: &str) -> Build {
    let mut build = Build::new(
        "app",
        BuildSpec {
            source: SourceSpec {
                kind: SourceKind::Git {
                    git: GitSource {
                        url: format!("https://github.com/{}", event.repository),
                        git_ref: event.git_ref.clone(),
                        credentials_ref: None,
                        github_app: None,
                    },
                },
                context_dir: None,
                dockerfile: None,
            },
            builder_ref: builder_ref.to_owned(),
            output: Some(OutputSpec {
                image: Some(format!("{GHCR}/{}", event.repository.to_lowercase())),
                tag_template: None,
                extra_tags: vec!["latest".to_owned()],
                push_secret_ref: None,
            }),
            env: Vec::new(),
            triggers: TriggerSpec::default(),
            concurrency: Concurrency::default(),
            history_limit: None,
            notify: Vec::new(),
            suspend: false,
        },
    );
    build.metadata.namespace = Some(event.owner.to_lowercase());
    build
}

/// Checks a `Build` against the event and the limits the CRD sets, and fills in its namespace.
/// Returns the image repository it pushes to.
///
/// # Errors
///
/// The first field that cannot run here.
pub(crate) fn check(build: &mut Build, event: &Event) -> Result<String, ManifestError> {
    let owner = event.owner.to_lowercase();
    let name = build.metadata.name.clone().unwrap_or_default();
    if name.len() > 63 || !matches(&NAME, &name) {
        return Err(ManifestError::Name);
    }
    build.metadata.namespace = Some(owner.clone());
    // The `Build` has no uid here, so the run saves no plan in the package.
    build.metadata.uid = None;
    let spec = &build.spec;
    for (field, set) in [
        ("triggers", spec.triggers != TriggerSpec::default()),
        ("concurrency", spec.concurrency != Concurrency::default()),
        ("historyLimit", spec.history_limit.is_some()),
        ("notify", !spec.notify.is_empty()),
        ("suspend", spec.suspend),
    ] {
        if set {
            return Err(ManifestError::WorkflowField(field));
        }
    }
    let SourceKind::Git { git } = &spec.source.kind else {
        return Err(ManifestError::Archive);
    };
    if git.credentials_ref.is_some() {
        return Err(ManifestError::Credentials("source.git.credentialsRef"));
    }
    if git.github_app.is_some() {
        return Err(ManifestError::Credentials("source.git.githubApp"));
    }
    let checked_out = format!("https://github.com/{}", event.repository);
    let same = RepoKey::parse(&git.url)
        .ok()
        .zip(RepoKey::parse(&checked_out).ok())
        .is_some_and(|(a, b)| a == b);
    if !same {
        return Err(ManifestError::Url(event.repository.clone()));
    }
    let wanted = match git.git_ref.as_str() {
        "" | "HEAD" => format!("refs/heads/{}", event.default_branch),
        other => other.to_owned(),
    };
    if wanted != event.git_ref && wanted != run::short_ref(&event.git_ref) {
        return Err(ManifestError::Ref(event.git_ref.clone()));
    }
    for (field, path) in [
        ("source.contextDir", &spec.source.context_dir),
        ("source.dockerfile", &spec.source.dockerfile),
    ] {
        if let Some(path) = path
            && (path.len() > MAX_PATH || !matches(&RELATIVE_PATH, path))
        {
            return Err(ManifestError::Path(field));
        }
    }
    let output = spec.output.as_ref();
    if output.is_some_and(|o| o.push_secret_ref.is_some()) {
        return Err(ManifestError::PushSecret);
    }
    let image = output
        .and_then(|o| o.image.clone())
        .unwrap_or_else(|| format!("{GHCR}/{owner}/{name}"));
    let path = image.strip_prefix(&format!("{GHCR}/{owner}/"));
    if !path.is_some_and(|p| matches(&REPOSITORY, p)) {
        return Err(ManifestError::Image(owner));
    }
    if output
        .and_then(|o| o.tag_template.as_ref())
        .is_some_and(|t| t.len() > MAX_TAG_TEMPLATE)
    {
        return Err(ManifestError::TagTemplate("too long".to_owned()));
    }
    let extra = output.map_or(&[][..], |o| &o.extra_tags[..]);
    if extra.len() > MAX_EXTRA_TAGS || !extra.iter().all(|t| matches(&TAG, t)) {
        return Err(ManifestError::Tag);
    }
    if spec.env.len() > MAX_ENV {
        return Err(ManifestError::Env);
    }
    let mut names = std::collections::BTreeSet::new();
    for var in &spec.env {
        if !matches(&VARIABLE, &var.name) || !names.insert(var.name.as_str()) {
            return Err(ManifestError::Env);
        }
        if var.value.is_some() == var.value_from.is_some() {
            return Err(ManifestError::EnvValue(var.name.clone()));
        }
    }
    Ok(image)
}

/// The run of this workflow job: the event's commit and ref, named after the `Build` and the
/// workflow run.
pub(crate) fn build_run(build: &Build, event: &Event, created: Timestamp) -> BuildRun {
    let name = build.metadata.name.as_deref().unwrap_or_default();
    let prefix: String = name.chars().take(38).collect();
    let mut run = BuildRun::new(
        &format!("{prefix}-{}", event.run_id),
        BuildRunSpec {
            build_ref: name.to_owned(),
            revision: event.sha.clone(),
            git_ref: Some(event.git_ref.clone()),
            trigger: Some(if event.name == "push" {
                Trigger::Webhook
            } else {
                Trigger::Manual
            }),
        },
    );
    run.metadata.namespace.clone_from(&build.metadata.namespace);
    run.metadata.uid = Some(event.run_id.clone());
    run.metadata.creation_timestamp = Some(Time(created));
    run
}

/// The images of the Builder release the workflow verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Images {
    /// `builder-job`, which also runs the agent.
    pub(crate) job: String,
    /// `builder-railpack`.
    pub(crate) railpack: String,
    /// The Railpack frontend of the chart's `railpackFrontend`, which matches the railpack in
    /// `builder-railpack`.
    pub(crate) railpack_frontend: String,
}

/// The model of the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Model {
    /// A Rig provider, such as `openai`.
    pub(crate) provider: String,
    /// The provider's model name.
    pub(crate) model: String,
}

/// The `ClusterBuilder` a cluster with the chart's defaults offers under `name`.
///
/// # Errors
///
/// For another name.
pub(crate) fn builder(
    name: &str,
    images: &Images,
    model: Option<&Model>,
) -> Result<ClusterBuilderSpec, ManifestError> {
    let dockerfile = FrontendSpec {
        kind: Frontend::Dockerfile,
        opts: std::collections::BTreeMap::new(),
    };
    Ok(match (name, model) {
        ("dockerfile", _) => ClusterBuilderSpec {
            planner: Planner::Dockerfile,
            frontend: dockerfile,
        },
        ("railpack", _) => ClusterBuilderSpec {
            planner: Planner::Railpack {
                railpack: PlannerSpec {
                    image: images.railpack.clone(),
                    timeout: None,
                    resources: None,
                },
            },
            frontend: FrontendSpec {
                kind: Frontend::Gateway {
                    source: images.railpack_frontend.clone(),
                },
                opts: std::collections::BTreeMap::new(),
            },
        },
        ("agent", Some(model)) => ClusterBuilderSpec {
            planner: Planner::Agent {
                agent: AgentPlanner {
                    timeout: agent_timeout(),
                    resources: None,
                    model: ModelSpec {
                        provider: model.provider.clone(),
                        model: model.model.clone(),
                        base_url: None,
                        auth: ModelAuth::ApiKey {
                            api_key: SecretKeyRef {
                                name: MODEL_SECRET.0.to_owned(),
                                key: MODEL_SECRET.1.to_owned(),
                            },
                        },
                    },
                },
            },
            frontend: dockerfile,
        },
        ("agent", None) => return Err(ManifestError::Model),
        (other, _) => return Err(ManifestError::Builder(other.to_owned())),
    })
}

#[cfg(test)]
mod tests;
