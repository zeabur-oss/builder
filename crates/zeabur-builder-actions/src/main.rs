//! `zeabur-builder-actions`: runs a `Build` on a GitHub Actions runner with Docker, in three
//! stages that share a state directory.
//!
//! ```text
//! zeabur-builder-actions plan    --source <dir> [--manifest <file> | --mode auto|…] --job-image … --railpack-image …
//! zeabur-builder-actions build   --state <dir>
//! zeabur-builder-actions publish --state <dir> [--image <repository>] [--auth github|docker]
//! ```
//!
//! `plan` checks the `Build` ([`manifest`]), renders its steps with
//! [`zeabur_builder_jobspec::steps`], and runs the planner, if any. `build` runs the `build` step
//! against a loopback registry, so the image can be tested before anything is published. `publish`
//! copies it by digest to GHCR or another registry with its tags and checks each digest.
//!
//! The checkout is the source: the commit must be the event's, and the `fetch` step does not run.
//! Secrets come from the environment: `ZB_GITHUB_TOKEN`, `ZB_MODEL_KEY` and `ZB_BUILD_SECRETS`,
//! a JSON object of secret names to keys to values. The state directory holds no secret.

mod cache;
mod docker;
mod manifest;
mod proposal;

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;
use std::{fs, thread};

use clap::{Parser, Subcommand, ValueEnum};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use zeabur_builder_core::plan::{Info, Source};
use zeabur_builder_core::result::{BuildResult, Outcome, is_digest};
use zeabur_builder_jobspec::run;
use zeabur_builder_jobspec::steps::{self, Buildkit, Mount, RunInputs, Step, Steps};

use crate::docker::{Layout, Secrets, images};
use crate::manifest::{Event, Images, Mode, Model};

/// Where a build pushes before publication: a registry on the runner's loopback.
const STAGING: &str = "127.0.0.1:5000/app";
/// buildkitd's socket in the steps that talk to it.
const SOCKET: &str = "unix:///run/buildkit/buildkitd.sock";
/// The environment variables that carry secrets. The `docker` processes never inherit them.
const SECRET_VARS: [&str; 3] = ["ZB_GITHUB_TOKEN", "ZB_MODEL_KEY", "ZB_BUILD_SECRETS"];

#[derive(Debug, Parser)]
#[command(
    name = "zeabur-builder-actions",
    about = "Run a Zeabur Build on a GitHub Actions runner"
)]
struct Cli {
    #[command(subcommand)]
    stage: Stage,
}

#[derive(Debug, Subcommand)]
enum Stage {
    /// Check the Build and run its planner.
    Plan(PlanArgs),
    /// Build the image into the loopback registry.
    Build {
        /// The state directory `plan` printed.
        #[arg(long)]
        state: PathBuf,
    },
    /// Copy the image by digest to its registry with its tags.
    Publish(PublishArgs),
}

#[derive(Debug, clap::Args)]
struct PlanArgs {
    /// The checkout of the event's commit.
    #[arg(long, default_value = ".")]
    source: PathBuf,
    /// A Build manifest as JSON. The plan action converts the YAML in the checkout.
    #[arg(long)]
    manifest: Option<PathBuf>,
    /// Without a manifest: how to pick the builder.
    #[arg(long, value_enum, default_value_t = Mode::Auto)]
    mode: Mode,
    /// The release's `builder-job` image, by digest.
    #[arg(long)]
    job_image: String,
    /// The release's `builder-railpack` image, by digest.
    #[arg(long)]
    railpack_image: String,
    /// The release chart's `railpackFrontend`, as `repository:tag[@digest]`.
    #[arg(long)]
    railpack_frontend: String,
    /// The agent's provider.
    #[arg(long, default_value = "")]
    provider: String,
    /// The agent's model.
    #[arg(long, default_value = "")]
    model: String,
    /// Review the root Dockerfile instead of building: the agent trial-builds it and keeps it
    /// while it builds, else proposes a fix. With none, it proposes one. Nothing is published.
    #[arg(long, conflicts_with_all = ["manifest", "mode"])]
    review: bool,
    /// Run buildkitd on the state in `RUNNER_TEMP/zeabur-buildkit`, unpacked from
    /// `RUNNER_TEMP/zeabur-buildkit.tar` if the Actions cache restored one ([`cache`]).
    #[arg(long)]
    cache: bool,
}

#[derive(Debug, clap::Args)]
struct PublishArgs {
    /// The state directory `build` printed.
    #[arg(long)]
    state: PathBuf,
    /// The repository to publish to, without a tag. Default: the Build's.
    #[arg(long)]
    image: Option<String>,
    /// How to sign in to it.
    #[arg(long, value_enum)]
    auth: Option<Auth>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Auth {
    /// `github.token`, for GHCR.
    Github,
    /// The runner's Docker config, after `docker login`.
    Docker,
}

/// What one stage leaves for the next.
#[derive(Debug, Serialize, Deserialize)]
struct State {
    /// The commit.
    revision: String,
    /// The checkout.
    source: PathBuf,
    /// `dockerfile`, `railpack` or `agent`.
    builder: String,
    /// The repository the `Build` publishes to.
    image: String,
    /// The tags it publishes.
    tags: Vec<String>,
    /// The steps, pushing to [`STAGING`].
    steps: Steps,
    /// The release's job image, which also runs buildkitd.
    job_image: String,
    /// buildkitd's kept state, if any ([`cache`]).
    cache: Option<PathBuf>,
    /// Whether `build` packs that state for the Actions cache to save.
    save_cache: bool,
    /// Whether this is a review (`plan --review`), which proposes and never publishes.
    #[serde(default)]
    review: bool,
    /// After `build`: the loopback registry's container, its address and the image digest.
    built: Option<Built>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Built {
    registry: String,
    staging: String,
    digest: String,
}

/// An error, shown as the step's message.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Failure(String);

impl Failure {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

macro_rules! from_error {
    ($($t:ty),*) => {$(
        impl From<$t> for Failure {
            fn from(e: $t) -> Self {
                Self(e.to_string())
            }
        }
    )*};
}
from_error!(
    io::Error,
    serde_json::Error,
    manifest::ManifestError,
    docker::DockerError,
    zeabur_builder_jobspec::JobError,
    zeabur_builder_core::tag::TagError
);

fn main() -> ExitCode {
    let cli = Cli::parse();
    let outcome = match cli.stage {
        Stage::Plan(args) => plan(&args),
        Stage::Build { state } => build(&state),
        Stage::Publish(args) => publish(&args),
    };
    match outcome.and_then(|outputs| write_outputs(&outputs)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            drop(writeln!(io::stderr(), "::error::{e}"));
            ExitCode::FAILURE
        }
    }
}

fn var(name: &str) -> Result<String, Failure> {
    std::env::var(name).map_err(|_error| Failure::new(format!("{name} is not set")))
}

fn event() -> Result<Event, Failure> {
    let event = Event {
        repository: var("GITHUB_REPOSITORY")?,
        owner: var("GITHUB_REPOSITORY_OWNER")?,
        sha: var("GITHUB_SHA")?,
        git_ref: var("GITHUB_REF")?,
        default_branch: var("ZB_DEFAULT_BRANCH")?,
        run_id: var("GITHUB_RUN_ID")?,
        name: var("GITHUB_EVENT_NAME")?,
    };
    // A schedule runs on the default branch's latest commit, as a push to it does.
    if !["push", "workflow_dispatch", "schedule"].contains(&event.name.as_str()) {
        return Err(Failure::new(
            "run on a push, a schedule or a manual run, never on a pull request",
        ));
    }
    Ok(event)
}

/// Runs `docker` with `env` added, never the secret variables. Returns its trimmed stdout, or
/// streams it when `stream`.
fn docker(
    args: &[String],
    env: &[(String, String)],
    stdin: Option<&str>,
    stream: bool,
) -> Result<String, Failure> {
    let mut command = Command::new("docker");
    command.args(args).envs(env.iter().map(|(k, v)| (k, v)));
    for name in SECRET_VARS {
        command.env_remove(name);
    }
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        // A step's log goes to stderr, so it shows even where stdout carries the outputs.
        .stdout(if stream {
            Stdio::from(io::stderr().as_fd().try_clone_to_owned()?)
        } else {
            Stdio::piped()
        })
        .stderr(Stdio::inherit());
    let mut child = command.spawn()?;
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(input.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    // The arguments may name images and paths, never values. The error names only the action.
    let action = args.first().map_or("docker", String::as_str);
    if !output.status.success() {
        return Err(Failure::new(format!(
            "docker {action} failed ({})",
            output.status
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn strings(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

/// Checks that the checkout is the event's commit.
fn verify_checkout(source: &Path, sha: &str) -> Result<(), Failure> {
    let output = Command::new("git")
        .args(["-C"])
        .arg(source)
        .args(["rev-parse", "HEAD"])
        .output()?;
    if String::from_utf8_lossy(&output.stdout).trim() != sha {
        return Err(Failure::new("check out the event's commit"));
    }
    Ok(())
}

/// `path` resolved inside `root`, which is canonical.
fn inside(root: &Path, path: &Path) -> Result<PathBuf, Failure> {
    let resolved = root
        .join(path)
        .canonicalize()
        .map_err(|_error| Failure::new(format!("{} does not exist", path.display())))?;
    if !resolved.starts_with(root) {
        return Err(Failure::new(format!(
            "{} is outside the checkout",
            path.display()
        )));
    }
    Ok(resolved)
}

/// The runner's `uid:gid`, from a directory it created.
fn user(dir: &Path) -> Result<String, Failure> {
    let meta = fs::metadata(dir)?;
    Ok(format!("{}:{}", meta.uid(), meta.gid()))
}

fn layout(work: &Path, source: &Path, network: Option<String>) -> Result<Layout, Failure> {
    Ok(Layout {
        workspace: work.join("workspace"),
        source: source.to_owned(),
        termination: work.join("termination"),
        socket: work.join("socket"),
        registry_auth: work.join("auth"),
        build_plan: work.join("build-plan"),
        user: user(work)?,
        network,
    })
}

fn secrets() -> Result<Secrets, Failure> {
    let mut secrets: Secrets = match std::env::var("ZB_BUILD_SECRETS") {
        Ok(json) if !json.trim().is_empty() => serde_json::from_str(&json).map_err(|_error| {
            Failure::new("secrets-json must map secret names to keys to values")
        })?,
        _ => Secrets::new(),
    };
    if let Ok(key) = std::env::var("ZB_MODEL_KEY")
        && !key.is_empty()
    {
        let (name, field) = manifest::MODEL_SECRET;
        secrets
            .entry(name.to_owned())
            .or_default()
            .insert(field.to_owned(), key);
    }
    Ok(secrets)
}

fn run_step(step: &Step, layout: &Layout, secrets: &Secrets) -> Result<(), Failure> {
    let invocation = docker::invocation(step, layout, secrets)?;
    docker(&invocation.args, &invocation.env, None, true).map(drop)
}

/// Writes a Docker config that signs in to GHCR with `ZB_GITHUB_TOKEN`, or an empty one.
fn sign_in(dir: &Path) -> Result<(), Failure> {
    fs::create_dir_all(dir)?;
    match std::env::var("ZB_GITHUB_TOKEN") {
        Ok(token) if !token.is_empty() => {
            let actor = var("GITHUB_ACTOR")?;
            let args = vec![
                "--config".to_owned(),
                dir.display().to_string(),
                "login".to_owned(),
                manifest::GHCR.to_owned(),
                "-u".to_owned(),
                actor,
                "--password-stdin".to_owned(),
            ];
            docker(&args, &[], Some(&token), false).map(drop)
        }
        _ => Ok(fs::write(dir.join("config.json"), "{}")?),
    }
}

/// Runs `task` with buildkitd from `job_image` listening in `work/socket`, in `network` if given,
/// on the `kept` state if given.
fn with_daemon<T>(
    work: &Path,
    job_image: &str,
    network: Option<&str>,
    kept: Option<&Path>,
    task: impl FnOnce() -> Result<T, Failure>,
) -> Result<T, Failure> {
    let meta = fs::metadata(work)?;
    let mut args = strings(&["run", "-d", "--privileged"]);
    let config = work.join("buildkitd.toml");
    let loopback = network.map(|_| "127.0.0.1:5000");
    fs::write(&config, cache::buildkitd_toml(loopback, kept.is_some()))?;
    args.extend([
        "-v".to_owned(),
        format!("{}:/etc/buildkit/buildkitd.toml:ro", config.display()),
    ]);
    if let Some(network) = network {
        args.extend(["--network".to_owned(), network.to_owned()]);
    }
    if let Some(kept) = kept {
        args.extend([
            "-v".to_owned(),
            format!("{}:/var/lib/buildkit", kept.display()),
        ]);
    }
    args.extend([
        "-v".to_owned(),
        format!("{}:/run/buildkit", work.join("socket").display()),
        // BuildKit's image with its entrypoint, so buildkitd is the one `buildctl` speaks to.
        job_image.to_owned(),
        "--group".to_owned(),
        meta.gid().to_string(),
    ]);
    let id = docker(&args, &[], None, false)?;
    let ready = (0..30).any(|_| {
        let probe = strings(&["exec", &id, "buildctl", "debug", "workers"]);
        let up = docker(&probe, &[], None, false).is_ok();
        if !up {
            thread::sleep(Duration::from_secs(1));
        }
        up
    });
    let outcome = if ready {
        task()
    } else {
        Err(Failure::new("buildkitd did not start"))
    };
    // A clean stop, so a kept state is consistent when it is packed.
    drop(docker(
        &strings(&["stop", "-t", "30", &id]),
        &[],
        None,
        false,
    ));
    drop(docker(&strings(&["rm", "-f", &id]), &[], None, false));
    outcome
}

fn save(work: &Path, state: &State) -> Result<(), Failure> {
    let temp = work.join("state.tmp");
    fs::write(&temp, serde_json::to_vec(state)?)?;
    Ok(fs::rename(temp, work.join("state.json"))?)
}

fn load(work: &Path) -> Result<(PathBuf, State), Failure> {
    let work = work.canonicalize()?;
    let temp = PathBuf::from(var("RUNNER_TEMP")?).canonicalize()?;
    let name = work
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if work.parent() != Some(temp.as_path()) || !name.starts_with("zeabur-") {
        return Err(Failure::new("pass the state output of plan"));
    }
    let state: State = serde_json::from_slice(&fs::read(work.join("state.json"))?)?;
    if state.revision != var("GITHUB_SHA")? {
        return Err(Failure::new("the state belongs to another commit"));
    }
    Ok((work, state))
}

/// A new state directory under `RUNNER_TEMP`.
fn work_dir(run_id: &str) -> Result<PathBuf, Failure> {
    let temp = PathBuf::from(var("RUNNER_TEMP")?).canonicalize()?;
    for attempt in 0..100 {
        let dir = temp.join(format!("zeabur-{run_id}-{attempt}"));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(Failure::new("cannot create a state directory"))
}

type Outputs = Vec<(&'static str, String)>;

fn plan(args: &PlanArgs) -> Result<Outputs, Failure> {
    let event = event()?;
    let source = args.source.canonicalize()?;
    verify_checkout(&source, &event.sha)?;
    let review = args.review;
    let mut build = if let Some(path) = &args.manifest {
        manifest::parse(&fs::read_to_string(path)?)?
    } else if review {
        // The agent trial-builds the root Dockerfile itself.
        manifest::default_build(&event, "agent")
    } else {
        let has_dockerfile = source.join("Dockerfile").is_file();
        manifest::default_build(&event, manifest::builder_ref(args.mode, has_dockerfile))
    };
    let image = manifest::check(&mut build, &event)?;
    // The Dockerfile is relative to the context, as the build step reads it.
    let context = build
        .spec
        .source
        .context_dir
        .as_deref()
        .map_or_else(|| Ok(source.clone()), |dir| inside(&source, Path::new(dir)))?;
    if let Some(dockerfile) = &build.spec.source.dockerfile {
        inside(&source, &context.join(dockerfile))?;
    }
    let images = Images {
        job: args.job_image.clone(),
        railpack: args.railpack_image.clone(),
        railpack_frontend: args.railpack_frontend.clone(),
    };
    let model = (!args.provider.is_empty() && !args.model.is_empty()).then(|| Model {
        provider: args.provider.clone(),
        model: args.model.clone(),
    });
    let builder = manifest::builder(&build.spec.builder_ref, &images, model.as_ref())?;
    let run = manifest::build_run(&build, &event, Timestamp::now());
    let tags = run::tags(&build, &run)?;
    let steps = steps::steps(&RunInputs {
        build_run: &run,
        build: &build,
        builder: &builder,
        image: STAGING,
        registry: manifest::GHCR,
        registry_ca: None,
        registry_http: true,
        forge: false,
        tags: &tags,
        buildkit: Buildkit::Plain { addr: SOCKET },
        job_image: &images.job,
        git_credentials: false,
        saved_plan: None,
        review,
    })?;

    let work = work_dir(&event.run_id)?;
    let kept = if args.cache {
        Some(restore_cache()?)
    } else {
        None
    };
    prepare(&work)?;
    if let Some(step) = &steps.plan {
        let layout = layout(&work, &source, None)?;
        let secrets = secrets()?;
        if step.mounts.contains(&Mount::BuildkitSocket) {
            with_daemon(&work, &images.job, None, kept.as_deref(), || {
                run_step(step, &layout, &secrets)
            })
            .map_err(|e| agent_stopped(&work).unwrap_or(e))?;
        } else {
            run_step(step, &layout, &secrets)?;
        }
    }
    let builder_ref = build.spec.builder_ref.clone();
    let save_cache = kept.is_some() && cache::saves(&event);
    let packed = kept.clone().filter(|_| review && save_cache);
    save(
        &work,
        &State {
            revision: event.sha,
            source,
            builder: builder_ref.clone(),
            image,
            tags,
            steps,
            job_image: images.job,
            save_cache,
            review,
            cache: kept,
            built: None,
        },
    )?;
    let mut outputs = vec![("state", work.display().to_string())];
    outputs.extend(agent_outputs(&work, &builder_ref, review)?);
    // A review builds nothing after plan, so plan packs the state its trial builds left.
    if let Some(kept) = packed {
        outputs.push(("cache", pack_cache(&kept)?.display().to_string()));
    }
    outputs.push(("builder", builder_ref));
    Ok(outputs)
}

/// Creates the directories the steps mount in `work`, and an empty termination log.
fn prepare(work: &Path) -> Result<(), Failure> {
    for dir in [
        "workspace/plan",
        "workspace/out",
        "workspace/src",
        "socket",
        "build-plan",
    ] {
        fs::create_dir_all(work.join(dir))?;
    }
    Ok(fs::write(work.join("termination"), "")?)
}

/// For an agent run, the proposal's `dockerfile`. For a review, also `review`: `passed` when the
/// repository's Dockerfile still builds, else `proposed`.
fn agent_outputs(work: &Path, builder_ref: &str, review: bool) -> Result<Outputs, Failure> {
    if review && plan_source(work)? == Some(Source::Repository) {
        summarize(proposal::STILL_BUILDS)?;
        return Ok(vec![("review", "passed".to_owned())]);
    }
    if builder_ref != "agent" {
        return Ok(Vec::new());
    }
    let dockerfile = propose(work, review)?;
    let mut outputs = vec![("dockerfile", dockerfile.display().to_string())];
    if review {
        outputs.push(("review", "proposed".to_owned()));
    }
    Ok(outputs)
}

/// The agent's plan file `name`, if the agent's container left a regular file there. A link must
/// not make us read elsewhere.
fn plan_file(work: &Path, name: &str) -> Result<Option<String>, Failure> {
    let path = work.join("workspace/plan").join(name);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => Ok(Some(fs::read_to_string(path)?)),
        Ok(_) => Err(Failure::new(format!("the agent's {name} is not a file"))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Why the agent stopped without a Dockerfile, from its `info.json`, if it says.
fn agent_stopped(work: &Path) -> Option<Failure> {
    let info = Info::decode(plan_file(work, "info.json").ok()??.trim()).ok()?;
    let reason = info.reason?;
    let detail = info.detail.unwrap_or_default();
    Some(Failure::new(format!(
        "the agent stopped ({reason:?}): {detail}"
    )))
}

/// Where the agent's Dockerfile came from, from its `info.json`.
fn plan_source(work: &Path) -> Result<Option<Source>, Failure> {
    let info = plan_file(work, "info.json")?.unwrap_or_default();
    Info::decode(info.trim())
        .map(|info| info.source)
        .map_err(|e| Failure::new(format!("cannot read the agent's info.json: {e}")))
}

/// Appends `text` to the job summary, when there is one.
fn summarize(text: &str) -> Result<(), Failure> {
    if let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") {
        let mut file = fs::OpenOptions::new().append(true).open(path)?;
        file.write_all(text.as_bytes())?;
    }
    Ok(())
}

/// Copies the agent's Dockerfile, and its ignore rules if any, out of the plan into
/// `work/proposal`, and shows them in the job summary, as a proposal under review or as what
/// this run publishes. Returns the Dockerfile's path.
fn propose(work: &Path, review: bool) -> Result<PathBuf, Failure> {
    let out = work.join("proposal");
    fs::create_dir_all(&out)?;
    let mut files = Vec::new();
    for name in proposal::FILES {
        if let Some(content) = plan_file(work, name)? {
            fs::write(out.join(name), &content)?;
            files.push((name, content));
        }
    }
    if files.first().is_none_or(|(name, _)| *name != "Dockerfile") {
        return Err(Failure::new("the agent wrote no Dockerfile"));
    }
    let intro = if review {
        proposal::PROPOSED
    } else {
        proposal::UNREVIEWED
    };
    summarize(&proposal::summary(intro, &files))?;
    Ok(out.join("Dockerfile"))
}

fn build(state_dir: &Path) -> Result<Outputs, Failure> {
    let (work, mut state) = load(state_dir)?;
    if state.built.is_some() {
        return Err(Failure::new("this state was already built: run plan again"));
    }
    verify_checkout(&state.source, &state.revision)?;
    fs::write(
        work.join("build-plan/plan.json"),
        serde_json::to_vec(&state.steps.build_plan)?,
    )?;
    let registry = docker(
        &strings(&[
            "run",
            "-d",
            "--rm",
            "-p",
            "127.0.0.1::5000",
            images::REGISTRY,
        ]),
        &[],
        None,
        false,
    )?;
    let outcome = (|| {
        if let Some(path) = std::env::var_os("GITHUB_STATE") {
            let mut file = fs::OpenOptions::new().append(true).open(path)?;
            writeln!(file, "registry={registry}")?;
        }
        let address = docker(&strings(&["port", &registry, "5000/tcp"]), &[], None, false)?;
        let loopback = address
            .strip_prefix("127.0.0.1:")
            .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
        if !loopback {
            return Err(Failure::new("the registry must listen only on loopback"));
        }
        let network = format!("container:{registry}");
        let layout = layout(&work, &state.source, Some(network.clone()))?;
        // Private base images on GHCR are pulled with the workflow token.
        sign_in(&layout.registry_auth)?;
        let secrets = secrets()?;
        let kept = state.cache.as_deref();
        let built = with_daemon(&work, &state.job_image, Some(&network), kept, || {
            run_step(&state.steps.build, &layout, &secrets)
        });
        drop(fs::remove_dir_all(&layout.registry_auth));
        built?;
        let result = BuildResult::decode(&fs::read_to_string(work.join("termination"))?)
            .map_err(|e| Failure::new(format!("cannot read the build result: {e}")))?;
        let digest = result
            .digest
            .filter(|d| result.result == Outcome::Succeeded && is_digest(d))
            .ok_or_else(|| Failure::new("the build failed"))?;
        let built = Built {
            registry: registry.clone(),
            staging: format!("{address}/app"),
            digest,
        };
        let outputs = vec![
            ("state", work.display().to_string()),
            ("image", format!("{}@{}", built.staging, built.digest)),
            ("digest", built.digest.clone()),
        ];
        let mut outputs = outputs;
        if let (true, Some(kept)) = (state.save_cache, &state.cache) {
            outputs.push(("cache", pack_cache(kept)?.display().to_string()));
        }
        state.built = Some(built);
        save(&work, &state)?;
        Ok(outputs)
    })();
    if outcome.is_err() {
        drop(docker(&strings(&["rm", "-f", &registry]), &[], None, false));
    }
    outcome
}

/// Creates `RUNNER_TEMP/zeabur-buildkit` and, if the Actions cache restored the archive and the
/// directory is empty, unpacks it there as root, then removes the archive. Returns the directory.
fn restore_cache() -> Result<PathBuf, Failure> {
    let temp = PathBuf::from(var("RUNNER_TEMP")?).canonicalize()?;
    let dir = temp.join(cache::STATE_DIR);
    fs::create_dir_all(&dir)?;
    let archive = temp.join(cache::ARCHIVE);
    if archive.is_file() && fs::read_dir(&dir)?.next().is_none() {
        tar(
            &[
                format!("{}:/state", dir.display()),
                format!("{}:/archive.tar:ro", archive.display()),
            ],
            &["--same-owner", "-p", "-C", "/state", "-xf", "/archive.tar"],
        )?;
    }
    if archive.is_file() {
        fs::remove_file(&archive)?;
    }
    Ok(dir)
}

/// Packs buildkitd's stopped state into `RUNNER_TEMP/zeabur-buildkit.tar` as root, for the
/// Actions cache to save. Returns the archive.
fn pack_cache(kept: &Path) -> Result<PathBuf, Failure> {
    let temp = kept
        .parent()
        .ok_or_else(|| Failure::new("the kept state has no parent directory"))?;
    let out = format!("/out/{}", cache::ARCHIVE);
    tar(
        &[
            format!("{}:/state:ro", kept.display()),
            format!("{}:/out", temp.display()),
        ],
        &["-C", "/state", "-cf", &out, "."],
    )?;
    Ok(temp.join(cache::ARCHIVE))
}

/// Runs GNU tar as root, offline, with `volumes` and [`cache::TAR_OPTIONS`] before `args`.
fn tar(volumes: &[String], args: &[&str]) -> Result<(), Failure> {
    let mut command = strings(&["run", "--rm", "--network", "none"]);
    for volume in volumes {
        command.extend(["-v".to_owned(), volume.clone()]);
    }
    command.extend(strings(&["--entrypoint", "tar", images::TAR]));
    command.extend(strings(&cache::TAR_OPTIONS));
    command.extend(strings(args));
    docker(&command, &[], None, false).map(drop)
}

/// The registry host of `repository`, which has no tag or digest.
fn registry_host(repository: &str) -> Option<&str> {
    let (host, path) = repository.split_once('/')?;
    let host_ok = (host.contains('.') || host.contains(':') || host == "localhost")
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-:".contains(&b));
    let path_ok = !path.is_empty()
        && path
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._/-".contains(&b))
        && !path.starts_with(['.', '_', '/', '-'])
        && !path.ends_with(['.', '_', '/', '-']);
    (host_ok && path_ok).then_some(host)
}

fn publish(args: &PublishArgs) -> Result<Outputs, Failure> {
    let (work, state) = load(&args.state)?;
    if state.review {
        return Err(Failure::new(proposal::NOT_PUBLISHED));
    }
    let Some(built) = &state.built else {
        return Err(Failure::new("run build first"));
    };
    let outcome = publish_image(args, &work, &state, built);
    drop(fs::remove_dir_all(work.join("publish-auth")));
    drop(docker(
        &strings(&["rm", "-f", &built.registry]),
        &[],
        None,
        false,
    ));
    outcome
}

fn publish_image(
    args: &PublishArgs,
    work: &Path,
    state: &State,
    built: &Built,
) -> Result<Outputs, Failure> {
    let target = args.image.clone().unwrap_or_else(|| state.image.clone());
    let host = registry_host(&target)
        .ok_or_else(|| Failure::new("expected a registry host and repository, without a tag"))?;
    let method = args.auth.unwrap_or(if host == manifest::GHCR {
        Auth::Github
    } else {
        Auth::Docker
    });
    let signed_in = work.join("publish-auth");
    let auth = match method {
        Auth::Github => {
            if host != manifest::GHCR {
                return Err(Failure::new("github.token publishes only to ghcr.io"));
            }
            sign_in(&signed_in)?;
            signed_in
        }
        Auth::Docker => std::env::var("DOCKER_CONFIG").map_or_else(
            |_| PathBuf::from(var("HOME").unwrap_or_default()).join(".docker"),
            PathBuf::from,
        ),
    };
    let user = user(work)?;
    let crane = |words: &[&str]| -> Vec<String> {
        let mut args = strings(&["run", "--rm", "--network", "host", "--user", &user]);
        args.extend(strings(&[
            "-e",
            "HOME=/tmp",
            "-e",
            "DOCKER_CONFIG=/auth",
            "-v",
        ]));
        args.push(format!("{}:/auth:ro", auth.display()));
        args.push(images::CRANE.to_owned());
        args.extend(strings(words));
        args
    };
    let source = format!("{}@{}", built.staging, built.digest);
    for tag in &state.tags {
        let reference = format!("{target}:{tag}");
        docker(&crane(&["copy", &source, &reference]), &[], None, true)?;
        let digest = docker(&crane(&["digest", &reference]), &[], None, false)?;
        if digest != built.digest {
            return Err(Failure::new(format!(
                "the registry changed the digest of {reference}"
            )));
        }
    }
    let mut outputs = vec![
        ("image", format!("{target}@{}", built.digest)),
        ("digest", built.digest.clone()),
    ];
    // The template's tag, never `latest` or another extra tag.
    if let Some(tag) = state.tags.first() {
        outputs.push(("tag", format!("{target}:{tag}")));
    }
    Ok(outputs)
}

/// Appends the outputs to `GITHUB_OUTPUT`, or prints them outside Actions.
fn write_outputs(outputs: &Outputs) -> Result<(), Failure> {
    let mut text = String::new();
    for (key, value) in outputs {
        if value.contains(['\n', '\r']) {
            return Err(Failure::new("an output holds a line break"));
        }
        writeln!(text, "{key}={value}").unwrap_or_default();
    }
    match std::env::var("GITHUB_OUTPUT") {
        Ok(path) => {
            let mut file = fs::OpenOptions::new().append(true).open(path)?;
            Ok(file.write_all(text.as_bytes())?)
        }
        Err(_) => Ok(io::stdout().write_all(text.as_bytes())?),
    }
}

#[cfg(test)]
mod tests;
