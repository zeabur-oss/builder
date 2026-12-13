use pretty_assertions::assert_eq;

use super::*;

fn event(git_ref: &str) -> Event {
    Event {
        repository: "acme/shop".to_owned(),
        owner: "acme".to_owned(),
        sha: "3e1a9c2d4f0b5a6c7d8e9f0a1b2c3d4e5f6a7b8c".to_owned(),
        git_ref: git_ref.to_owned(),
        default_branch: "main".to_owned(),
        run_id: "123".to_owned(),
        name: "push".to_owned(),
    }
}

#[test]
fn a_kept_state_uses_plain_snapshots_and_a_bounded_collector() {
    assert_eq!(
        buildkitd_toml(Some("127.0.0.1:5000"), true),
        "[registry.\"127.0.0.1:5000\"]\n  http = true\n\
         [worker.oci]\n  snapshotter = \"native\"\n  gc = true\n  [[worker.oci.gcpolicy]]\n    all = true\n    maxUsedSpace = \"2GB\"\n"
    );
    assert_eq!(buildkitd_toml(None, false), "");
    assert!(!buildkitd_toml(Some("127.0.0.1:5000"), false).contains("worker"));
}

#[test]
fn only_the_default_branch_saves_the_state() {
    assert!(saves(&event("refs/heads/main")));
    assert!(!saves(&event("refs/heads/feature")));
    assert!(!saves(&event("refs/tags/main")));
}
