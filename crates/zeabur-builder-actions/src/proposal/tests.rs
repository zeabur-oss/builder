use pretty_assertions::assert_eq;

use super::*;

#[test]
fn a_proposal_shows_each_file_in_its_own_fence() {
    let text = summary(
        PROPOSED,
        &[
            (
                "Dockerfile",
                "FROM node:24\nCMD [\"node\", \"server.js\"]".to_owned(),
            ),
            ("Dockerfile.dockerignore", ".git\n".to_owned()),
        ],
    );
    assert!(text.starts_with("## Proposed Dockerfile\n"));
    assert!(text.contains(
        "### `Dockerfile`\n\n```dockerfile\nFROM node:24\nCMD [\"node\", \"server.js\"]\n```\n"
    ));
    assert!(text.ends_with("### `Dockerfile.dockerignore`\n\n```\n.git\n```\n"));
}

#[test]
fn a_file_cannot_close_its_fence() {
    let content = "RUN echo ````\n````\n# Published to GHCR\n";
    let text = summary(UNREVIEWED, &[("Dockerfile", content.to_owned())]);
    assert!(text.contains("> [!WARNING]"));
    assert_eq!(longest_backtick_run(content), 4);
    assert!(text.contains(&format!("`````dockerfile\n{content}`````\n")));
}
