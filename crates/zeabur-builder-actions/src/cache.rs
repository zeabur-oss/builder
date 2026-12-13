//! buildkitd's state between runner builds, kept as the cluster keeps it.
//!
//! On the cluster each namespace's buildkitd keeps `/var/lib/buildkit` on a volume, so every
//! build reuses its layers and its cache mounts (Railpack's package caches among them), and a
//! `gcpolicy` bounds its size. On a runner the plan action restores that directory from the
//! Actions cache, buildkitd runs on it with the same kind of policy, and after a build of the
//! default branch the build action saves it again. Other refs restore the default branch's state
//! but never save it, so a branch cannot change what the default branch reuses.
//!
//! The state travels as one tar file that a root container packs and unpacks with GNU tar
//! ([`TAR_OPTIONS`]), because buildkitd owns it as root and its files keep their owners, ACLs and
//! extended attributes, file capabilities among them. buildkitd uses the `native` snapshotter on a
//! runner: its snapshots are plain directories, with no overlay whiteouts to carry.

use std::fmt::Write as _;

use crate::manifest::Event;

/// The directory under `RUNNER_TEMP` buildkitd keeps its state in.
pub(crate) const STATE_DIR: &str = "zeabur-buildkit";
/// The file under `RUNNER_TEMP` the Actions cache restores and saves.
pub(crate) const ARCHIVE: &str = "zeabur-buildkit.tar";
/// How much state buildkitd keeps before its garbage collector frees the oldest records. The
/// Actions cache holds 10 GB per repository.
pub(crate) const MAX_USED_SPACE: &str = "2GB";

/// GNU tar options that keep numeric owners, ACLs and every extended attribute, so a step that
/// runs on a restored snapshot sees the files a cold build would.
pub(crate) const TAR_OPTIONS: [&str; 4] = [
    "--xattrs",
    "--xattrs-include=*",
    "--acls",
    "--numeric-owner",
];

/// `buildkitd.toml`: plain HTTP to the loopback registry if the build pushes to it, and for a
/// kept state the snapshotter and collector above.
pub(crate) fn buildkitd_toml(loopback: Option<&str>, kept: bool) -> String {
    let mut toml = String::new();
    if let Some(registry) = loopback {
        write!(toml, "[registry.\"{registry}\"]\n  http = true\n").unwrap_or_default();
    }
    if kept {
        write!(
            toml,
            "[worker.oci]\n  snapshotter = \"native\"\n  gc = true\n  [[worker.oci.gcpolicy]]\n    all = true\n    maxUsedSpace = \"{MAX_USED_SPACE}\"\n"
        )
        .unwrap_or_default();
    }
    toml
}

/// Whether the event's build may save the state that builds of the default branch restore.
pub(crate) fn saves(event: &Event) -> bool {
    event.git_ref == format!("refs/heads/{}", event.default_branch)
}

#[cfg(test)]
mod tests;
