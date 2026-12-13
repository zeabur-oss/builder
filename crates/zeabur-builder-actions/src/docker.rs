//! A [`Step`] as a `docker run` on the runner: the kubelet's part of the Pod, without
//! Kubernetes.
//!
//! Values never reach the command line. Every variable is passed by name (`-e NAME`) with its
//! value in the environment of the `docker` process, and an [`Arg::Env`] is expanded by a shell
//! in the container ([`wrap`]), so a value is in neither `ps` nor `docker inspect`'s arguments.
//! The container runs as the runner's user, without capabilities, on a read-only root file
//! system with `/tmp` in memory, as the Pod does.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use zeabur_builder_jobspec::steps::{Arg, EnvValue, Mount, Step, StepResult, WORKSPACE};

/// The pinned images the runner starts besides the release's. buildkitd is not one of them: it
/// runs from the release's job image, which is BuildKit's image (`images/job/Containerfile`).
///
/// Renovate updates these pins (`renovate.json`).
pub(crate) mod images {
    /// The loopback registry a build pushes to before publication.
    pub(crate) const REGISTRY: &str = "docker.io/library/registry:3@sha256:478f5cb50b0be69cec368703677c25cfc92f69b47dc35ad0d79f797f461f00d2";
    /// Copies an image between registries by digest.
    pub(crate) const CRANE: &str = "gcr.io/go-containerregistry/crane:v0.22.1@sha256:1f968817b95790bed063f71175aa6b8ff879fa17064020415f3e18bb6e6a36e1";
    /// GNU tar, which packs and unpacks buildkitd's kept state with its extended attributes
    /// (`security.capability` among them). The job image's `BusyBox` tar drops them.
    pub(crate) const TAR: &str = "docker.io/library/debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0";
}

/// Secret values by secret name and key, as `Build.spec.env[].valueFrom` names them.
pub(crate) type Secrets = BTreeMap<String, BTreeMap<String, String>>;

/// Where a step's mounts are on the runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Layout {
    /// `/workspace`, with `plan` and `out` in it.
    pub(crate) workspace: PathBuf,
    /// The checkout, mounted read-only at `/workspace/src`.
    pub(crate) source: PathBuf,
    /// The file mounted at `/dev/termination-log`.
    pub(crate) termination: PathBuf,
    /// The directory of buildkitd's socket.
    pub(crate) socket: PathBuf,
    /// A Docker config directory with the registry credentials.
    pub(crate) registry_auth: PathBuf,
    /// The directory holding `plan.json`.
    pub(crate) build_plan: PathBuf,
    /// `uid:gid` to run as.
    pub(crate) user: String,
    /// `container:<id>` to share a network namespace, such as the loopback registry's.
    pub(crate) network: Option<String>,
}

/// A `docker` command and the environment it reads the variables from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Invocation {
    /// The arguments after `docker`.
    pub(crate) args: Vec<String>,
    /// Variables the container receives by name.
    pub(crate) env: Vec<(String, String)>,
}

/// Why a step cannot run on the runner.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum DockerError {
    #[error("no value for secret {name} key {key}: pass it in secrets-json")]
    Secret { name: String, key: String },
    #[error("a step reads {0:?}, which a runner does not provide")]
    Mount(Mount),
    #[error("variable `{0}` is not a shell name")]
    Variable(String),
}

/// The step as `docker run`.
///
/// # Errors
///
/// When a secret it reads is missing or it needs a Kubernetes-only mount.
pub(crate) fn invocation(
    step: &Step,
    layout: &Layout,
    secrets: &Secrets,
) -> Result<Invocation, DockerError> {
    let mut env = Vec::with_capacity(step.env.len());
    for var in &step.env {
        let value = match &var.value {
            EnvValue::Raw(value) | EnvValue::Value(value) => value.clone(),
            EnvValue::Secret { name, key } => secrets
                .get(name)
                .and_then(|keys| keys.get(key))
                .cloned()
                .ok_or_else(|| DockerError::Secret {
                    name: name.clone(),
                    key: key.clone(),
                })?,
        };
        env.push((var.name.clone(), value));
    }
    let mut args = vec![
        "run".to_owned(),
        "--rm".to_owned(),
        "--user".to_owned(),
        layout.user.clone(),
        "--read-only".to_owned(),
        // Docker mounts a tmpfs `noexec` by default. Railpack runs the mise it downloads there, as
        // it can in the Pod's `emptyDir`.
        "--tmpfs".to_owned(),
        "/tmp:exec".to_owned(),
        "--cap-drop".to_owned(),
        "ALL".to_owned(),
        "--security-opt".to_owned(),
        "no-new-privileges".to_owned(),
    ];
    if let Some(network) = &layout.network {
        args.extend(["--network".to_owned(), network.clone()]);
    }
    for (name, _) in &env {
        args.extend(["-e".to_owned(), name.clone()]);
    }
    let volume = |host: &Path, path: &str, mode: &str| format!("{}:{path}{mode}", host.display());
    args.extend([
        "-v".to_owned(),
        volume(&layout.workspace, WORKSPACE, ""),
        "-v".to_owned(),
        volume(&layout.source, &format!("{WORKSPACE}/src"), ":ro"),
    ]);
    if step.result == StepResult::File {
        args.extend([
            "-v".to_owned(),
            volume(&layout.termination, "/dev/termination-log", ""),
        ]);
    }
    for mount in &step.mounts {
        let host = match mount {
            Mount::RegistryAuth => &layout.registry_auth,
            Mount::BuildPlan => &layout.build_plan,
            Mount::BuildkitSocket => &layout.socket,
            Mount::GitCredentials | Mount::BuildkitTls | Mount::ModelToken => {
                return Err(DockerError::Mount(*mount));
            }
        };
        let mode = if *mount == Mount::BuildkitSocket {
            ""
        } else {
            ":ro"
        };
        args.extend(["-v".to_owned(), volume(host, mount.path(), mode)]);
    }
    let words: Vec<&Arg> = step.command.iter().chain(&step.args).collect();
    let words = if words.iter().any(|w| matches!(w, Arg::Env { .. })) {
        wrap(&words)?
    } else {
        words.iter().map(|w| text(w).to_owned()).collect()
    };
    let Some((entrypoint, rest)) = words.split_first() else {
        return Ok(Invocation { args, env });
    };
    args.extend([
        "--entrypoint".to_owned(),
        entrypoint.clone(),
        step.image.clone(),
    ]);
    args.extend(rest.iter().cloned());
    Ok(Invocation { args, env })
}

/// The text of an argument: itself, or an [`Arg::Env`]'s prefix.
fn text(arg: &Arg) -> &str {
    match arg {
        Arg::Raw(text) | Arg::Value(text) => text,
        Arg::Env { prefix, .. } => prefix,
    }
}

/// `sh -c` that rebuilds the arguments and runs them: argument `i` is the positional parameter
/// `${i}`, followed by `${VAR}` for an [`Arg::Env`]. Only variable names, checked to be shell
/// names, enter the script.
fn wrap(words: &[&Arg]) -> Result<Vec<String>, DockerError> {
    let mut script = String::from("set --");
    for (i, word) in words.iter().enumerate() {
        let position = i + 1;
        write!(script, " \"${{{position}}}").unwrap_or_default();
        if let Arg::Env { var, .. } = word {
            let shell_name = var
                .chars()
                .next()
                .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
                && var.chars().all(|c| c == '_' || c.is_ascii_alphanumeric());
            if !shell_name {
                return Err(DockerError::Variable(var.clone()));
            }
            write!(script, "${{{var}}}").unwrap_or_default();
        }
        script.push('"');
    }
    script.push_str("\nexec \"$@\"\n");
    let mut wrapped = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        script,
        "zeabur".to_owned(),
    ];
    wrapped.extend(words.iter().map(|w| text(w).to_owned()));
    Ok(wrapped)
}

#[cfg(test)]
mod tests;
