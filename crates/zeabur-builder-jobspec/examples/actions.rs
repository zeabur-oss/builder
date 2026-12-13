//! Render the same Job as the controller for a GitHub-hosted runner.
//! The action supplies metadata and credentials separately from the app's Build.

use std::io;

use zeabur_builder_api::build::Build;
use zeabur_builder_api::build_run::BuildRun;
use zeabur_builder_api::cluster_builder::ClusterBuilderSpec;
use zeabur_builder_core::repo::RepoKey;
use zeabur_builder_jobspec::{GitAuth, JobInputs, JobMemory, Placement, job, run};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (build, run, builder, image, job_image, repository): (
        Build,
        BuildRun,
        ClusterBuilderSpec,
        String,
        String,
        String,
    ) = serde_json::from_reader(io::stdin().lock())?;
    if let Some(git) = build.spec.source.git()
        && RepoKey::parse(&git.url)? != RepoKey::parse(&repository)?
    {
        return Err("source.git.url must match the checked-out GitHub repository".into());
    }
    let tags = run::tags(&build, &run)?;
    let saved = run::reused_plan(&build, &image);
    let job = job(&JobInputs {
        build_run: &run,
        build: &build,
        builder_name: &build.spec.builder_ref,
        builder: &builder,
        image: &image,
        registry: "ghcr.io",
        registry_ca: None,
        registry_http: false,
        tags: &tags,
        buildkitd_addr: "unix:///run/buildkit/buildkitd.sock",
        job_image: &job_image,
        git_auth: GitAuth::Anonymous,
        buildkit_tls_secret: "",
        registry_auth_secret: "",
        deadline_seconds: 3600,
        ttl_seconds: 0,
        placement: &Placement::default(),
        memory: &JobMemory {
            request: "128Mi".to_owned(),
            limit: "512Mi".to_owned(),
        },
        saved_plan: saved.as_deref(),
    })?;
    serde_json::to_writer(io::stdout().lock(), &job)?;
    Ok(())
}
