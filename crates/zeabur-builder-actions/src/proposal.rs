//! The Dockerfile an `agent` run leaves. In `agent` mode the run publishes an image built from
//! it, which no one reviewed. In `review` mode it is a proposal for a pull request and the run
//! publishes nothing.
//!
//! The agent writes `Dockerfile` and, when the build needs its own ignore rules,
//! `Dockerfile.dockerignore` into the plan directory. Committed next to each other in the build
//! context, BuildKit reads them as they were trial-built, and the next run's root Dockerfile
//! selects the `dockerfile` builder ([`crate::manifest::builder_ref`]).

use std::fmt::Write as _;

/// The files of a proposal, as the agent names them.
pub(crate) const FILES: [&str; 2] = ["Dockerfile", "Dockerfile.dockerignore"];

/// Why `publish` refuses a review.
pub(crate) const NOT_PUBLISHED: &str = "a review proposes a Dockerfile and publishes nothing: \
     commit the plan's `dockerfile` output into the build context, then build it";

/// The summary of a review whose Dockerfile still builds.
pub(crate) const STILL_BUILDS: &str = "## Dockerfile review\n\n\
     The repository's Dockerfile still builds. Nothing to propose.\n";

/// The summary's opening for a review's proposal.
pub(crate) const PROPOSED: &str = "## Proposed Dockerfile\n\n\
     The repository's Dockerfile no longer builds, or it has none. The agent wrote and \
     trial-built this one. Nothing was published: review it and commit it to the build context.\n";

/// The summary's opening for an `agent` run, which publishes what the model wrote.
pub(crate) const UNREVIEWED: &str = "## Dockerfile written by the agent\n\n\
     > [!WARNING]\n\
     > This run publishes an image built from a Dockerfile no one reviewed. Use review mode \
     to get it as a pull request instead.\n";

/// The job summary of a proposal: each file in a code fence longer than any backtick run in
/// it, so a file cannot end the fence and inject Markdown.
pub(crate) fn summary(intro: &str, files: &[(&str, String)]) -> String {
    let mut text = intro.to_owned();
    for (name, content) in files {
        let fence = "`".repeat(longest_backtick_run(content).max(2) + 1);
        let language = if *name == "Dockerfile" {
            "dockerfile"
        } else {
            ""
        };
        write!(text, "\n### `{name}`\n\n{fence}{language}\n").unwrap_or_default();
        text.push_str(content);
        if !content.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&fence);
        text.push('\n');
    }
    text
}

fn longest_backtick_run(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

#[cfg(test)]
mod tests;
