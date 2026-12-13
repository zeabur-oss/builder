//! The tags of one run, the same on Kubernetes and in CI.

use zeabur_builder_api::build::Build;
use zeabur_builder_api::build_run::BuildRun;
use zeabur_builder_core::tag::{self, TagError, TagInputs};

/// A ref without its `refs/heads/` or `refs/tags/` prefix.
#[must_use]
pub fn short_ref(git_ref: &str) -> &str {
    git_ref
        .strip_prefix("refs/heads/")
        .or_else(|| git_ref.strip_prefix("refs/tags/"))
        .unwrap_or(git_ref)
}

/// The `.Branch` of an archive source's tags.
pub const ARCHIVE_BRANCH: &str = "archive";

/// The tags of a run: the template's, then the extra ones. For an archive source, `.Branch` is
/// [`ARCHIVE_BRANCH`] and `.SHA` the digest's hexadecimal part.
///
/// # Errors
///
/// The template's error, if the first tag cannot be rendered.
pub fn tags(build: &Build, run: &BuildRun) -> Result<Vec<String>, TagError> {
    let output = build.spec.output.as_ref();
    let template = output
        .and_then(|o| o.tag_template.as_deref())
        .unwrap_or(tag::DEFAULT_TEMPLATE);
    let branch = build.spec.source.git().map_or(ARCHIVE_BRANCH, |git| {
        short_ref(run.spec.git_ref.as_deref().unwrap_or(&git.git_ref))
    });
    let sha = run
        .spec
        .revision
        .strip_prefix("sha256:")
        .unwrap_or(&run.spec.revision);
    let unix_time = run
        .metadata
        .creation_timestamp
        .as_ref()
        .map_or(0, |t| t.0.as_second());
    let first = tag::render(
        template,
        &TagInputs {
            branch,
            sha,
            unix_time,
            build_run: run.metadata.name.as_deref().unwrap_or_default(),
        },
    )?;
    let mut tags = vec![first];
    tags.extend(output.iter().flat_map(|o| o.extra_tags.iter().cloned()));
    Ok(tags)
}
