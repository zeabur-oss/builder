//! What one run executes, before it becomes a Kubernetes Job: the containers in order, what each
//! reads, and the [`BuildPlan`] the `build` step runs.
//!
//! A [`Steps`] names no Kubernetes object. A value is [`Arg::Value`] or [`EnvValue::Value`]
//! when it comes from a user, so a backend that expands variables (the kubelet expands `$(VAR)`)
//! can keep it literal. A step lists the credentials it reads as [`Mount`]s, and the buildkitd
//! address says whether `buildctl` needs a client certificate ([`Buildkit`]).
//!
//! [`crate::job`] renders a `Steps` as a Pod. A backend that runs containers directly reads the
//! same values.

use serde::{Deserialize, Serialize};
use zeabur_builder_api::build::{Build, EnvVar as BuildEnvVar, SourceKind};
use zeabur_builder_api::build_run::{BuildRun, CachePolicy};
use zeabur_builder_api::cluster_builder::{
    AgentPlanner, AnthropicFederation, ClusterBuilderSpec, Frontend as FrontendKind, ModelAuth,
    OpenAiFederation, Planner, PlannerSpec, Resources,
};
use zeabur_builder_core::build_plan::{self, BuildPlan, Image, NonRoot, Output, PREVIOUS_DIGEST};
use zeabur_builder_core::repo::RepoKey;
use zeabur_builder_core::result::is_digest;
use zeabur_builder_core::{archive, is_commit_sha, plan};

use crate::JobError;

/// The workspace every step mounts read-write, with `/tmp`.
pub const WORKSPACE: &str = "/workspace";
pub(crate) const SRC: &str = "/workspace/src";
pub(crate) const PLAN: &str = "/workspace/plan";
const OUT: &str = "/workspace/out";
/// Where `zeabur-builder-job build` writes the Railpack plan it rewrites and the second
/// build's Dockerfile, so the plan folder keeps what the planner wrote.
const NON_ROOT: &str = "/workspace/out/non-root";
const GIT_CREDENTIALS: &str = "/etc/zeabur-builder/git";
const BUILDKIT_TLS: &str = "/etc/zeabur-builder/buildkit";
const BUILDKIT_SOCKET: &str = "/run/buildkit";
const REGISTRY_AUTH: &str = "/etc/zeabur-builder/registry";
/// The directory of the build plan file.
pub(crate) const BUILD_PLAN_DIR: &str = "/etc/zeabur-builder/build-plan";
/// The build plan file in [`BUILD_PLAN_DIR`].
pub(crate) const BUILD_PLAN_FILE: &str = "plan.json";
const MODEL_TOKEN_DIR: &str = "/var/run/secrets/zeabur.com/model";
pub(crate) const MODEL_TOKEN: &str = "/var/run/secrets/zeabur.com/model/token";
/// The registry's CA, PEM, in the `fetch` container of an archive source.
pub const REGISTRY_CA_ENV: &str = "ZB_REGISTRY_CA";
/// Prefix of the build container's variables that carry `Build.spec.env`, so a variable named
/// `PATH` or `BUILDKIT_HOST` cannot change how `buildctl` runs.
pub const SECRET_ENV_PREFIX: &str = "ZB_SECRET_";
/// Where Kiri Forge keeps its layers, step cache and cache mounts.
pub(crate) const FORGE_STATE: &str = "/var/lib/kiri-forge";
/// Where `zeabur-builder-job build` writes [`REGISTRY_CA_ENV`] for Kiri Forge.
const FORGE_REGISTRY_CA: &str = "/tmp/registry-ca.crt";
/// The variable that carries the model API key of an `apiKey` agent.
pub const MODEL_API_KEY_ENV: &str = "ZB_MODEL_API_KEY";

/// How `buildctl` and the agent reach buildkitd.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Buildkit<'a> {
    /// A TCP address with the client certificate in [`Mount::BuildkitTls`]
    /// (`buildctl --tlsdir`).
    Tls {
        /// `tcp://…`.
        addr: &'a str,
    },
    /// A Unix socket in [`Mount::BuildkitSocket`], which needs no client certificate.
    Plain {
        /// `unix:///run/buildkit/…`.
        addr: &'a str,
    },
}

impl<'a> Buildkit<'a> {
    const fn addr(self) -> &'a str {
        match self {
            Self::Tls { addr } | Self::Plain { addr } => addr,
        }
    }

    const fn tls(self) -> bool {
        matches!(self, Self::Tls { .. })
    }
}

/// What a run is made of, independent of where it runs.
#[derive(Debug, Clone, Copy)]
pub struct RunInputs<'a> {
    /// The run. Its namespace must be set for an archive source.
    pub build_run: &'a BuildRun,
    /// Its `Build`.
    pub build: &'a Build,
    /// The `ClusterBuilder`.
    pub builder: &'a ClusterBuilderSpec,
    /// The image repository to push to, without a tag.
    pub image: &'a str,
    /// The default registry, which holds the archives of archive sources.
    pub registry: &'a str,
    /// The default registry's CA, PEM, when a public CA did not sign its certificate.
    pub registry_ca: Option<&'a str>,
    /// Whether the registries speak plain HTTP.
    pub registry_http: bool,
    /// Whether a build [`uses_forge`] can take runs on Kiri Forge, not on `buildkit`.
    pub forge: bool,
    /// The rendered tags, the first one from the template.
    pub tags: &'a [String],
    /// The buildkitd to build on.
    pub buildkit: Buildkit<'a>,
    /// The job image.
    pub job_image: &'a str,
    /// Whether `fetch` reads credentials from [`Mount::GitCredentials`].
    pub git_credentials: bool,
    /// The digest of the saved plan in `image` to restore instead of running the planner.
    pub saved_plan: Option<&'a str>,
    /// Whether the agent reviews the repository's Dockerfile (`--review`): trial-builds it and
    /// fixes it if it fails, instead of taking it as is. Only GitHub Actions' review mode sets it.
    pub review: bool,
}

/// The steps of one run, in order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Steps {
    /// Fetches the source into `/workspace/src`.
    pub fetch: Step,
    /// Writes `/workspace/plan`. A Dockerfile builder has none.
    pub plan: Option<Step>,
    /// Runs [`Steps::build_plan`], read from `/etc/zeabur-builder/build-plan/plan.json`.
    pub build: Step,
    /// What the `build` step runs.
    pub build_plan: BuildPlan,
    /// The source revision.
    pub revision: String,
    /// The audience-bound token the `plan` step reads from [`Mount::ModelToken`].
    pub model_token: Option<ModelToken>,
}

/// One container.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Step {
    /// The image.
    pub image: String,
    /// The entry point.
    pub command: Vec<Arg>,
    /// The arguments after it.
    pub args: Vec<Arg>,
    /// The environment, in order.
    pub env: Vec<Env>,
    /// What it reads besides `/workspace` and `/tmp`, which every step mounts read-write.
    pub mounts: Vec<Mount>,
    /// Where the step's result is.
    pub result: StepResult,
    /// The planner's requests and limits, for a `plan` step whose planner sets them.
    pub resources: Option<Resources>,
}

/// One argument.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Arg {
    /// Text written here, such as a script, passed unchanged.
    Raw(String),
    /// A value from a user, kept literal by a backend that expands variables.
    Value(String),
    /// `prefix` followed by the value of the step's variable `var`, expanded when the step
    /// starts, so the value never appears in the arguments.
    Env {
        /// Text before the value.
        prefix: String,
        /// The variable.
        var: String,
    },
}

/// One environment variable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Env {
    /// The name.
    pub name: String,
    /// The value.
    pub value: EnvValue,
}

/// An environment variable's value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EnvValue {
    /// Text written here, passed unchanged.
    Raw(String),
    /// A value from a user, kept literal by a backend that expands variables.
    Value(String),
    /// A key of a named secret.
    Secret {
        /// The secret.
        name: String,
        /// The key.
        key: String,
    },
}

/// What a step reads besides its workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mount {
    /// Git credentials: `username` and `password`, or `ssh-privatekey` and `known_hosts`.
    GitCredentials,
    /// The buildkitd client certificate: `ca.pem`, `cert.pem` and `key.pem`.
    BuildkitTls,
    /// The directory of buildkitd's Unix socket, for [`Buildkit::Plain`].
    BuildkitSocket,
    /// A Docker `config.json` with the registry credentials.
    RegistryAuth,
    /// The [`BuildPlan`] as `plan.json`.
    BuildPlan,
    /// The model token as `token`.
    ModelToken,
}

impl Mount {
    /// The directory the step reads it from.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::GitCredentials => GIT_CREDENTIALS,
            Self::BuildkitTls => BUILDKIT_TLS,
            Self::BuildkitSocket => BUILDKIT_SOCKET,
            Self::RegistryAuth => REGISTRY_AUTH,
            Self::BuildPlan => BUILD_PLAN_DIR,
            Self::ModelToken => MODEL_TOKEN_DIR,
        }
    }
}

/// Where a step's result is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepResult {
    /// The last lines of its output, if it fails.
    Logs,
    /// `/dev/termination-log`, a [`zeabur_builder_core::result::BuildResult`].
    File,
}

/// A service account token for a model provider's audience.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelToken {
    /// The service account.
    pub service_account: String,
    /// The audience.
    pub audience: String,
}

/// What the builder and the saved plan make of one run, decided once.
struct Resolved<'a> {
    /// The `plan` container.
    plan: Plan<'a>,
    /// How the `build` container reads the plan.
    frontend: Frontend<'a>,
}

/// The `plan` container.
enum Plan<'a> {
    /// None: the repository has its own Dockerfile.
    None,
    /// `zeabur-builder-job plan restore` unpacks the saved plan with this digest instead of
    /// planning.
    Restore(&'a str),
    /// `railpack prepare`.
    Railpack(&'a PlannerSpec),
    /// `zeabur-builder-agent`.
    Agent(&'a AgentPlanner),
}

/// How the `build` container reads the plan.
enum Frontend<'a> {
    /// A Dockerfile frontend, `dockerfile.v0` or an image, reading `filename` in `dir`.
    Dockerfile {
        image: Option<&'a str>,
        dir: String,
        filename: String,
    },
    /// Railpack's frontend image. It writes an image that runs as root, so a second build
    /// makes it run as a non-root user ([`non_root_build`]).
    Railpack { image: &'a str },
}

/// Resolves the builder for this run; `context` is the build context in the step.
fn resolve<'a>(inputs: &RunInputs<'a>, context: &str) -> Resolved<'a> {
    let builder = inputs.builder;
    let plan = match (&builder.planner, inputs.saved_plan.filter(|d| is_digest(d))) {
        (Planner::Dockerfile, _) => Plan::None,
        (Planner::Railpack { .. } | Planner::Agent { .. }, Some(digest)) => Plan::Restore(digest),
        (Planner::Railpack { railpack }, None) => Plan::Railpack(railpack),
        (Planner::Agent { agent }, None) => Plan::Agent(agent),
    };
    let image = match &builder.frontend.kind {
        FrontendKind::Dockerfile => None,
        FrontendKind::Gateway { source } => Some(source.as_str()),
    };
    let frontend = match (&builder.planner, image) {
        (Planner::Railpack { .. }, Some(image)) => Frontend::Railpack { image },
        (Planner::Dockerfile, image) => {
            let path = inputs
                .build
                .spec
                .source
                .dockerfile
                .as_deref()
                .unwrap_or("Dockerfile");
            let (dir, filename) = path
                .rsplit_once('/')
                .map_or((None, path), |(d, f)| (Some(d), f));
            Frontend::Dockerfile {
                image,
                dir: dir.map_or_else(|| context.to_owned(), |d| format!("{context}/{d}")),
                filename: filename.to_owned(),
            }
        }
        (Planner::Railpack { .. } | Planner::Agent { .. }, image) => Frontend::Dockerfile {
            image,
            dir: PLAN.to_owned(),
            filename: "Dockerfile".to_owned(),
        },
    };
    Resolved { plan, frontend }
}

/// Whether Kiri Forge can build this in the Job's own container, without a buildkitd: the
/// repository's Dockerfile with the built-in frontend.
#[must_use]
pub fn uses_forge(builder: &ClusterBuilderSpec) -> bool {
    matches!(builder.planner, Planner::Dockerfile)
        && matches!(builder.frontend.kind, FrontendKind::Dockerfile)
}

fn forged(inputs: &RunInputs<'_>) -> bool {
    inputs.forge && uses_forge(inputs.builder)
}

/// The steps of a run.
///
/// # Errors
///
/// When there is no tag, the revision does not fit the source, the repository URL is not one
/// `fetch` may use, an archive run has no namespace, or a literal variable is too long.
pub fn steps(inputs: &RunInputs<'_>) -> Result<Steps, JobError> {
    // Linux allows 32 pages per string. Allow for 4 KiB pages, the prefix, '=' and the NUL.
    const MAX_STRING: usize = 32 * 4096;
    if inputs.tags.is_empty() {
        return Err(JobError::NoTags);
    }
    let revision = inputs.build_run.revision().unwrap_or_default();
    let source = &inputs.build.spec.source;
    let repo = match &source.kind {
        SourceKind::Git { git } if is_commit_sha(revision) => Some(RepoKey::of_build(&git.url)?),
        SourceKind::Archive if is_digest(revision) => None,
        SourceKind::Git { .. } | SourceKind::Archive => {
            return Err(JobError::Revision(revision.to_owned()));
        }
    };
    for var in &inputs.build.spec.env {
        let max = MAX_STRING.saturating_sub(SECRET_ENV_PREFIX.len() + var.name.len() + 2);
        if var.value.as_ref().is_some_and(|value| value.len() > max) {
            return Err(JobError::EnvTooLong {
                name: var.name.clone(),
                max,
            });
        }
    }
    let context = context_path(inputs);
    let resolved = resolve(inputs, &context);
    let fetch = match &source.kind {
        SourceKind::Git { git } => fetch_step(inputs, &git.url),
        SourceKind::Archive => {
            let namespace = inputs
                .build_run
                .metadata
                .namespace
                .as_deref()
                .ok_or(JobError::Metadata("namespace"))?;
            archive_step(inputs, namespace)
        }
    };
    Ok(Steps {
        fetch,
        plan: plan_step(inputs, &resolved, &context),
        build: build_step(inputs),
        build_plan: build_plan(inputs, &resolved, &context, repo.as_ref()),
        revision: revision.to_owned(),
        model_token: model_token(&resolved.plan),
    })
}

/// Fetches exactly one commit and its submodules; `$1` is the URL and `$2` the SHA, both checked
/// before the steps are built. `git fetch <sha>` needs the server to allow it, which GitHub,
/// GitLab, Gitea and `git daemon` (protocol v2) do; the checkout is then verified against the SHA.
///
/// Submodules are fetched shallow at the commits the tree records. A relative submodule URL
/// resolves against `origin`. The basic-auth credentials go only to the host of `$1`
/// ([git-credential], "CREDENTIAL CONTEXTS"). If a submodule cannot be fetched, Git names its
/// path on stderr and the script fails.
///
/// [git-credential]: https://git-scm.com/docs/gitcredentials#_credential_contexts
pub(crate) const FETCH_SCRIPT: &str = r#"set -eu
start=$(date +%s)
mkdir -p /workspace/plan /workspace/out
if [ -f /etc/zeabur-builder/git/ssh-privatekey ]; then
  install -m 0600 /etc/zeabur-builder/git/ssh-privatekey /tmp/id
  export GIT_SSH_COMMAND="ssh -i /tmp/id -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes -o UserKnownHostsFile=/etc/zeabur-builder/git/known_hosts"
fi
if [ -f /etc/zeabur-builder/git/password ]; then
  authority=${1#*://}
  authority=${authority%%/*}
  git config --global "credential.${1%%://*}://${authority##*@}.helper" '!f() { echo username=$(cat /etc/zeabur-builder/git/username); echo password=$(cat /etc/zeabur-builder/git/password); }; f'
fi
git init -q /workspace/src
git -C /workspace/src remote add origin -- "$1"
git -C /workspace/src fetch -q --depth=1 --no-tags origin "$2"
git -C /workspace/src checkout -q --detach FETCH_HEAD
test "$(git -C /workspace/src rev-parse HEAD)" = "$2"
git -C /workspace/src submodule update -q --init --recursive --depth=1
echo "{\"fetch\":$(( $(date +%s) - start ))}" > /workspace/out/fetch.json
"#;

fn fetch_step(inputs: &RunInputs<'_>, url: &str) -> Step {
    Step {
        image: inputs.job_image.to_owned(),
        command: raw(&["sh", "-c", FETCH_SCRIPT, "fetch"]),
        args: vec![
            Arg::Value(url.to_owned()),
            Arg::Raw(inputs.build_run.revision().unwrap_or_default().to_owned()),
        ],
        env: vec![
            raw_env("HOME", "/tmp"),
            raw_env("GIT_TERMINAL_PROMPT", "0"),
            raw_env("GIT_CONFIG_NOSYSTEM", "1"),
            // `ext::` and `file://` URLs would run commands or read the Pod's files.
            raw_env("GIT_ALLOW_PROTOCOL", "https:http:ssh:git"),
        ],
        mounts: if inputs.git_credentials {
            vec![Mount::GitCredentials]
        } else {
            Vec::new()
        },
        // Git's error is on stderr; the controller shows its last lines as the run's message.
        result: StepResult::Logs,
        resources: None,
    }
}

/// The variables of a step that reads the registry credentials and, if set, its CA.
fn registry_env(inputs: &RunInputs<'_>) -> Vec<Env> {
    let mut env = vec![
        raw_env("HOME", "/tmp"),
        raw_env("DOCKER_CONFIG", REGISTRY_AUTH),
    ];
    if let Some(ca) = inputs.registry_ca {
        env.push(value_env(REGISTRY_CA_ENV, ca));
    }
    env
}

/// `zeabur-builder-job` with `--plain-http` for a plain HTTP registry, then `rest`.
fn job_command(inputs: &RunInputs<'_>, words: &[&str], rest: Vec<Arg>) -> Vec<Arg> {
    let mut command = raw(&["zeabur-builder-job"]);
    command.extend(raw(words));
    if inputs.registry_http {
        command.push(Arg::Raw("--plain-http".to_owned()));
    }
    command.extend(rest);
    command
}

/// Fetches the run's archive from the repository of its own namespace and `Build`, with the
/// namespace's push credentials, into `/workspace/src`.
fn archive_step(inputs: &RunInputs<'_>, namespace: &str) -> Step {
    let repository =
        archive::repository(inputs.registry, namespace, &inputs.build_run.spec.build_ref);
    Step {
        image: inputs.job_image.to_owned(),
        command: job_command(
            inputs,
            &["fetch", "archive"],
            vec![
                Arg::Value(repository),
                Arg::Raw(inputs.build_run.revision().unwrap_or_default().to_owned()),
                Arg::Raw(SRC.to_owned()),
            ],
        ),
        args: Vec::new(),
        env: registry_env(inputs),
        mounts: vec![Mount::RegistryAuth],
        result: StepResult::Logs,
        resources: None,
    }
}

/// Runs a planner and records how long it took.
const PLAN_SCRIPT: &str = r#"set -eu
start=$(date +%s)
"$@"
echo "{\"plan\":$(( $(date +%s) - start ))}" > /workspace/out/plan.json
"#;

/// Runs the agent planner, copies its report to the termination message for
/// `BuildRun.status.plan`, and records how long it took. The agent exits 2 when it stops
/// without a Dockerfile.
const AGENT_PLAN_SCRIPT: &str = r#"set -u
start=$(date +%s)
"$@"
code=$?
# BusyBox cp does not overwrite /dev/termination-log.
cat /workspace/plan/info.json > /dev/termination-log
echo "{\"plan\":$(( $(date +%s) - start ))}" > /workspace/out/plan.json
exit "$code"
"#;

fn plan_step(inputs: &RunInputs<'_>, resolved: &Resolved<'_>, context: &str) -> Option<Step> {
    Some(match resolved.plan {
        Plan::None => return None,
        Plan::Restore(digest) => restore_step(inputs, digest),
        Plan::Railpack(planner) => railpack_step(inputs, planner, context),
        Plan::Agent(agent) => agent_step(inputs, agent, context),
    })
}

/// `zeabur-builder-job plan restore`, which unpacks the saved plan into `/workspace/plan`, with
/// the run's push credentials. Only the digest comes from the saved plan; the repository is the
/// one the run pushes to, so a run never reads another repository with them.
fn restore_step(inputs: &RunInputs<'_>, digest: &str) -> Step {
    Step {
        image: inputs.job_image.to_owned(),
        command: job_command(
            inputs,
            &["plan", "restore"],
            vec![
                Arg::Value(inputs.image.to_owned()),
                Arg::Raw(digest.to_owned()),
                Arg::Raw(PLAN.to_owned()),
            ],
        ),
        args: Vec::new(),
        env: registry_env(inputs),
        mounts: vec![Mount::RegistryAuth],
        result: StepResult::Logs,
        resources: None,
    }
}

/// `railpack prepare`, which writes the plan and its info into `/workspace/plan`.
fn railpack_step(inputs: &RunInputs<'_>, planner: &PlannerSpec, context: &str) -> Step {
    let mut env = vec![raw_env("HOME", "/tmp")];
    let mut args = vec![
        Arg::Raw("railpack".to_owned()),
        Arg::Raw("prepare".to_owned()),
        Arg::Value(context.to_owned()),
        Arg::Raw("--plan-out".to_owned()),
        Arg::Raw(format!("{PLAN}/railpack-plan.json")),
        Arg::Raw("--info-out".to_owned()),
        Arg::Raw(format!("{PLAN}/railpack-info.json")),
    ];
    // Railpack records only the names in the plan; values come from the build's secrets.
    for var in &inputs.build.spec.env {
        args.push(Arg::Raw("--env".to_owned()));
        args.push(Arg::Env {
            prefix: format!("{}=", var.name),
            var: format!("{SECRET_ENV_PREFIX}{}", var.name),
        });
        env.push(secret_env(var));
    }
    Step {
        image: planner.image.clone(),
        command: raw(&["sh", "-c", PLAN_SCRIPT, "plan"]),
        args,
        env,
        mounts: Vec::new(),
        result: StepResult::Logs,
        resources: planner.resources.clone(),
    }
}

/// `zeabur-builder-agent`, which trial-builds on the run's buildkitd and writes the Dockerfile
/// into `/workspace/plan`, signed in to the model as [`sign_in`] says.
fn agent_step(inputs: &RunInputs<'_>, agent: &AgentPlanner, context: &str) -> Step {
    let model = &agent.model;
    let mut args = vec![
        Arg::Raw("zeabur-builder-agent".to_owned()),
        Arg::Raw("--context".to_owned()),
        Arg::Value(context.to_owned()),
        Arg::Raw("--buildkit".to_owned()),
        Arg::Raw(inputs.buildkit.addr().to_owned()),
    ];
    let mut mounts = vec![buildkit_mount(inputs.buildkit)];
    if inputs.buildkit.tls() {
        args.extend(raw(&["--tlsdir", BUILDKIT_TLS]));
    }
    args.extend([
        Arg::Raw("--out".to_owned()),
        Arg::Raw(PLAN.to_owned()),
        Arg::Raw("--provider".to_owned()),
        Arg::Value(model.provider.clone()),
        Arg::Raw("--model".to_owned()),
        Arg::Value(model.model.clone()),
    ]);
    if let Some(base_url) = &model.base_url {
        args.extend([
            Arg::Raw("--base-url".to_owned()),
            Arg::Value(base_url.clone()),
        ]);
    }
    if inputs.review {
        args.push(Arg::Raw("--review".to_owned()));
    }
    // Trial builds get the build variables as the final build does; the agent keeps their
    // values out of what the model reads.
    let variables = &inputs.build.spec.env;
    args.extend(
        variables
            .iter()
            .flat_map(|var| [Arg::Raw("--secret".to_owned()), Arg::Raw(var.name.clone())]),
    );
    let sign_in = sign_in(&model.auth);
    if sign_in.token.is_some() {
        mounts.push(Mount::ModelToken);
    }
    Step {
        image: inputs.job_image.to_owned(),
        command: raw(&["sh", "-c", AGENT_PLAN_SCRIPT, "plan"]),
        args,
        env: [
            vec![raw_env("HOME", "/tmp")],
            sign_in.env,
            variables.iter().map(secret_env).collect(),
        ]
        .concat(),
        mounts,
        result: StepResult::Logs,
        resources: agent.resources.clone(),
    }
}

/// How an agent run signs in to the model API: its variables, and the token it exchanges, if
/// any.
struct SignIn {
    env: Vec<Env>,
    token: Option<ModelToken>,
}

/// The variables each provider's SDKs read, so the agent needs no flags of its own.
fn sign_in(auth: &ModelAuth) -> SignIn {
    match auth {
        ModelAuth::ApiKey { api_key } => SignIn {
            env: vec![Env {
                name: MODEL_API_KEY_ENV.to_owned(),
                value: EnvValue::Secret {
                    name: api_key.name.clone(),
                    key: api_key.key.clone(),
                },
            }],
            token: None,
        },
        ModelAuth::AnthropicFederation {
            anthropic_federation: federation,
        } => {
            let mut vars = vec![
                raw_env(
                    "ANTHROPIC_FEDERATION_RULE_ID",
                    &federation.federation_rule_id,
                ),
                raw_env("ANTHROPIC_ORGANIZATION_ID", &federation.organization_id),
                raw_env("ANTHROPIC_IDENTITY_TOKEN_FILE", MODEL_TOKEN),
            ];
            if let Some(workspace) = &federation.workspace_id {
                vars.push(raw_env("ANTHROPIC_WORKSPACE_ID", workspace));
            }
            if let Some(account) = &federation.service_account_id {
                vars.push(raw_env("ANTHROPIC_SERVICE_ACCOUNT_ID", account));
            }
            SignIn {
                env: vars,
                token: Some(ModelToken {
                    service_account: federation.service_account_name.clone(),
                    audience: AnthropicFederation::AUDIENCE.to_owned(),
                }),
            }
        }
        ModelAuth::OpenaiFederation {
            openai_federation: federation,
        } => SignIn {
            env: vec![
                raw_env(
                    "OPENAI_IDENTITY_PROVIDER_ID",
                    &federation.identity_provider_id,
                ),
                raw_env("OPENAI_SERVICE_ACCOUNT_ID", &federation.service_account_id),
                raw_env("OPENAI_IDENTITY_TOKEN_FILE", MODEL_TOKEN),
            ],
            token: Some(ModelToken {
                service_account: federation.service_account_name.clone(),
                audience: OpenAiFederation::AUDIENCE.to_owned(),
            }),
        },
        ModelAuth::TokenExchange {
            token_exchange: exchange,
        } => SignIn {
            env: vec![
                value_env("ZB_TOKEN_EXCHANGE_URL", &exchange.url),
                value_env("ZB_TOKEN_EXCHANGE_SUBJECT_FIELD", &exchange.subject_field),
                value_env(
                    "ZB_TOKEN_EXCHANGE_FORM",
                    &serde_json::to_string(&exchange.form).unwrap_or_default(),
                ),
                raw_env("ZB_TOKEN_EXCHANGE_TOKEN_FILE", MODEL_TOKEN),
            ],
            token: Some(ModelToken {
                service_account: exchange.service_account_name.clone(),
                audience: exchange.audience.clone(),
            }),
        },
    }
}

/// The token an agent run exchanges, if it signs in with federation.
fn model_token(plan: &Plan<'_>) -> Option<ModelToken> {
    match plan {
        Plan::Agent(agent) => sign_in(&agent.model.auth).token,
        Plan::None | Plan::Restore(_) | Plan::Railpack(_) => None,
    }
}

fn build_step(inputs: &RunInputs<'_>) -> Step {
    let mut env = registry_env(inputs);
    env.extend(inputs.build.spec.env.iter().map(secret_env));
    let mut mounts = vec![Mount::RegistryAuth, Mount::BuildPlan];
    if forged(inputs) {
        env.push(raw_env("KIRI_FORGE_STATE", FORGE_STATE));
    } else {
        mounts.insert(0, buildkit_mount(inputs.buildkit));
    }
    Step {
        image: inputs.job_image.to_owned(),
        command: vec![
            Arg::Raw("zeabur-builder-job".to_owned()),
            Arg::Raw("build".to_owned()),
            Arg::Raw(format!("{BUILD_PLAN_DIR}/{BUILD_PLAN_FILE}")),
        ],
        args: Vec::new(),
        env,
        mounts,
        result: StepResult::File,
        resources: None,
    }
}

/// What `zeabur-builder-job build` runs.
fn build_plan(
    inputs: &RunInputs<'_>,
    resolved: &Resolved<'_>,
    context: &str,
    repo: Option<&RepoKey>,
) -> BuildPlan {
    let non_root = matches!(resolved.frontend, Frontend::Railpack { .. });
    let (mut command, secrets_hash_env) = match &resolved.frontend {
        Frontend::Dockerfile { dir, filename, .. } if forged(inputs) => {
            (kfg(inputs, &format!("{dir}/{filename}")), Vec::new())
        }
        frontend => {
            let mut command = buildctl(inputs);
            command.extend(["--local".to_owned(), format!("context={context}")]);
            let secrets_hash_env = frontend_args(inputs, frontend, &mut command);
            (command, secrets_hash_env)
        }
    };
    command.extend(inputs.build.spec.env.iter().flat_map(|var| {
        [
            "--secret".to_owned(),
            format!("id={},env={SECRET_ENV_PREFIX}{}", var.name, var.name),
        ]
    }));
    if forged(inputs) {
        command.push(context.to_owned());
    }
    let builds = if non_root {
        vec![
            build_plan::Build {
                command,
                metadata_file: format!("{OUT}/railpack-metadata.json"),
                output: output(inputs, repo, Vec::new()),
                forge: false,
            },
            non_root_build(inputs, repo),
        ]
    } else {
        vec![build_plan::Build {
            command,
            metadata_file: format!("{OUT}/metadata.json"),
            output: output(inputs, repo, inputs.tags.to_vec()),
            forge: forged(inputs),
        }]
    };
    BuildPlan {
        plain_http: inputs.registry_http,
        secrets_hash_env,
        non_root: non_root.then(|| NonRoot {
            plan: PLAN.to_owned(),
            out: NON_ROOT.to_owned(),
        }),
        save_plan: saved_plan(inputs, &resolved.plan),
        builds,
    }
}

/// `kfg build` of `dockerfile`, up to the secrets and the context.
fn kfg(inputs: &RunInputs<'_>, dockerfile: &str) -> Vec<String> {
    let mut command: Vec<String> = ["kfg", "build", "--standalone", "--progress", "plain"]
        .map(str::to_owned)
        .into();
    command.extend(["--file".to_owned(), dockerfile.to_owned()]);
    if inputs.build_run.spec.cache_policy == CachePolicy::Ignore {
        command.push("--no-cache".to_owned());
    }
    if inputs.registry_http {
        command.extend(["--insecure-registry".to_owned(), inputs.registry.to_owned()]);
    } else if inputs.registry_ca.is_some() {
        command.extend([
            "--registry-ca".to_owned(),
            format!("{}={FORGE_REGISTRY_CA}", inputs.registry),
        ]);
    }
    command
}

/// `buildctl … build` up to the frontend.
fn buildctl(inputs: &RunInputs<'_>) -> Vec<String> {
    let mut command = vec![
        "buildctl".to_owned(),
        "--addr".to_owned(),
        inputs.buildkit.addr().to_owned(),
    ];
    if inputs.buildkit.tls() {
        command.extend(["--tlsdir".to_owned(), BUILDKIT_TLS.to_owned()]);
    }
    command.extend([
        "build".to_owned(),
        "--progress".to_owned(),
        "rawjson".to_owned(),
    ]);
    if inputs.build_run.spec.cache_policy == CachePolicy::Ignore {
        command.push("--no-cache".to_owned());
    }
    command
}

/// The second build: the Railpack image, pushed by digest only, made to run as
/// [`IMAGE_UID`](zeabur_builder_core::railpack::IMAGE_UID) by the Dockerfile `zeabur-builder-job`
/// writes for [`NonRoot`], and pushed with the tags.
fn non_root_build(inputs: &RunInputs<'_>, repo: Option<&RepoKey>) -> build_plan::Build {
    let dir = NON_ROOT;
    let mut command = buildctl(inputs);
    command.extend([
        "--frontend".to_owned(),
        "dockerfile.v0".to_owned(),
        "--local".to_owned(),
        format!("context={dir}"),
        "--local".to_owned(),
        format!("dockerfile={dir}"),
        "--opt".to_owned(),
        format!(
            "context:app=docker-image://{}@{PREVIOUS_DIGEST}",
            inputs.image
        ),
    ]);
    build_plan::Build {
        command,
        metadata_file: format!("{OUT}/metadata.json"),
        output: output(inputs, repo, inputs.tags.to_vec()),
        forge: false,
    }
}

/// Where a builder with a planner saves the plan it wrote ([`zeabur_builder_core::plan`]):
/// `<image>:zeabur-plan-<Build uid>`. None for `dockerfile` and for a run that reused a plan.
fn saved_plan(inputs: &RunInputs<'_>, plan: &Plan<'_>) -> Option<Image> {
    match plan {
        Plan::None | Plan::Restore(_) => return None,
        Plan::Railpack(_) | Plan::Agent(_) => {}
    }
    let uid = inputs.build.metadata.uid.as_deref()?;
    Some(Image {
        repository: inputs.image.to_owned(),
        tag: plan::saved_tag(uid),
    })
}

/// `--frontend`, the plan's location and the frontend options. Returns the variables whose
/// values Railpack's cache depends on.
fn frontend_args(
    inputs: &RunInputs<'_>,
    frontend: &Frontend<'_>,
    buildctl: &mut Vec<String>,
) -> Vec<String> {
    let mut secrets_hash_env = Vec::new();
    match frontend {
        Frontend::Dockerfile {
            image: None,
            dir,
            filename,
        } => {
            buildctl.extend(["--frontend".to_owned(), "dockerfile.v0".to_owned()]);
            buildctl.extend(["--local".to_owned(), format!("dockerfile={dir}")]);
            buildctl.extend(["--opt".to_owned(), format!("filename={filename}")]);
        }
        Frontend::Dockerfile {
            image: Some(image),
            dir,
            filename,
        } => {
            buildctl.extend(["--frontend".to_owned(), "gateway.v0".to_owned()]);
            buildctl.extend(["--opt".to_owned(), format!("source={image}")]);
            buildctl.extend(["--local".to_owned(), format!("dockerfile={dir}")]);
            buildctl.extend(["--opt".to_owned(), format!("filename={filename}")]);
        }
        Frontend::Railpack { image } => {
            buildctl.extend(["--frontend".to_owned(), "gateway.v0".to_owned()]);
            buildctl.extend(["--opt".to_owned(), format!("source={image}")]);
            buildctl.extend(["--local".to_owned(), format!("dockerfile={NON_ROOT}")]);
            // Railpack reads build arguments only under `build-arg:`; the wrapper hashes the
            // secret values into `build-arg:secrets-hash` so a changed value invalidates the
            // cache without the value entering the cache key or image metadata.
            secrets_hash_env.extend(
                inputs
                    .build
                    .spec
                    .env
                    .iter()
                    .map(|var| format!("{SECRET_ENV_PREFIX}{}", var.name)),
            );
            buildctl.extend([
                "--opt".to_owned(),
                format!("build-arg:cache-key={}", cache_key(inputs)),
            ]);
        }
    }
    buildctl.extend(
        inputs
            .builder
            .frontend
            .opts
            .iter()
            .flat_map(|(key, value)| ["--opt".to_owned(), format!("{key}={value}")]),
    );
    secrets_hash_env
}

/// The image a build pushes, with `tags`; with none, it is pushed by digest only.
fn output(inputs: &RunInputs<'_>, repo: Option<&RepoKey>, tags: Vec<String>) -> Output {
    // The source annotation is the repository key: an `https` address for an SSH URL too.
    let mut annotations = std::collections::BTreeMap::from([(
        "org.opencontainers.image.revision".to_owned(),
        inputs.build_run.revision().unwrap_or_default().to_owned(),
    )]);
    if let Some(repo) = repo {
        annotations.insert(
            "org.opencontainers.image.source".to_owned(),
            format!("https://{repo}"),
        );
    }
    Output {
        repository: inputs.image.to_owned(),
        tags,
        annotations,
    }
}

/// Railpack's cache key: one per `Build`, so its cache mounts are shared by every run of the
/// `Build` and by nothing else.
fn cache_key(inputs: &RunInputs<'_>) -> String {
    let namespace = inputs
        .build
        .metadata
        .namespace
        .as_deref()
        .unwrap_or_default();
    let name = inputs.build.metadata.name.as_deref().unwrap_or_default();
    format!("{namespace}/{name}")
}

fn context_path(inputs: &RunInputs<'_>) -> String {
    match inputs
        .build
        .spec
        .source
        .context_dir
        .as_deref()
        .map(|d| d.trim_matches('/'))
    {
        None | Some("" | ".") => SRC.to_owned(),
        Some(dir) => format!("{SRC}/{dir}"),
    }
}

/// What a step that talks to buildkitd mounts.
const fn buildkit_mount(buildkit: Buildkit<'_>) -> Mount {
    match buildkit {
        Buildkit::Tls { .. } => Mount::BuildkitTls,
        Buildkit::Plain { .. } => Mount::BuildkitSocket,
    }
}

fn raw(words: &[&str]) -> Vec<Arg> {
    words.iter().map(|w| Arg::Raw((*w).to_owned())).collect()
}

fn raw_env(name: &str, value: &str) -> Env {
    Env {
        name: name.to_owned(),
        value: EnvValue::Raw(value.to_owned()),
    }
}

fn value_env(name: &str, value: &str) -> Env {
    Env {
        name: name.to_owned(),
        value: EnvValue::Value(value.to_owned()),
    }
}

/// A `Build.spec.env` variable under [`SECRET_ENV_PREFIX`].
fn secret_env(var: &BuildEnvVar) -> Env {
    let value = var.value_from.as_ref().map_or_else(
        || EnvValue::Value(var.value.clone().unwrap_or_default()),
        |from| EnvValue::Secret {
            name: from.secret_key_ref.name.clone(),
            key: from.secret_key_ref.key.clone(),
        },
    );
    Env {
        name: format!("{SECRET_ENV_PREFIX}{}", var.name),
        value,
    }
}
