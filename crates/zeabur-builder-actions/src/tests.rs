use super::*;

fn plan(extra: &[&str]) -> Result<Cli, clap::Error> {
    let base = [
        "zeabur-builder-actions",
        "plan",
        "--job-image",
        "job",
        "--railpack-image",
        "railpack",
        "--railpack-frontend",
        "frontend",
    ];
    Cli::try_parse_from(base.iter().chain(extra))
}

/// A review is not a mode: `build-and-push.yml` passes a mode and cannot ask for one, and a
/// manifest's builder cannot be reviewed.
#[test]
fn review_is_a_flag_apart_from_mode_and_manifest() {
    assert!(plan(&["--review"]).is_ok());
    assert!(plan(&["--mode", "agent"]).is_ok());
    assert!(plan(&["--mode", "review"]).is_err());
    assert!(plan(&["--review", "--mode", "auto"]).is_err());
    assert!(plan(&["--review", "--manifest", "build.json"]).is_err());
}
