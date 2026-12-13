use pretty_assertions::assert_eq;
use zeabur_builder_api::build::{EnvVar, EnvVarSource};

use super::*;

fn event() -> Event {
    Event {
        repository: "Acme/Shop".to_owned(),
        owner: "Acme".to_owned(),
        sha: "3e1a9c2d4f0b5a6c7d8e9f0a1b2c3d4e5f6a7b8c".to_owned(),
        git_ref: "refs/heads/main".to_owned(),
        default_branch: "main".to_owned(),
        run_id: "123".to_owned(),
        name: "push".to_owned(),
    }
}

fn manifest(spec: &str) -> Result<Build, ManifestError> {
    parse(&format!(
        r#"{{"apiVersion":"{API_VERSION}","kind":"Build","metadata":{{"name":"web"}},"spec":{spec}}}"#
    ))
}

const GIT: &str = r#""source":{"type":"git","git":{"url":"https://github.com/acme/shop"}}"#;

#[test]
fn a_root_dockerfile_wins_over_the_agent_and_auto() {
    assert_eq!(builder_ref(Mode::Agent, true), "dockerfile");
    assert_eq!(builder_ref(Mode::Agent, false), "agent");
    assert_eq!(builder_ref(Mode::Auto, true), "dockerfile");
    assert_eq!(builder_ref(Mode::Auto, false), "railpack");
    assert_eq!(builder_ref(Mode::Railpack, true), "railpack");
    assert_eq!(builder_ref(Mode::Dockerfile, false), "dockerfile");
}

#[test]
fn the_default_build_publishes_the_controller_s_default_tag_and_latest() {
    let event = event();
    let mut build = default_build(&event, "railpack");
    assert_eq!(check(&mut build, &event).unwrap(), "ghcr.io/acme/shop");
    let created = Timestamp::from_second(1_765_643_000).unwrap();
    let run = build_run(&build, &event, created);
    // `<branch>-<unix time>-<short SHA>`, as the cluster tags a Build without a template.
    assert_eq!(
        run::tags(&build, &run).unwrap(),
        ["main-1765643000-3e1a9c2", "latest"]
    );
    assert_eq!(run.metadata.name.as_deref(), Some("app-123"));
    assert_eq!(build.metadata.namespace.as_deref(), Some("acme"));
}

#[test]
fn a_manifest_builds_a_subdirectory_with_its_own_tags() {
    let event = event();
    let mut build = manifest(&format!(
        r#"{{{GIT},"builderRef":"dockerfile","output":{{"tagTemplate":"web-{{{{.ShortSHA}}}}","extraTags":["latest"]}}}}"#
    ))
    .unwrap();
    build.spec.source.context_dir = Some("apps/web".to_owned());
    assert_eq!(check(&mut build, &event).unwrap(), "ghcr.io/acme/web");
    let run = build_run(&build, &event, Timestamp::UNIX_EPOCH);
    assert_eq!(run::tags(&build, &run).unwrap(), ["web-3e1a9c2", "latest"]);
}

#[test]
fn refuses_what_the_workflow_or_actions_checkout_decides() {
    let event = event();
    let refuse = |spec: &str| {
        let mut build = manifest(spec).unwrap();
        check(&mut build, &event).unwrap_err()
    };
    assert_eq!(
        refuse(&format!(
            r#"{{{GIT},"builderRef":"dockerfile","suspend":true}}"#
        )),
        ManifestError::WorkflowField("suspend")
    );
    assert_eq!(
        refuse(&format!(
            r#"{{{GIT},"builderRef":"dockerfile","historyLimit":3}}"#
        )),
        ManifestError::WorkflowField("historyLimit")
    );
    assert_eq!(
        refuse(
            r#"{"source":{"type":"git","git":{"url":"https://github.com/other/repo"}},"builderRef":"dockerfile"}"#
        ),
        ManifestError::Url("Acme/Shop".to_owned())
    );
    assert_eq!(
        refuse(
            r#"{"source":{"type":"git","git":{"url":"https://github.com/acme/shop","ref":"release"}},"builderRef":"dockerfile"}"#
        ),
        ManifestError::Ref("refs/heads/main".to_owned())
    );
    assert_eq!(
        refuse(
            r#"{"source":{"type":"git","git":{"url":"https://github.com/acme/shop","credentialsRef":{"name":"git"}}},"builderRef":"dockerfile"}"#
        ),
        ManifestError::Credentials("source.git.credentialsRef")
    );
    assert!(matches!(
        manifest(r#"{"source":{"type":"archive","archive":{}},"builderRef":"dockerfile"}"#)
            .map(|mut b| check(&mut b, &event)),
        Ok(Err(ManifestError::Archive)) | Err(_)
    ));
}

#[test]
fn refuses_paths_images_tags_and_variables_outside_the_limits() {
    let event = event();
    for (path, field) in [
        ("../etc", "source.contextDir"),
        ("/abs", "source.contextDir"),
        ("a/../../b", "source.contextDir"),
    ] {
        let mut build = default_build(&event, "dockerfile");
        build.spec.source.context_dir = Some(path.to_owned());
        assert_eq!(
            check(&mut build, &event).unwrap_err(),
            ManifestError::Path(field)
        );
    }
    for image in [
        "ghcr.io/other/shop",
        "docker.io/acme/shop",
        "ghcr.io/acme/Shop",
        "ghcr.io/acme/shop:tag",
    ] {
        let mut build = default_build(&event, "dockerfile");
        build.spec.output.as_mut().unwrap().image = Some(image.to_owned());
        assert_eq!(
            check(&mut build, &event).unwrap_err(),
            ManifestError::Image("acme".to_owned()),
            "{image}"
        );
    }
    let mut build = default_build(&event, "dockerfile");
    build.spec.output.as_mut().unwrap().extra_tags = vec!["no spaces".to_owned()];
    assert_eq!(check(&mut build, &event).unwrap_err(), ManifestError::Tag);

    let variable = |name: &str| EnvVar {
        name: name.to_owned(),
        value: Some("v".to_owned()),
        value_from: None,
    };
    let mut build = default_build(&event, "dockerfile");
    build.spec.env = vec![variable("A"), variable("A")];
    assert_eq!(check(&mut build, &event).unwrap_err(), ManifestError::Env);
    build.spec.env = vec![variable("NOT-A-NAME")];
    assert_eq!(check(&mut build, &event).unwrap_err(), ManifestError::Env);
    build.spec.env = vec![EnvVar {
        name: "BOTH".to_owned(),
        value: Some("v".to_owned()),
        value_from: Some(EnvVarSource {
            secret_key_ref: SecretKeyRef {
                name: "s".to_owned(),
                key: "k".to_owned(),
            },
        }),
    }];
    assert_eq!(
        check(&mut build, &event).unwrap_err(),
        ManifestError::EnvValue("BOTH".to_owned())
    );
}

#[test]
fn only_a_build_manifest_of_this_api_is_read() {
    assert_eq!(
        parse(r#"{"apiVersion":"v1","kind":"Build"}"#).unwrap_err(),
        ManifestError::Kind
    );
    assert!(matches!(parse("not json"), Err(ManifestError::Parse(_))));
}

#[test]
fn the_agent_reads_its_key_from_the_model_secret() {
    let images = Images {
        job: "job".to_owned(),
        railpack: "railpack".to_owned(),
        railpack_frontend: "frontend".to_owned(),
    };
    assert_eq!(
        builder("agent", &images, None).unwrap_err(),
        ManifestError::Model
    );
    let model = Model {
        provider: "openai".to_owned(),
        model: "gpt".to_owned(),
    };
    let Planner::Agent { agent } = builder("agent", &images, Some(&model)).unwrap().planner else {
        panic!("expected the agent");
    };
    assert_eq!(agent.planner.image, "job");
    assert!(matches!(
        agent.model.auth,
        ModelAuth::ApiKey { api_key } if (api_key.name.as_str(), api_key.key.as_str()) == MODEL_SECRET
    ));
    let railpack = builder("railpack", &images, None).unwrap();
    assert!(matches!(
        railpack.frontend.kind,
        Frontend::Gateway { source } if source == "frontend"
    ));
    assert_eq!(
        builder("buildpacks", &images, None).unwrap_err(),
        ManifestError::Builder("buildpacks".to_owned())
    );
}
