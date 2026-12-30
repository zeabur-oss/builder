//! The reconcilers' decisions, as functions of what they observed: no I/O and no clock (the time
//! is an argument), so every transition is tested without a cluster.

use std::collections::BTreeMap;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{ContainerStatus, Event, Pod, Secret};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use serde::Serialize;
use zeabur_builder_api::build::{
    Build, BuildSpec, BuildStatus, Concurrency, ConditionReason, SavedPlan,
};
use zeabur_builder_api::build_run::{
    self as run_api, BuildRun, BuildRunStatus, CachePolicy, CacheStats, DockerfileSource, Phase,
    PlanReport, PlanSource, PlanStop, Reason, StepState, Trigger, creation_order, sequence,
};
use zeabur_builder_api::cluster_builder::{ClusterBuilderSpec, ModelAuth, Planner};
use zeabur_builder_api::common::{Condition, ConditionStatus, ConditionType, SecretKeyRef};
use zeabur_builder_api::{annotations, labels};
use zeabur_builder_core::plan::{self, Info};
use zeabur_builder_core::refusal::Refusal;
use zeabur_builder_core::result::{self, BuildResult, FailureReason, Outcome, Step};
use zeabur_builder_jobspec::JobMemory;
use zeabur_builder_jobspec::buildkitd::Resources;
pub(crate) use zeabur_builder_jobspec::run::{short_ref, tags};

use crate::write::MANAGER;

/// Selects the `BuildRun`s that are not finished, by the selectable field `status.phase`.
pub(crate) const UNFINISHED: &str =
    "status.phase!=Succeeded,status.phase!=Failed,status.phase!=Cancelled";
/// Polling interval for plain Git when the `Build` sets none.
pub(crate) const DEFAULT_POLL: Duration = Duration::from_mins(1);
/// Polling interval for a GitHub App source whose push events reach the controller: only a safety
/// net, since GitHub does not deliver a failed webhook again.
pub(crate) const APP_POLL: Duration = Duration::from_mins(10);
/// The shortest time between two polls, whether `pollInterval` or a webhook asks for them, so
/// neither a small interval nor a flood of deliveries, genuine or replayed, turns into a flood of
/// requests to the Git server.
pub(crate) const MIN_POLL: Duration = Duration::from_secs(5);

/// The polling interval of a `Build`: its own, [`MIN_POLL`] at the least, or the default.
pub(crate) fn poll_interval(build: &Build, receiving: bool) -> Duration {
    let own = build.spec.triggers.poll_interval.as_deref();
    match own.and_then(parse_duration) {
        Some(interval) => interval.max(MIN_POLL),
        None if receiving && build.spec.source.github_app().is_some() => APP_POLL,
        None => DEFAULT_POLL,
    }
}

/// Whether a webhook asks a `Build` to resolve its ref.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wake {
    /// No delivery since the last answer.
    Idle,
    /// Ask the Git server now.
    Now,
    /// Ask once this has passed, [`MIN_POLL`] after the last answer.
    After(Duration),
}

/// Reads the wake from status alone: a `lastWebhookAt` later than `lastResolvedAt` is pending.
///
/// The receiver writes `lastWebhookAt`, and the reconcile that resolves writes
/// `lastResolvedAt`, so nothing lives in one process's memory. A delivery that arrives while the
/// ref is being resolved is stamped later than the reconcile's time and stays pending. A failed
/// resolve leaves it pending, retried by later reconciles.
pub(crate) fn wake(status: Option<&BuildStatus>, now: Timestamp) -> Wake {
    let Some(status) = status else {
        return Wake::Idle;
    };
    let Some(hook) = status.last_webhook_at else {
        return Wake::Idle;
    };
    let Some(last) = status.last_resolved_at else {
        return Wake::Now;
    };
    if last >= hook {
        return Wake::Idle;
    }
    let age = now.duration_since(last);
    match SignedDuration::try_from(MIN_POLL) {
        Ok(gap) if age < gap => Wake::After((gap - age).unsigned_abs()),
        _ => Wake::Now,
    }
}

/// The longest wait between two asks of a ref that does not resolve.
pub(crate) const MAX_BACKOFF: Duration = APP_POLL;

/// Time left to the next poll. A failed lookup backs off up to [`MAX_BACKOFF`].
pub(crate) fn next_poll(status: &BuildStatus, interval: Duration, now: Timestamp) -> Duration {
    if let Some(failing) = status
        .conditions
        .iter()
        .find(|c| c.kind == ConditionType::SourceReady && c.status == ConditionStatus::False)
    {
        let age = now
            .duration_since(failing.last_transition_time)
            .unsigned_abs();
        return interval.max(age.min(MAX_BACKOFF));
    }
    status.last_resolved_at.map_or(interval, |last| {
        interval.saturating_sub(now.duration_since(last).unsigned_abs())
    })
}

/// Whether the registry refuses, at `now`, every token that expires by `until`, even with its
/// clock [`crate::registry::CLOCK_SKEW`] behind the controller's.
pub(crate) fn tokens_expired(until: Timestamp, now: Timestamp) -> bool {
    until
        .checked_add(crate::registry::CLOCK_SKEW)
        .is_ok_and(|t| t < now)
}

/// Finished `BuildRun`s kept when the `Build` sets no limit.
pub(crate) const DEFAULT_HISTORY: usize = 10;

/// Reads a duration such as `90s`, `1m30s` or `1.5h` in jiff's friendly format; a negative one is
/// refused.
pub(crate) fn parse_duration(text: &str) -> Option<Duration> {
    Duration::try_from(text.parse::<SignedDuration>().ok()?).ok()
}

/// Whether a phase is final.
pub(crate) const fn is_finished(phase: Option<Phase>) -> bool {
    matches!(
        phase,
        Some(Phase::Succeeded | Phase::Failed | Phase::Cancelled)
    )
}

/// Time until the controller can delete the Job. Only a saved outcome releases it.
pub(crate) fn job_cleanup_after(
    status: &BuildRunStatus,
    ttl: Duration,
    now: Timestamp,
) -> Option<Duration> {
    if !is_finished(status.phase) {
        return None;
    }
    match (status.phase, status.completion_time) {
        (Some(Phase::Cancelled), _) | (_, None) => Some(Duration::ZERO),
        (_, Some(end)) => {
            let due = end.checked_add(ttl).unwrap_or(Timestamp::MAX);
            Some(Duration::try_from(due.duration_since(now)).unwrap_or_default())
        }
    }
}

/// A run made by hand can have no Build owner. An owned run follows its Build's UID.
pub(crate) fn belongs_to(run: &BuildRun, build: &Build) -> bool {
    run.spec.build_ref == build.metadata.name.as_deref().unwrap_or_default()
        && run
            .metadata
            .owner_references
            .iter()
            .flatten()
            .filter(|o| o.controller == Some(true) && o.kind == "Build")
            .all(|o| Some(&o.uid) == build.metadata.uid.as_ref())
}

/// Whether `run` is the controller of `job`: a Job of the same name that an earlier run of that
/// name left is not.
pub(crate) fn controls(run: &BuildRun, job: &Job) -> bool {
    job.metadata
        .owner_references
        .iter()
        .flatten()
        .any(|o| o.controller == Some(true) && Some(&o.uid) == run.metadata.uid.as_ref())
}

/// The status to build on once a run's Job exists: as it is when it names the Job, else with the
/// Job adopted. The Job is the run's own, so the run that created it and stopped before recording
/// it is the one that finds it.
pub(crate) fn recorded(status: BuildRunStatus, job: &Job) -> BuildRunStatus {
    if status.job_ref.is_some() {
        return status;
    }
    BuildRunStatus {
        job_ref: job.metadata.name.clone(),
        start_time: job.metadata.creation_timestamp.as_ref().map(|t| t.0),
        ..status
    }
}

fn phase(run: &BuildRun) -> Option<Phase> {
    run.status.as_ref().and_then(|s| s.phase)
}

/// The `BuilderReady` condition: whether the `ClusterBuilder` `name` exists.
pub(crate) fn builder_ready(found: bool, name: &str) -> (ConditionStatus, ConditionReason, String) {
    if found {
        (ConditionStatus::True, ConditionReason::Found, String::new())
    } else {
        (
            ConditionStatus::False,
            ConditionReason::BuilderNotFound,
            format!("no ClusterBuilder `{name}`"),
        )
    }
}

/// The archive uploaded last: the one of a run the `Build` status does not have yet, else the one
/// it has.
pub(crate) fn uploaded_archive(status: Option<&BuildStatus>, runs: &[BuildRun]) -> Option<String> {
    unrecorded(status, runs)
        .and_then(BuildRun::revision)
        .or_else(|| status.and_then(|s| s.remote_revision.as_deref()))
        .filter(|revision| result::is_digest(revision))
        .map(str::to_owned)
}

/// `status` with the conditions of its phase, as every write of a run's status records them. The
/// conditions follow kstatus ([kstatus]).
///
/// [kstatus]: https://github.com/kubernetes-sigs/cli-utils/blob/5895ad6c17dd06b99c1e5c8af17e2b12a3504fad/pkg/kstatus/README.md#conditions
pub(crate) fn run_status(
    run: &BuildRun,
    mut status: BuildRunStatus,
    now: Timestamp,
) -> BuildRunStatus {
    let Some(phase) = status.phase else {
        return status;
    };
    let generation = run.metadata.generation;
    let message = status.message.clone().unwrap_or_default();
    let why = status
        .reason
        .map_or_else(|| phase.to_string(), |r| r.to_string());
    let (reconciling, stalled, ready) = match phase {
        Phase::Pending | Phase::Planning | Phase::Building => (true, false, ConditionStatus::False),
        Phase::Succeeded => (false, false, ConditionStatus::True),
        Phase::Failed | Phase::Cancelled | Phase::Unknown => (false, true, ConditionStatus::False),
    };
    status.conditions = run
        .status
        .as_ref()
        .map_or_default(|stored| stored.conditions.clone());
    let conditions = &mut status.conditions;
    // `Reconciling` is always written: `False` says the run is done, so a `kubectl wait` for it
    // ends on every outcome.
    put_condition(
        conditions,
        ConditionType::Reconciling,
        if reconciling {
            ConditionStatus::True
        } else {
            ConditionStatus::False
        },
        why.clone(),
        &message,
        now,
        generation,
    );
    if stalled {
        put_condition(
            conditions,
            ConditionType::Stalled,
            ConditionStatus::True,
            why.clone(),
            &message,
            now,
            generation,
        );
    } else {
        conditions.retain(|c| c.kind != ConditionType::Stalled);
    }
    put_condition(
        conditions,
        ConditionType::Ready,
        ready,
        why,
        &message,
        now,
        generation,
    );
    status
}

fn put_condition(
    conditions: &mut Vec<Condition>,
    kind: ConditionType,
    status: ConditionStatus,
    reason: String,
    message: &str,
    now: Timestamp,
    generation: Option<i64>,
) {
    let transition = conditions
        .iter()
        .find(|c| c.kind == kind && c.status == status)
        .map_or(now, |c| c.last_transition_time);
    conditions.retain(|c| c.kind != kind);
    conditions.push(Condition {
        kind,
        status,
        reason,
        message: message.to_owned(),
        last_transition_time: transition,
        observed_generation: generation,
    });
}

/// Sets a condition, keeping its transition time when the status did not change.
pub(crate) fn set_condition(
    conditions: &mut Vec<Condition>,
    kind: ConditionType,
    status: ConditionStatus,
    reason: impl std::fmt::Display,
    message: &str,
    now: Timestamp,
    generation: Option<i64>,
) {
    put_condition(
        conditions,
        kind,
        status,
        reason.to_string(),
        message,
        now,
        generation,
    );
}

/// Whether the ref must be asked again, or the last answer is recent enough. A new generation
/// (the spec changed) always asks, and so does `force`: a webhook, or a run that looked at the ref
/// itself.
pub(crate) fn needs_resolve(
    status: Option<&BuildStatus>,
    generation: Option<i64>,
    force: bool,
    interval: Duration,
    now: Timestamp,
) -> bool {
    let Some(status) = status else { return true };
    if force || status.remote_revision.is_none() || status.observed_generation != generation {
        return true;
    }
    let Some(last) = status.last_resolved_at else {
        return true;
    };
    now.duration_since(last).unsigned_abs() >= interval
}

/// The characters of a generated name suffix, as the API server uses for `generateName`.
const NAME_ALPHABET: &[u8] = b"bcdfghjklmnpqrstvwxz2456789";

/// The longest name of a run: its Job has the same name, which takes 63 characters.
const MAX_RUN_NAME: usize = 63;
const SUFFIX: usize = 5;

/// What the names of a `Build`'s runs start with: `<build>-`, cut to leave room for the suffix.
/// The cut ends in a letter or digit, since a `-` may not follow a `.`.
pub(crate) fn run_prefix(build: &Build) -> String {
    let name = build.metadata.name.as_deref().unwrap_or_default();
    let head = name.get(..MAX_RUN_NAME - SUFFIX - 1).unwrap_or(name);
    format!("{}-", head.trim_end_matches(['-', '.']))
}

/// The name of the run the `Build` reconciler creates for `revision`: [`run_prefix`] and five
/// characters from a SHA-256 of the `Build`'s UID and [`spec_hash`], sequence and commit, so a
/// controller that decides the same run again gives it the same name and the second create gets
/// `409 Conflict`.
pub(crate) fn run_name(build: &Build, revision: &str, attempt: u64) -> String {
    let input: Vec<u8> = [
        build.metadata.uid.as_deref().unwrap_or_default(),
        &spec_hash(build),
        &attempt.to_string(),
        revision,
    ]
    .into_iter()
    .flat_map(|part| part.bytes().chain([0]))
    .collect();
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &input);
    let mut seed = digest
        .as_ref()
        .iter()
        .take(8)
        .fold(0_u64, |h, &b| (h << 8) | u64::from(b));
    let base = NAME_ALPHABET.len() as u64;
    let suffix: String = (0..SUFFIX)
        .map(|_| {
            let i = usize::try_from(seed % base).unwrap_or_default();
            seed /= base;
            NAME_ALPHABET.get(i).map_or('b', |&c| char::from(c))
        })
        .collect();
    run_prefix(build) + &suffix
}

/// What the `Build` reconciler does about the commit the ref points at.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct NextRun {
    /// Start a `BuildRun` for the commit, with this trigger.
    pub(crate) create: Option<Trigger>,
    /// Cancel these unfinished runs (`Replace`).
    pub(crate) cancel: Vec<String>,
}

/// The unfinished runs that a newer one replaces, whoever created it. A run replaces nothing
/// before it knows what it builds, so an upload that never ends costs no build. Creation times
/// have whole
/// seconds: of two runs with the same time, only the controller's own numbers tell which is newer.
pub(crate) fn replaced(build: &Build, runs: &[BuildRun]) -> Vec<String> {
    if build.spec.concurrency == Concurrency::Queue {
        return Vec::new();
    }
    let newer = |a: &BuildRun, b: &BuildRun| {
        let numbered = || sequence(a).zip(sequence(b)).is_some_and(|(a, b)| a > b);
        created_at(a) > created_at(b) || (created_at(a) == created_at(b) && numbered())
    };
    runs.iter()
        .filter(|r| {
            !is_finished(phase(r))
                && runs
                    .iter()
                    .any(|other| other.revision().is_some() && newer(other, r))
        })
        .filter_map(|r| r.metadata.name.clone())
        .collect()
}

/// Whether a person started a run of `remote` after the last run of `attempt`.
///
/// A run of another commit says nothing about `remote`: it can be a step back on purpose. When no
/// run of `attempt` is left, nothing shows which came later, so `remote` builds.
fn built_by_hand(runs: &[BuildRun], remote: &str, attempt: Option<&str>) -> bool {
    let last = runs
        .iter()
        .filter(|r| r.revision() == attempt)
        .map(creation_order)
        .max();
    last.is_some_and(|last| {
        runs.iter()
            .filter(|r| sequence(r).is_none() && r.revision() == Some(remote))
            .any(|r| creation_order(r) > last)
    })
}

/// Decides whether `remote` needs a build.
///
/// Only the latest attempt suppresses a repeat, even on failure, and so does a newer run that a
/// person started for the same commit. A spec edit is the exception:
/// when the last run was built from other
/// settings and no run in `runs` has the current ones, the commit builds again, as `Manual`. The
/// check of `runs` matters because the cached `Build` can lag the status this reconciler wrote. A
/// new commit is built with `found_by`. A run that has yet to look at the ref builds what it finds
/// there, so nothing starts before it has.
pub(crate) fn next_run(
    build: &Build,
    remote: &str,
    runs: &[BuildRun],
    found_by: Trigger,
) -> NextRun {
    let looks_at_ref = |r: &BuildRun| !is_finished(phase(r)) && r.revision().is_none();
    if build.spec.suspend || runs.iter().any(looks_at_ref) {
        return NextRun::default();
    }
    let status = build.status.as_ref();
    let latest = status.and_then(|s| s.latest_revision.as_deref());
    let last_run = status.and_then(|s| s.last_run_revision.as_deref());
    let attempt = unrecorded(status, runs)
        .and_then(BuildRun::revision)
        .or(last_run)
        .or_else(|| {
            runs.iter()
                .max_by_key(|r| creation_order(r))
                .and_then(BuildRun::revision)
        })
        .or(latest);
    let new_commit = attempt != Some(remote) && !built_by_hand(runs, remote, attempt);
    let hash = spec_hash(build);
    let recorded = status.and_then(|s| recorded_hash(s, build.metadata.generation, &hash));
    let spec_changed = last_run.is_some()
        && recorded.as_deref() != Some(&hash)
        && !runs.iter().any(|r| built_from(r, &hash));
    let trigger = if new_commit {
        found_by
    } else if spec_changed {
        Trigger::Manual
    } else {
        return NextRun::default();
    };
    let active: Vec<String> = runs
        .iter()
        .filter(|r| !is_finished(phase(r)))
        .filter_map(|r| r.metadata.name.clone())
        .collect();
    match build.spec.concurrency {
        Concurrency::Replace => NextRun {
            create: Some(trigger),
            cancel: active,
        },
        Concurrency::Queue if active.is_empty() => NextRun {
            create: Some(trigger),
            cancel: Vec::new(),
        },
        Concurrency::Queue => NextRun::default(),
    }
}

fn finished_at(run: &BuildRun) -> Option<Timestamp> {
    run.status
        .as_ref()
        .and_then(|s| s.completion_time)
        .or_else(|| created_at(run))
}

fn created_at(run: &BuildRun) -> Option<Timestamp> {
    run.metadata.creation_timestamp.as_ref().map(|t| t.0)
}

/// The number of the next run: above every run there was, deleted ones included.
pub(crate) fn next_sequence(status: Option<&BuildStatus>, runs: &[BuildRun]) -> u64 {
    runs.iter()
        .filter_map(sequence)
        .chain(status.and_then(|s| s.last_run_sequence))
        .max()
        .unwrap_or_default()
        .saturating_add(1)
}

/// The successful run created last, the image `status.latestImage` names and Keel is told of.
///
/// Runs are ordered by creation, never by when they finished, so an older commit that finishes
/// late does not replace the newer image.
pub(crate) fn latest_success(runs: &[BuildRun]) -> Option<&BuildRun> {
    runs.iter()
        .filter(|r| phase(r) == Some(Phase::Succeeded))
        .max_by_key(|r| creation_order(r))
}

/// A SHA-256 of the settings that decide a `Build`'s image. The other settings can change without
/// a new build.
#[expect(
    clippy::unneeded_field_pattern,
    reason = "a new setting must be put on one side"
)]
pub(crate) fn spec_hash(build: &Build) -> String {
    let BuildSpec {
        source,
        builder_ref,
        output,
        env,
        triggers: _,
        concurrency: _,
        history_limit: _,
        notify: _,
        suspend: _,
    } = &build.spec;
    let settings = serde_json::json!([source, builder_ref, output, env]).to_string();
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, settings.as_bytes());
    zeabur_builder_core::archive::hex(digest.as_ref())
}

/// The hash of the settings `run` builds with. A run without a Job reads the settings when it
/// starts, so it has the `current` ones. `None`: a run that ended before it read them.
fn run_hash<'a>(run: &'a BuildRun, current: &'a str) -> Option<&'a str> {
    let status = run.status.as_ref();
    if !is_finished(phase(run)) && status.is_none_or(|s| s.job_ref.is_none()) {
        return Some(current);
    }
    status.and_then(|s| s.spec_hash.as_deref())
}

/// Whether `run` builds with the settings whose [`spec_hash`] is `current`.
pub(crate) fn built_from(run: &BuildRun, current: &str) -> bool {
    run_hash(run, current) == Some(current)
}

/// The [`spec_hash`] of the `Build`'s last run. Builder v0.4.1 and earlier recorded none: settings
/// that it already acted on count as built, so an upgrade starts no build.
fn recorded_hash(status: &BuildStatus, generation: Option<i64>, current: &str) -> Option<String> {
    status.last_run_spec_hash.clone().or_else(|| {
        (status.last_run_revision.is_some() && status.observed_generation == generation)
            .then(|| current.to_owned())
    })
}

/// Prune oldest completions first, preserving the evidence for the run reference,
/// current conditions and latest image.
pub(crate) fn prune(runs: &[BuildRun], limit: usize, hash: &str) -> Vec<String> {
    let keep = [
        latest_success(runs),
        runs.iter().max_by_key(|r| creation_order(r)),
        runs.iter()
            .filter(|r| built_from(r, hash))
            .max_by_key(|r| creation_order(r)),
    ]
    .map(|r| r.and_then(|r| r.metadata.name.as_deref()));
    let mut finished: Vec<&BuildRun> = runs.iter().filter(|r| is_finished(phase(r))).collect();
    finished.sort_by_key(|r| std::cmp::Reverse(finished_at(r)));
    let mut names: Vec<String> = finished
        .into_iter()
        .skip(limit)
        .filter(|r| {
            r.status
                .as_ref()
                .is_none_or(|s| s.github_status_pending.is_none())
        })
        .filter_map(|r| r.metadata.name.clone())
        .filter(|name| !keep.contains(&Some(name.as_str())))
        .collect();
    names.reverse();
    names
}

/// Concurrent builds per namespace when the controller sets none.
pub(crate) const DEFAULT_MAX_CONCURRENT: u32 = 1;

/// Concurrent builds across all namespaces when the controller sets none.
pub(crate) const DEFAULT_MAX_CLUSTER_BUILDS: u32 = 1;

/// A namespace's limit of concurrent builds: its annotation when it holds a positive number,
/// else the controller's.
pub(crate) fn concurrency_limit(annotation: Option<&str>, default: u32) -> u32 {
    annotation
        .and_then(|a| a.trim().parse::<u32>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

/// What one namespace's builds may use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Limits {
    /// Builds it runs at once.
    pub(crate) concurrent: u32,
    /// The resources of one build on buildkitd.
    pub(crate) resources: Resources,
    /// The memory of each container of a build Job.
    pub(crate) job_memory: JobMemory,
    /// What the cluster's ceiling took away, for the person who asked for more.
    pub(crate) clamped: Vec<String>,
}

/// The most one build may ask for, cluster-wide; unset means no ceiling.
#[derive(Debug, Clone, Default)]
pub(crate) struct Ceiling {
    pub(crate) cpu: Option<String>,
    pub(crate) memory: Option<String>,
}

/// A namespace's [`Limits`]: the controller's, with each value its annotations set to a valid one
/// replaced, and CPU and memory held to the `ceiling`. `builder.zeabur.com/build-memory` also
/// sets the build Job's memory limit.
pub(crate) fn limits(
    annotations: &BTreeMap<String, String>,
    concurrent: u32,
    resources: &Resources,
    job: &JobMemory,
    ceiling: &Ceiling,
) -> Limits {
    let asked = |key: &str| {
        annotations
            .get(key)
            .map(|q| q.trim())
            .filter(|q| zeabur_builder_jobspec::buildkitd::times(q, 1).is_some())
            .map(str::to_owned)
    };
    let mut clamped = Vec::new();
    let mut clamp = |what: &str, value: Option<String>, ceiling: &Option<String>| {
        let (Some(value), Some(max)) = (&value, ceiling) else {
            return value;
        };
        if zeabur_builder_jobspec::buildkitd::exceeds(value, max) {
            clamped.push(format!(
                "This build asked for {value} {what}; the cluster allows at most {max} per build, so it gets {max}."
            ));
            return Some(max.clone());
        }
        Some(value.clone())
    };
    let cpu_limit = clamp(
        "CPU",
        asked(annotations::BUILD_CPU).or_else(|| resources.cpu_limit.clone()),
        &ceiling.cpu,
    );
    let memory = asked(annotations::BUILD_MEMORY);
    let memory_limit = clamp(
        "memory",
        memory.clone().or_else(|| resources.memory_limit.clone()),
        &ceiling.memory,
    );
    let mut job_memory = job.clone();
    if let (Some(_), Some(limit)) = (&memory, &memory_limit) {
        job_memory.limit.clone_from(limit);
    }
    Limits {
        concurrent: concurrency_limit(
            annotations
                .get(annotations::MAX_CONCURRENT_BUILDS)
                .map(String::as_str),
            concurrent,
        ),
        resources: Resources {
            cpu_limit,
            memory_limit,
            ..resources.clone()
        },
        job_memory,
        clamped,
    }
}

/// Whether `status` holds a slot: the run was admitted, which records its buildkitd Pod, or has
/// a Job.
pub(crate) const fn admitted(status: &BuildRunStatus) -> bool {
    status.job_ref.is_some() || status.buildkitd_instance.is_some()
}

/// Whether `run` has not finished and has no Job yet: it waits for a daemon, a slot or a Job.
pub(crate) fn is_waiting(run: &BuildRun) -> bool {
    !is_finished(phase(run)) && run.status.as_ref().is_none_or(|s| s.job_ref.is_none())
}

pub(crate) fn holds_slot(run: &BuildRun) -> bool {
    !is_finished(phase(run)) && run.status.as_ref().is_some_and(admitted)
}

/// Whether `run` waits for a slot, as opposed to waiting on something else, such as credentials.
fn queued(run: &BuildRun) -> bool {
    let status = run.status.as_ref();
    !is_finished(phase(run))
        && status.is_none_or(|s| !admitted(s))
        && status.is_none_or(|s| {
            s.reason.is_none_or(|r| {
                matches!(
                    r,
                    Reason::QuotaExceeded
                        | Reason::PreviousRunRunning
                        | Reason::InsufficientResources
                )
            })
        })
}

/// Whether `run` gave its slot back because its daemon could not be scheduled. A run that still
/// holds its slot while it waits for resources has not given it back.
fn released(run: &BuildRun) -> bool {
    run.status
        .as_ref()
        .is_some_and(|s| s.reason == Some(Reason::InsufficientResources) && !admitted(s))
}

/// When `run` gave its slot back, if it has and does not hold one now.
fn released_at(run: &BuildRun) -> Option<Timestamp> {
    if !released(run) {
        return None;
    }
    run.status.as_ref().and_then(|s| s.slot_released_at)
}

type QueueKey<'a> = (
    bool,
    Option<Timestamp>,
    Option<Timestamp>,
    Option<&'a str>,
    Option<&'a str>,
);

/// The order within a namespace: oldest first, but a run that gave its slot back
/// comes after every run that did not, and after every run that gave its slot back earlier. So
/// the runs that cannot start take turns, and none takes back the slot it just gave.
fn queue_key(run: &BuildRun) -> QueueKey<'_> {
    (
        released(run),
        released_at(run),
        run.metadata.creation_timestamp.as_ref().map(|t| t.0),
        run.metadata.name.as_deref(),
        run.metadata.namespace.as_deref(),
    )
}

/// The last grant in each namespace. A Job can start long after its grant.
pub(crate) type Turns = BTreeMap<String, Timestamp>;

/// When each namespace last had its turn: its last grant, or the last slot it gave back when that
/// is later. A Job's start stands for a grant that this replica did not see.
fn turns<'a>(
    watched: impl Iterator<Item = &'a BuildRun>,
    recent: &'a Turns,
) -> BTreeMap<&'a str, Timestamp> {
    let mut last: BTreeMap<&str, Timestamp> =
        recent.iter().map(|(ns, &at)| (ns.as_str(), at)).collect();
    for run in watched {
        let (Some(ns), Some(status)) = (run.metadata.namespace.as_deref(), &run.status) else {
            continue;
        };
        let started = status.start_time.filter(|_| !recent.contains_key(ns));
        if let Some(at) = started.max(status.slot_released_at) {
            let turn = last.entry(ns).or_insert(at);
            *turn = (*turn).max(at);
        }
    }
    last
}

/// Count reservations and the runs ahead of this run, before namespace limits apply.
pub(crate) fn contenders<'a: 'b, 'b>(
    runs: &'a [BuildRun],
    run: &'b BuildRun,
    watched: impl Iterator<Item = &'b BuildRun>,
    recent: &'b Turns,
) -> BTreeMap<&'a str, (usize, usize)> {
    let mut counts = BTreeMap::new();
    let mut heads = BTreeMap::new();
    let mine = run.metadata.namespace.as_deref().unwrap_or_default();
    let reserved = holds_slot(run);
    let key = queue_key(run);
    let mut head = key;
    for other in runs {
        let Some(ns) = other.metadata.namespace.as_deref() else {
            continue;
        };
        if ns == mine && other.metadata.name == run.metadata.name {
            continue;
        }
        let (running, waiting) = counts.entry(ns).or_insert((0, 0));
        if holds_slot(other) {
            *running += 1;
        } else if !reserved && queued(other) {
            let other_key = queue_key(other);
            if ns == mine {
                head = head.min(other_key);
                *waiting += usize::from(other_key < key);
            } else {
                let first = heads.entry(ns).or_insert(other_key);
                *first = (*first).min(other_key);
                *waiting += 1;
            }
        }
    }
    if heads.is_empty() {
        return counts;
    }
    let last = turns(watched.chain(runs).chain(std::iter::once(run)), recent);
    // Each other namespace gets one slot per prior round, then at most one in this round.
    let round = counts.get(mine).map_or(0, |c| c.1);
    for (&ns, (_, waiting)) in &mut counts {
        if let Some(&first) = heads.get(ns) {
            let earlier = (last.get(ns), first) < (last.get(mine), head);
            *waiting = (*waiting).min(round + usize::from(earlier));
        }
    }
    counts
}

/// Whether `run` may start, given every unfinished run in the cluster, or why it waits.
///
/// A run holds a slot from the moment it is admitted until it finishes, through its daemon's
/// start and its Job's creation. A run starts when the free slots outnumber the runs ahead of it,
/// so a run ahead that makes no progress keeps one slot free, not all.
///
/// This queue stays in the controller: a `ResourceQuota` on Jobs limits one namespace but cannot
/// share a cluster's slots fairly across namespaces, and Pod priority does not scale a buildkitd
/// down.
pub(crate) fn admission(
    counts: &BTreeMap<&str, (usize, usize)>,
    namespace: &str,
    namespace_limit: u32,
    cluster_limit: u32,
    limits: &BTreeMap<&str, u32>,
) -> Result<(), Refusal<Reason>> {
    let in_namespace = counts.get(namespace).map_or(0, |c| c.0);
    if in_namespace >= usize::try_from(namespace_limit).unwrap_or(usize::MAX) {
        return Err(Refusal::new(
            Reason::QuotaExceeded,
            format!("{in_namespace} of the namespace's {namespace_limit} builds are running"),
        ));
    }
    let running: usize = counts.values().map(|c| c.0).sum();
    let mut ahead = 0;
    for (&ns, &(held, waiting)) in counts {
        let limit = if ns == namespace {
            namespace_limit
        } else {
            limits.get(ns).copied().unwrap_or(1)
        };
        let available = usize::try_from(limit)
            .unwrap_or(usize::MAX)
            .saturating_sub(held);
        if ns == namespace && waiting >= available {
            return Err(Refusal::new(
                Reason::QuotaExceeded,
                format!("{waiting} earlier builds are waiting in this namespace"),
            ));
        }
        ahead += waiting.min(available);
    }
    if running + ahead >= usize::try_from(cluster_limit).unwrap_or(usize::MAX) {
        return Err(Refusal::new(
            Reason::QuotaExceeded,
            format!(
                "{running} of the cluster's {cluster_limit} builds are running, {ahead} wait ahead"
            ),
        ));
    }
    Ok(())
}

/// Since when the scheduler has found no node for the daemon's Pod, and what it says.
pub(crate) fn unschedulable(pod: &Pod) -> Option<(Timestamp, String)> {
    pod.status
        .as_ref()?
        .conditions
        .iter()
        .flatten()
        .find(|c| {
            c.type_ == "PodScheduled"
                && c.status == "False"
                && c.reason.as_deref() == Some("Unschedulable")
        })
        .and_then(|c| {
            let since = c.last_transition_time.as_ref()?.0;
            Some((since, c.message.clone().unwrap_or_default()))
        })
}

/// Since when the daemon's Pod has not been ready: the last transition of its `Ready` condition,
/// or its creation when it has none yet. `None` when it is ready.
pub(crate) fn not_ready_since(pod: &Pod) -> Option<Timestamp> {
    let ready = pod
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .and_then(|c| c.iter().find(|c| c.type_ == "Ready"));
    match ready {
        Some(c) if c.status == "True" => None,
        Some(c) => c
            .last_transition_time
            .as_ref()
            .or(pod.metadata.creation_timestamp.as_ref())
            .map(|t| t.0),
        None => pod.metadata.creation_timestamp.as_ref().map(|t| t.0),
    }
}

/// When an event was last seen.
fn last_seen(event: &Event) -> Option<Timestamp> {
    event
        .series
        .as_ref()
        .and_then(|s| s.last_observed_time.as_ref())
        .map(|t| t.0)
        .or_else(|| event.last_timestamp.as_ref().map(|t| t.0))
        .or_else(|| event.event_time.as_ref().map(|t| t.0))
        .or_else(|| event.metadata.creation_timestamp.as_ref().map(|t| t.0))
}

/// The longest cause a run's message quotes.
const CAUSE: usize = 1024;

/// What keeps the daemon's Pod from starting: the newest of `events` that is a Warning about the
/// Pod, or about one of its volume claims since `since`, else a container's waiting reason other
/// than the normal `ContainerCreating` and `PodInitializing`.
pub(crate) fn start_cause(pod: &Pod, events: &[Event], since: Timestamp) -> Option<String> {
    let uid = pod.metadata.uid.as_deref();
    let claims: Vec<&str> = pod
        .spec
        .iter()
        .flat_map(|s| s.volumes.iter().flatten())
        .filter_map(|v| v.persistent_volume_claim.as_ref())
        .map(|c| c.claim_name.as_str())
        .collect();
    let about = |event: &Event| {
        let object = &event.involved_object;
        match object.kind.as_deref() {
            Some("Pod") => uid.is_some() && object.uid.as_deref() == uid,
            Some("PersistentVolumeClaim") => {
                object.name.as_deref().is_some_and(|n| claims.contains(&n))
                    && last_seen(event).is_some_and(|t| t >= since)
            }
            _ => false,
        }
    };
    let newest = events
        .iter()
        .filter(|e| e.type_.as_deref() == Some("Warning") && about(e))
        .max_by_key(|e| last_seen(e));
    let waiting = || {
        let status = pod.status.as_ref()?;
        status
            .init_container_statuses
            .iter()
            .chain(&status.container_statuses)
            .flatten()
            .filter_map(|c| c.state.as_ref()?.waiting.as_ref())
            .find(|w| {
                !matches!(
                    w.reason.as_deref(),
                    None | Some("ContainerCreating" | "PodInitializing")
                )
            })
            .map(|w| (w.reason.as_deref(), w.message.as_deref()))
    };
    let (reason, message) = newest
        .map(|e| (e.reason.as_deref(), e.message.as_deref()))
        .or_else(waiting)?;
    cause(reason, message)
}

/// Why the daemon's `StatefulSet` has no Pod, and since when: its newest Warning event, such as
/// `FailedCreate`, counted from the first time that event was seen, or from the controller's last
/// apply of the `StatefulSet` when that is later. `None` without such an event: the Pod is being
/// created or replaced.
pub(crate) fn missing_pod(set: &StatefulSet, events: &[Event]) -> Option<(Timestamp, String)> {
    let uid = set.metadata.uid.as_deref()?;
    let newest = events
        .iter()
        .filter(|e| {
            e.type_.as_deref() == Some("Warning")
                && e.involved_object.kind.as_deref() == Some("StatefulSet")
                && e.involved_object.uid.as_deref() == Some(uid)
        })
        .max_by_key(|e| last_seen(e))?;
    let first = newest
        .first_timestamp
        .as_ref()
        .map(|t| t.0)
        .or_else(|| newest.event_time.as_ref().map(|t| t.0))
        .or_else(|| newest.metadata.creation_timestamp.as_ref().map(|t| t.0))?;
    let applied = set
        .metadata
        .managed_fields
        .iter()
        .flatten()
        .filter(|f| {
            f.manager.as_deref() == Some(MANAGER) && f.operation.as_deref() == Some("Apply")
        })
        .find_map(|f| f.time.as_ref())
        .map(|t| t.0);
    let since = applied.map_or(first, |applied| applied.max(first));
    Some((
        since,
        cause(newest.reason.as_deref(), newest.message.as_deref())?,
    ))
}

/// `reason: message`, cut to [`CAUSE`] characters.
fn cause(reason: Option<&str>, message: Option<&str>) -> Option<String> {
    let cause = match (reason, message) {
        (Some(reason), Some(message)) => format!("{reason}: {message}"),
        (Some(text), None) | (None, Some(text)) => text.to_owned(),
        (None, None) => return None,
    };
    Some(cause.chars().take(CAUSE).collect())
}

/// What a run does while its daemon's Pod `pod` has not been ready since `since`: `Ok` with the
/// message it waits with, which names `cause`, or, once `deadline` has passed, `Err` with the
/// failed status, [`Reason::BuildkitdNotStarted`].
pub(crate) fn daemon_not_ready(
    pod: &str,
    since: Timestamp,
    cause: Option<&str>,
    now: Timestamp,
    deadline: Duration,
) -> Result<String, Box<BuildRunStatus>> {
    let cause = cause.map_or_else(String::new, |c| format!(": {c}"));
    match SignedDuration::try_from(deadline) {
        Ok(limit) if now.duration_since(since) >= limit => Err(Box::new(BuildRunStatus {
            phase: Some(Phase::Failed),
            reason: Some(Reason::BuildkitdNotStarted),
            message: Some(format!(
                "buildkitd did not start: {pod} has not been ready for {}{cause}",
                friendly(deadline)
            )),
            ..BuildRunStatus::default()
        })),
        _ => Ok(format!("waiting for {pod} to be ready{cause}")),
    }
}

/// `duration` in jiff's friendly format, such as `1h 30m`.
fn friendly(duration: Duration) -> String {
    SignedDuration::try_from(duration)
        .map_or_else(|_| format!("{}s", duration.as_secs()), |d| format!("{d:#}"))
}

/// Whether a run whose daemon has been short of resources since `since` gives its slot back:
/// it has waited `grace`, and another queued run that comes before it once it gives the slot back
/// has a ready daemon and room under its namespace's limit, so it can start now. `ready` maps the
/// namespaces whose daemon is ready to their limit of concurrent builds.
pub(crate) fn release_slot(
    runs: &[&BuildRun],
    run: &BuildRun,
    ready: &BTreeMap<String, u32>,
    since: Timestamp,
    now: Timestamp,
    grace: Duration,
) -> bool {
    if now.duration_since(since).unsigned_abs() < grace {
        return false;
    }
    let me = (
        run.metadata.namespace.as_deref(),
        run.metadata.name.as_deref(),
    );
    let (_, _, created, name, namespace) = queue_key(run);
    let given_back: QueueKey<'_> = (true, Some(now), created, name, namespace);
    runs.iter().any(|other| {
        let namespace = other.metadata.namespace.as_deref();
        if (namespace, other.metadata.name.as_deref()) == me
            || !queued(other)
            || queue_key(other) >= given_back
        {
            return false;
        }
        let Some(limit) = namespace.and_then(|n| ready.get(n)) else {
            return false;
        };
        let holding = runs
            .iter()
            .filter(|held| held.metadata.namespace.as_deref() == namespace && holds_slot(held))
            .count();
        u32::try_from(holding).is_ok_and(|holding| holding < *limit)
    })
}

/// The namespace whose daemon is up, not `mine`, and has no admitted run, that has gone longest
/// without activity and none within `quiet`, so the daemon to scale to zero when another one cannot
/// be scheduled.
pub(crate) fn idlest<'a>(
    up: &'a [String],
    runs: &[&BuildRun],
    mine: &str,
    now: Timestamp,
    quiet: Duration,
) -> Option<&'a str> {
    up.iter()
        .filter(|namespace| *namespace != mine)
        .filter_map(|namespace| {
            let own = || {
                runs.iter()
                    .filter(|run| run.metadata.namespace.as_deref() == Some(namespace.as_str()))
            };
            let last = own().map(|run| last_activity(run)).max().flatten();
            let fresh = last.is_some_and(|l| now.duration_since(l).unsigned_abs() < quiet);
            (!own().any(|run| holds_slot(run)) && !fresh).then_some((namespace.as_str(), last))
        })
        .min_by_key(|&(_, last)| last)
        .map(|(namespace, _)| namespace)
}

/// Whether another run of the `Build` still has a Job, or a Pod that has not stopped, which a
/// run waits for: a replaced build never overlaps the one that replaced it.
pub(crate) fn previous_running(jobs: &[Job], pods: &[Pod], run: &str) -> Option<String> {
    let other = |name: &Option<String>| name.as_deref() != Some(run);
    let label = |meta: &ObjectMeta| {
        meta.labels
            .as_ref()
            .and_then(|l| l.get(labels::BUILD_RUN))
            .cloned()
    };
    let job = jobs
        .iter()
        .filter(|j| other(&j.metadata.name) && !job_finished(j))
        .find_map(|j| j.metadata.name.clone());
    let pod = pods
        .iter()
        .filter(|p| other(&label(&p.metadata)))
        .filter(|p| {
            p.status
                .as_ref()
                .and_then(|s| s.phase.as_deref())
                .is_none_or(|p| p != "Succeeded" && p != "Failed")
        })
        .find_map(|p| label(&p.metadata));
    job.or(pod)
}

/// Whether a container of `pod` was killed for its memory after `since`.
pub(crate) fn oom_killed(pod: &Pod, since: Option<Timestamp>) -> bool {
    let status = pod.status.as_ref();
    let init = status.and_then(|s| s.init_container_statuses.as_ref());
    status
        .and_then(|s| s.container_statuses.as_ref())
        .into_iter()
        .chain(init)
        .flatten()
        .flat_map(|c| [c.state.as_ref(), c.last_state.as_ref()])
        .flatten()
        .filter_map(|s| s.terminated.as_ref())
        .filter(|t| t.reason.as_deref() == Some("OOMKilled"))
        .any(|t| match (since, t.finished_at.as_ref()) {
            (Some(since), Some(at)) => at.0 >= since,
            _ => true,
        })
}

/// Why a run failed when its buildkitd was killed for its memory. `running` is that daemon's
/// memory limit, `wanted` the limit a new daemon of the namespace gets, and `idle` how long a
/// daemon waits before it scales to zero and is replaced with new settings.
pub(crate) fn daemon_out_of_memory(
    running: Option<&str>,
    wanted: Option<&str>,
    idle: Duration,
) -> String {
    let idle = friendly(idle);
    let applies =
        format!("A new limit applies once buildkitd has been idle for {idle} and is replaced.");
    match (running, wanted) {
        (Some(running), Some(wanted))
            if zeabur_builder_jobspec::buildkitd::exceeds(wanted, running) =>
        {
            format!(
                "buildkitd was killed for using more memory than its limit; it still has the old \
                 limit of {running}, and the namespace's settings give a new buildkitd {wanted}. \
                 {applies}"
            )
        }
        _ => format!(
            "buildkitd was killed for using more memory than its limit; raise \
             builder.zeabur.com/build-memory on the namespace or the controller's \
             --buildkitd-memory-limit. {applies}"
        ),
    }
}

fn last_activity(run: &BuildRun) -> Option<Timestamp> {
    let created = run.metadata.creation_timestamp.as_ref().map(|t| t.0);
    let completed = run.status.as_ref().and_then(|s| s.completion_time);
    created.max(completed)
}

/// Whether a namespace's buildkitd may scale to zero: none of its runs is unfinished, and none
/// was created or finished within `after`. A run created a moment ago counts, so a build that is
/// starting keeps the daemon it is about to use.
pub(crate) fn idle<'a>(
    runs: impl IntoIterator<Item = &'a BuildRun>,
    now: Timestamp,
    after: Duration,
) -> bool {
    runs.into_iter()
        .try_fold(None, |last, run| {
            is_finished(phase(run)).then(|| last.max(last_activity(run)))
        })
        .is_some_and(|last| {
            last.is_none_or(|last| now.duration_since(last).unsigned_abs() >= after)
        })
}

/// The image repository a `Build` pushes to.
pub(crate) fn image(build: &Build, default_registry: &str) -> String {
    if let Some(image) = build.spec.output.as_ref().and_then(|o| o.image.clone()) {
        return image;
    }
    let namespace = build.metadata.namespace.as_deref().unwrap_or_default();
    let name = build.metadata.name.as_deref().unwrap_or_default();
    format!(
        "{}/{namespace}/{name}",
        default_registry.trim_end_matches('/')
    )
}

/// A `Build`'s repositories in the default registry, by their names there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Owned {
    /// The registry's host.
    pub(crate) host: String,
    /// The image repository, when the image is in the default registry.
    pub(crate) image: Option<String>,
    /// The archive repository, `<namespace>/<name>/source`.
    pub(crate) source: String,
}

/// The default registry's host.
pub(crate) fn registry_host(default_registry: &str) -> &str {
    let registry = default_registry.trim_end_matches('/');
    registry.split_once('/').map_or(registry, |(host, _)| host)
}

/// The archive repository and the image repository of the `Build` `name`, by their names in the
/// default registry: `<namespace>/<name>/source` and `<namespace>/<name>`, below the registry's
/// path.
pub(crate) fn repositories(default_registry: &str, namespace: &str, name: &str) -> [String; 2] {
    let registry = default_registry.trim_end_matches('/');
    let image = match registry.split_once('/') {
        Some((_, prefix)) => format!("{prefix}/{namespace}/{name}"),
        None => format!("{namespace}/{name}"),
    };
    [
        format!(
            "{image}/{}",
            zeabur_builder_core::archive::REPOSITORY_SUFFIX
        ),
        image,
    ]
}

/// The repositories of `build` in `default_registry`. An image on the default registry's host
/// must be the default one, `<namespace>/<name>`: tokens and deletion cover that repository only,
/// so a `Build` cannot push to or delete another's.
pub(crate) fn owned(build: &Build, default_registry: &str) -> Result<Owned, Refusal<Reason>> {
    let registry = default_registry.trim_end_matches('/');
    let host = registry_host(registry);
    let namespace = build.metadata.namespace.as_deref().unwrap_or_default();
    let name = build.metadata.name.as_deref().unwrap_or_default();
    let [source, own] = repositories(registry, namespace, name);
    let reference = image(build, registry);
    let reference = reference
        .split_once('@')
        .map_or(reference.as_str(), |(r, _)| r);
    let (image_host, repository) = reference.split_once('/').unwrap_or(("", reference));
    let repository = match repository.rsplit_once('/') {
        Some((head, last)) => format!("{head}/{}", last.split(':').next().unwrap_or(last)),
        None => repository
            .split(':')
            .next()
            .unwrap_or(repository)
            .to_owned(),
    };
    let image = if image_host != host {
        None
    } else if repository == own {
        Some(repository)
    } else {
        return Err(Refusal::new(
            Reason::InfraError,
            format!("an image on {host} must be {host}/{own}, the Build's own repository"),
        ));
    };
    Ok(Owned {
        host: host.to_owned(),
        image,
        source,
    })
}

/// The `SourceReady` message: `main is <sha>`, or `HEAD (master) is <sha>` for the default
/// branch.
pub(crate) fn resolved_message(git_ref: &str, resolved: Option<&str>, sha: &str) -> String {
    match resolved.map(short_ref) {
        Some(name) if short_ref(git_ref) != name => {
            format!("{git_ref} ({name}) is {sha}")
        }
        _ => format!("{git_ref} is {sha}"),
    }
}

/// The digest of the saved plan a new run of `build` builds with: when the plan comes from the
/// builder the `Build` names now and sits in `image`, the repository the run pushes to, unless
/// the run ignores what earlier ones left.
pub(crate) fn reused_plan(build: &Build, run: &BuildRun, image: &str) -> Option<String> {
    if run.spec.cache_policy == CachePolicy::Ignore {
        return None;
    }
    let saved = build.status.as_ref()?.plan.as_ref()?;
    if saved.builder != build.spec.builder_ref {
        return None;
    }
    let (repository, digest) = saved.image.rsplit_once('@')?;
    (repository == image && result::is_digest(digest)).then(|| digest.to_owned())
}

/// The finished `status` with what its Job records: the builder (label), the repository it
/// pushed to, and the saved plan it restored instead of planning (annotations). The Job is the
/// one record of what the run built with, also for a Job adopted after a restart.
pub(crate) fn from_job(status: BuildRunStatus, job: &Job) -> BuildRunStatus {
    let label = |key: &str| job.metadata.labels.as_ref()?.get(key).cloned();
    let annotation = |key: &str| job.metadata.annotations.as_ref()?.get(key).cloned();
    let saved = annotation(annotations::SAVED_PLAN).filter(|d| result::is_digest(d));
    let (plan_source, plan_digest) = match saved {
        Some(digest) => (Some(PlanSource::Saved), Some(digest)),
        None => (status.plan_source, status.plan_digest),
    };
    BuildRunStatus {
        builder: label(labels::BUILDER),
        image: annotation(annotations::IMAGE),
        plan_source,
        plan_digest,
        ..status
    }
}

/// The number of the last run in the `Build` status.
fn recorded_sequence(status: &BuildStatus, runs: &[BuildRun]) -> Option<u64> {
    status.last_run_sequence.or_else(|| {
        // Builder v0.4.1 and earlier recorded the name only. If that run was deleted, no
        // run that is left came after it.
        status.last_run_revision.as_ref()?;
        let name = status.last_build_run_ref.as_ref()?;
        runs.iter()
            .find(|r| r.metadata.name.as_ref() == Some(name))
            .map_or_else(|| runs.iter().filter_map(sequence).max(), sequence)
    })
}

/// The newest run of what the ref pointed at that is not in the `Build` status yet: one this
/// controller created before it stopped, or one that looked at the ref itself.
pub(crate) fn unrecorded<'a>(
    status: Option<&BuildStatus>,
    runs: &'a [BuildRun],
) -> Option<&'a BuildRun> {
    let number = status.and_then(|s| recorded_sequence(s, runs));
    let time = status.and_then(|s| s.last_run_time);
    runs.iter()
        .filter(|r| match sequence(r) {
            None => {
                r.spec.revision.is_none()
                    && r.revision().is_some()
                    && (time.is_none() || created_at(r) > time)
            }
            own => own > number,
        })
        .max_by_key(|r| creation_order(r))
}

fn summarise_attempt(status: &mut BuildStatus, runs: &[BuildRun], hash: &str) {
    let number = recorded_sequence(status, runs);
    if let Some(run) = unrecorded(Some(status), runs) {
        status.last_run_revision = run.revision().map(str::to_owned);
        status.last_run_time = created_at(run);
    }
    status.last_run_sequence = runs.iter().filter_map(sequence).chain(number).max();
    let newest = runs.iter().max_by_key(|r| creation_order(r));
    if let Some(built) = newest.and_then(|r| run_hash(r, hash)) {
        status.last_run_spec_hash = Some(built.to_owned());
    }
    status.last_build_run_ref = newest.and_then(|r| r.metadata.name.clone());
}

/// The `Ready` condition the newest run of the current settings gives.
fn readiness(newest: Option<&BuildRun>) -> (ConditionStatus, String, String) {
    let Some(run) = newest else {
        return (
            ConditionStatus::Unknown,
            ConditionReason::NotBuilt.to_string(),
            String::new(),
        );
    };
    let status = run.status.clone().unwrap_or_default();
    let name = run.metadata.name.as_deref().unwrap_or_default();
    if !is_finished(status.phase) {
        (
            ConditionStatus::Unknown,
            ConditionReason::Building.to_string(),
            format!("{name} is in progress"),
        )
    } else if status.phase == Some(Phase::Succeeded) {
        (
            ConditionStatus::True,
            ConditionReason::Succeeded.to_string(),
            format!("{name} built {}", run.revision().unwrap_or_default()),
        )
    } else {
        (
            ConditionStatus::False,
            status
                .reason
                .map_or_else(|| ConditionReason::Failed.to_string(), |r| r.to_string()),
            format!("{name}: {}", status.message.unwrap_or_default()),
        )
    }
}

/// `Build.status` fields that follow from its runs. The image and the plan name the repository
/// and the builder the run's Job used, not the ones the `Build` names now.
pub(crate) fn summarise(
    status: &mut BuildStatus,
    runs: &[BuildRun],
    now: Timestamp,
    generation: Option<i64>,
    hash: &str,
) {
    // The runs of Builder v0.4.1 and earlier have no hash. They count as the last one recorded.
    let recorded = recorded_hash(status, generation, hash);
    status.last_run_spec_hash.clone_from(&recorded);
    if let Some(run) = latest_success(runs) {
        let run_status = run.status.clone().unwrap_or_default();
        status.latest_revision = run.revision().map(str::to_owned);
        let image = run_status.image.as_deref();
        if let (Some(image), Some(tag), Some(digest)) =
            (image, run_status.tags.first(), &run_status.image_digest)
        {
            status.latest_image = Some(format!("{image}:{tag}@{digest}"));
        }
        if let (Some(image), Some(builder), Some(digest)) =
            (image, &run_status.builder, &run_status.plan_digest)
        {
            status.plan = Some(SavedPlan {
                image: format!("{image}@{digest}"),
                builder: builder.clone(),
            });
        }
        status.exposed_ports = run_status.exposed_ports;
    }
    summarise_attempt(status, runs, hash);
    let current = || {
        runs.iter()
            .filter(|r| run_hash(r, hash).or(recorded.as_deref()) == Some(hash))
    };
    let newest = current().max_by_key(|r| creation_order(r));
    let (ready, reason, message) = readiness(newest);
    set_condition(
        &mut status.conditions,
        ConditionType::Ready,
        ready,
        reason.clone(),
        &message,
        now,
        generation,
    );
    if let Some(active) = current()
        .filter(|r| !is_finished(phase(r)))
        .max_by_key(|r| creation_order(r))
    {
        set_condition(
            &mut status.conditions,
            ConditionType::Reconciling,
            ConditionStatus::True,
            ConditionReason::Building,
            &format!(
                "{} is in progress",
                active.metadata.name.as_deref().unwrap_or_default()
            ),
            now,
            generation,
        );
    } else if newest.is_some() {
        set_condition(
            &mut status.conditions,
            ConditionType::Reconciling,
            ConditionStatus::False,
            reason,
            &message,
            now,
            generation,
        );
    } else {
        status
            .conditions
            .retain(|c| c.kind != ConditionType::Reconciling);
    }
    stall_on_cause(&mut status.conditions, now, generation);
}

/// `Stalled` as `SourceReady` or `BuilderReady` being `False` explains it, left out otherwise.
fn stall_on_cause(conditions: &mut Vec<Condition>, now: Timestamp, generation: Option<i64>) {
    let cause = conditions
        .iter()
        .find(|c| {
            matches!(
                c.kind,
                ConditionType::SourceReady | ConditionType::BuilderReady
            ) && c.status == ConditionStatus::False
        })
        .map(|c| (c.reason.clone(), c.message.clone()));
    if let Some((reason, message)) = cause {
        put_condition(
            conditions,
            ConditionType::Stalled,
            ConditionStatus::True,
            reason,
            &message,
            now,
            generation,
        );
    } else {
        conditions.retain(|c| c.kind != ConditionType::Stalled);
    }
}

/// The run whose image the `Build`'s notify targets are owed: the newest success, which
/// `status.latestImage` names, until it is marked sent. Older successes are superseded and never
/// sent.
pub(crate) fn notify_due<'a>(build: &Build, runs: &'a [BuildRun]) -> Option<&'a BuildRun> {
    if build.spec.notify.is_empty() {
        return None;
    }
    latest_success(runs).filter(|r| r.status.as_ref().is_some_and(|s| s.notified_at.is_none()))
}

/// The body of Keel's native webhook: the repository without a tag, and the run's first
/// tag, the one rendered from the tag template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct KeelPayload<'a> {
    /// The repository.
    pub(crate) name: &'a str,
    /// The tag.
    pub(crate) tag: &'a str,
}

/// The Keel payload for a run, using only the repository and tag recorded by its Job.
pub(crate) fn keel_payload(run: &BuildRun) -> Option<KeelPayload<'_>> {
    let status = run.status.as_ref()?;
    Some(KeelPayload {
        name: status.image.as_deref()?,
        tag: status.tags.first()?,
    })
}

/// How a run signs in to the model API: the way the builder's planner names, unless the run
/// restores a saved plan and so calls no model.
pub(crate) const fn model_auth(
    builder: &ClusterBuilderSpec,
    restores_plan: bool,
) -> Option<&ModelAuth> {
    match &builder.planner {
        Planner::Agent { agent } if !restores_plan => Some(&agent.model.auth),
        Planner::Agent { .. } | Planner::Dockerfile | Planner::Railpack { .. } => None,
    }
}

/// Whether `secret`, the Secret the `agent` builder names in the run's namespace, holds the
/// model API key. The controller does not read the key: the plan container mounts it.
pub(crate) fn model_key(
    secret_ref: &SecretKeyRef,
    namespace: &str,
    secret: Option<&Secret>,
) -> Result<(), Refusal<Reason>> {
    let SecretKeyRef { name, key } = secret_ref;
    let Some(secret) = secret else {
        return Err(model_key_missing(format!(
            "no Secret `{name}` in `{namespace}` for the model API key"
        )));
    };
    let present = secret
        .data
        .as_ref()
        .and_then(|d| d.get(key))
        .is_some_and(|v| !v.0.is_empty());
    if present {
        Ok(())
    } else {
        Err(model_key_missing(format!(
            "Secret `{name}` has no key `{key}` with the model API key"
        )))
    }
}

/// Whether the service account whose token a federated run exchanges is in the run's namespace.
pub(crate) fn model_service_account(
    name: &str,
    namespace: &str,
    found: bool,
) -> Result<(), Refusal<Reason>> {
    if found {
        Ok(())
    } else {
        Err(model_key_missing(format!(
            "no ServiceAccount `{name}` in `{namespace}` for the model token"
        )))
    }
}

fn model_key_missing(message: String) -> Refusal<Reason> {
    Refusal::new(Reason::ModelKeyMissing, message)
}

/// What the Job and its Pod say about a run.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Observed {
    /// Still running, in this phase.
    Running(Phase),
    /// Finished.
    Finished(Box<BuildRunStatus>),
}

/// A terminal Job still holds the result until its run records it.
pub(crate) fn job_finished(job: &Job) -> bool {
    job_condition(job, "Complete").is_some() || job_condition(job, "Failed").is_some()
}

fn job_condition(job: &Job, kind: &str) -> Option<String> {
    job.status
        .as_ref()?
        .conditions
        .as_ref()?
        .iter()
        .find(|c| c.type_ == kind && c.status == "True")
        .map(|c| c.reason.clone().unwrap_or_default())
}

/// The message of the init container `name` that exited with an error, and its step.
fn terminated_with_error(
    statuses: Option<&Vec<ContainerStatus>>,
    name: &str,
) -> Option<(String, run_api::Step)> {
    let terminated = statuses?
        .iter()
        .find(|s| s.name == name)?
        .state
        .as_ref()?
        .terminated
        .as_ref()?;
    if terminated.exit_code == 0 {
        return None;
    }
    let message = terminated
        .message
        .clone()
        .or_else(|| terminated.reason.clone())
        .unwrap_or_else(|| format!("exit code {}", terminated.exit_code));
    let step = Step {
        name: name.to_owned(),
        state: result::StepState::Failed,
        cached: false,
        start_time: terminated.started_at.as_ref().map(|t| t.0.to_string()),
        completion_time: terminated.finished_at.as_ref().map(|t| t.0.to_string()),
        message: message.clone(),
    };
    Some((message, api_step(step)))
}

/// A step of the Job's result as the `BuildRun` records it, cut to the CRD's bounds.
fn api_step(step: Step) -> run_api::Step {
    let step = step.bounded();
    run_api::Step {
        name: step.name,
        state: match step.state {
            result::StepState::Running => StepState::Running,
            result::StepState::Succeeded => StepState::Succeeded,
            result::StepState::Failed => StepState::Failed,
        },
        cached: step.cached,
        start_time: step.start_time.and_then(|t| t.parse().ok()),
        completion_time: step.completion_time.and_then(|t| t.parse().ok()),
        message: step.message,
    }
}

/// A failure of the init container `fetch` or `plan`, with that step.
fn init_failed(reason: Reason, message: String, step: run_api::Step) -> Observed {
    Observed::Finished(Box::new(BuildRunStatus {
        phase: Some(Phase::Failed),
        reason: Some(reason),
        message: Some(message),
        steps: vec![step.clone()],
        failed_step: Some(step),
        ..BuildRunStatus::default()
    }))
}

fn termination_message(pod: &Pod) -> Option<String> {
    pod.status
        .as_ref()?
        .container_statuses
        .as_ref()?
        .iter()
        .find(|s| s.name == "build")?
        .state
        .as_ref()?
        .terminated
        .as_ref()?
        .message
        .clone()
}

fn failed(reason: Reason, message: String) -> Observed {
    Observed::Finished(Box::new(BuildRunStatus {
        phase: Some(Phase::Failed),
        reason: Some(reason),
        message: Some(message),
        ..BuildRunStatus::default()
    }))
}

fn from_result(result: BuildResult) -> Observed {
    let extra = result.steps.len().saturating_sub(run_api::MAX_STEPS);
    let omitted = i64::from(result.omitted_steps).saturating_add(i64::try_from(extra).unwrap_or(0));
    let mut status = BuildRunStatus {
        steps: result.steps.into_iter().skip(extra).map(api_step).collect(),
        omitted_steps: (omitted > 0).then_some(omitted),
        failed_step: result.failed_step.map(api_step),
        message: (!result.message.is_empty()).then_some(result.message),
        tags: result.tags,
        image_digest: result.digest,
        plan_digest: result.plan_digest.filter(|d| result::is_digest(d)),
        plan_source: result.plan_source.map(|p| match p {
            result::PlanSource::Generated => PlanSource::Generated,
            result::PlanSource::None => PlanSource::None,
        }),
        base_images: result.base_images,
        exposed_ports: result.exposed_ports,
        phase_durations: result
            .phases
            .iter()
            .map(|(phase, secs)| (phase.clone(), format!("{secs:.1}s")))
            .collect(),
        cache_stats: result.cache.map(|c| CacheStats {
            total: c.total.into(),
            cached: c.cached.into(),
        }),
        ..BuildRunStatus::default()
    };
    match result.result {
        Outcome::Succeeded => status.phase = Some(Phase::Succeeded),
        Outcome::Failed => {
            status.phase = Some(Phase::Failed);
            status.reason = Some(match result.reason {
                Some(FailureReason::SourceFailed) => Reason::SourceFailed,
                Some(FailureReason::PlanFailed) => Reason::PlanFailed,
                Some(FailureReason::BuildFailed) | None => Reason::BuildFailed,
            });
        }
    }
    Observed::Finished(Box::new(status))
}

/// The `agent` planner's report, from the termination message of the init container `plan`.
/// Other planners write no report there.
fn plan_info(pod: Option<&Pod>) -> Option<Info> {
    let message = pod?
        .status
        .as_ref()?
        .init_container_statuses
        .as_ref()?
        .iter()
        .find(|s| s.name == "plan")?
        .state
        .as_ref()?
        .terminated
        .as_ref()?
        .message
        .as_deref()?;
    Info::decode(message).ok()
}

/// `info` as the `BuildRun` records it, cut to the CRD's bounds.
fn plan_report(info: Info) -> PlanReport {
    const TEXT: usize = 64;
    const NAMES: usize = 64;
    const NAME: usize = 256;
    let names = |names: Vec<String>| -> Vec<String> {
        names
            .into_iter()
            .filter(|n| n.chars().count() <= NAME)
            .take(NAMES)
            .collect()
    };
    let details = info.details.unwrap_or_default();
    PlanReport {
        dockerfile: info.source.map(|s| match s {
            plan::Source::Repository => DockerfileSource::Repository,
            plan::Source::Previous => DockerfileSource::Previous,
            plan::Source::Agent => DockerfileSource::Agent,
        }),
        stopped: info.reason.map(|r| match r {
            plan::Reason::ModelKeyMissing => PlanStop::ModelKeyMissing,
            plan::Reason::ModelFailed => PlanStop::ModelFailed,
            plan::Reason::NoAppFound => PlanStop::NoAppFound,
            plan::Reason::SeveralApps => PlanStop::SeveralApps,
            plan::Reason::NeedsBuildVariable => PlanStop::NeedsBuildVariable,
            plan::Reason::NeedsPrivateDependency => PlanStop::NeedsPrivateDependency,
            plan::Reason::UnsupportedPlatform => PlanStop::UnsupportedPlatform,
            plan::Reason::BudgetSpent => PlanStop::BudgetSpent,
            plan::Reason::BuildKeepsFailing => PlanStop::BuildKeepsFailing,
        }),
        detail: info.detail.map(|d| d.chars().take(1024).collect()),
        model_called: info.model_called,
        input_tokens: i64::try_from(info.input_tokens).unwrap_or(i64::MAX),
        output_tokens: i64::try_from(info.output_tokens).unwrap_or(i64::MAX),
        port: details.port.filter(|p| *p > 0).map(i32::from),
        language: details.language.chars().take(TEXT).collect(),
        version: details.version.chars().take(TEXT).collect(),
        build_variables: names(details.build_variables),
        runtime_variables: names(details.runtime_variables),
    }
}

/// Reads a run's progress or result from its Job and Pod.
pub(crate) fn observe(job: &Job, pod: Option<&Pod>) -> Observed {
    let info = plan_info(pod);
    match observe_job(job, pod, info.as_ref()) {
        Observed::Finished(mut status) => {
            status.plan = info.map(plan_report);
            Observed::Finished(status)
        }
        running @ Observed::Running(_) => running,
    }
}

fn observe_job(job: &Job, pod: Option<&Pod>, info: Option<&Info>) -> Observed {
    let pod_status = pod.and_then(|p| p.status.as_ref());
    let message = pod.and_then(termination_message);
    if job_condition(job, "Complete").is_some() {
        return match message.as_deref().map(BuildResult::decode) {
            Some(Ok(result)) => from_result(result),
            Some(Err(e)) => failed(Reason::InfraError, e.to_string()),
            None => failed(
                Reason::InfraError,
                "the Job completed but its Pod and result are gone".to_owned(),
            ),
        };
    }
    if let Some(reason) = job_condition(job, "Failed") {
        if reason == "DeadlineExceeded" {
            return failed(
                Reason::Timeout,
                "the build ran past its deadline".to_owned(),
            );
        }
        let init = pod_status.and_then(|s| s.init_container_statuses.as_ref());
        if let Some((e, step)) = terminated_with_error(init, "fetch") {
            return init_failed(Reason::SourceFailed, e, step);
        }
        if let Some((e, mut step)) = terminated_with_error(init, "plan") {
            let Some(detail) = info.and_then(|i| i.detail.clone()) else {
                return init_failed(Reason::PlanFailed, e, step);
            };
            step.message = detail.chars().take(result::MAX_STEP_TEXT).collect();
            return init_failed(Reason::PlanFailed, detail, step);
        }
        return match message.as_deref().map(BuildResult::decode) {
            Some(Ok(result)) => from_result(result),
            Some(Err(e)) => failed(Reason::InfraError, e.to_string()),
            None => failed(Reason::InfraError, format!("the Job failed: {reason}")),
        };
    }
    let building = pod_status
        .and_then(|s| s.container_statuses.as_ref())
        .and_then(|c| c.iter().find(|s| s.name == "build"))
        .and_then(|s| s.state.as_ref())
        .is_some_and(|s| s.running.is_some() || s.terminated.is_some());
    let planning = pod_status
        .and_then(|s| s.init_container_statuses.as_ref())
        .is_some_and(|c| {
            c.iter().any(|s| {
                s.state
                    .as_ref()
                    .is_some_and(|st| st.running.is_some() || st.terminated.is_some())
            })
        });
    Observed::Running(if building {
        Phase::Building
    } else if planning {
        Phase::Planning
    } else {
        Phase::Pending
    })
}

#[cfg(test)]
mod tests;
