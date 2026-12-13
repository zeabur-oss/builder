use pretty_assertions::assert_eq;
use zeabur_builder_jobspec::steps::{Env, StepResult};

use super::*;

fn layout() -> Layout {
    Layout {
        workspace: PathBuf::from("/runner/zeabur-1/workspace"),
        source: PathBuf::from("/runner/app"),
        termination: PathBuf::from("/runner/zeabur-1/termination"),
        socket: PathBuf::from("/runner/zeabur-1/socket"),
        registry_auth: PathBuf::from("/runner/zeabur-1/auth"),
        build_plan: PathBuf::from("/runner/zeabur-1/build-plan"),
        user: "1001:118".to_owned(),
        network: Some("container:registry".to_owned()),
    }
}

fn step(command: Vec<Arg>, args: Vec<Arg>, env: Vec<Env>, mounts: Vec<Mount>) -> Step {
    Step {
        image: "planner".to_owned(),
        command,
        args,
        env,
        mounts,
        result: StepResult::File,
        resources: None,
    }
}

fn raw(text: &str) -> Arg {
    Arg::Raw(text.to_owned())
}

#[test]
fn values_reach_the_container_by_name_only() {
    let secrets = Secrets::from([(
        "npm".to_owned(),
        BTreeMap::from([("token".to_owned(), "sample-secret".to_owned())]),
    )]);
    let step = step(
        vec![raw("zeabur-builder-job"), raw("build")],
        vec![Arg::Value("$(HOME)".to_owned())],
        vec![
            Env {
                name: "HOME".to_owned(),
                value: EnvValue::Raw("/tmp".to_owned()),
            },
            Env {
                name: "ZB_SECRET_TOKEN".to_owned(),
                value: EnvValue::Secret {
                    name: "npm".to_owned(),
                    key: "token".to_owned(),
                },
            },
        ],
        vec![Mount::BuildkitSocket, Mount::RegistryAuth, Mount::BuildPlan],
    );
    let invocation = invocation(&step, &layout(), &secrets).unwrap();
    assert_eq!(
        invocation.env,
        [
            ("HOME".to_owned(), "/tmp".to_owned()),
            ("ZB_SECRET_TOKEN".to_owned(), "sample-secret".to_owned()),
        ]
    );
    let args = invocation.args.join(" ");
    assert!(!args.contains("sample-secret"));
    assert_eq!(
        args,
        "run --rm --user 1001:118 --read-only --tmpfs /tmp:exec --cap-drop ALL --security-opt \
         no-new-privileges --network container:registry -e HOME -e ZB_SECRET_TOKEN \
         -v /runner/zeabur-1/workspace:/workspace -v /runner/app:/workspace/src:ro \
         -v /runner/zeabur-1/termination:/dev/termination-log \
         -v /runner/zeabur-1/socket:/run/buildkit \
         -v /runner/zeabur-1/auth:/etc/zeabur-builder/registry:ro \
         -v /runner/zeabur-1/build-plan:/etc/zeabur-builder/build-plan:ro \
         --entrypoint zeabur-builder-job planner build $(HOME)"
    );
}

#[test]
fn a_missing_secret_or_a_cluster_only_mount_stops_the_step() {
    let secret = Env {
        name: "ZB_MODEL_API_KEY".to_owned(),
        value: EnvValue::Secret {
            name: "model".to_owned(),
            key: "key".to_owned(),
        },
    };
    let missing = step(vec![raw("agent")], Vec::new(), vec![secret], Vec::new());
    assert_eq!(
        invocation(&missing, &layout(), &Secrets::new()).unwrap_err(),
        DockerError::Secret {
            name: "model".to_owned(),
            key: "key".to_owned()
        }
    );
    for mount in [Mount::GitCredentials, Mount::BuildkitTls, Mount::ModelToken] {
        let step = step(vec![raw("x")], Vec::new(), Vec::new(), vec![mount]);
        assert_eq!(
            invocation(&step, &layout(), &Secrets::new()).unwrap_err(),
            DockerError::Mount(mount)
        );
    }
}

/// The wrapper expands `--env NAME=$ZB_SECRET_NAME` in the container, as the kubelet does in a
/// Pod. The value is in no argument.
#[test]
fn an_env_reference_is_expanded_by_the_container_s_shell() {
    let railpack = step(
        vec![raw("sh"), raw("-c"), raw("\"$@\""), raw("plan")],
        vec![
            raw("railpack"),
            Arg::Value("/workspace/src/a b".to_owned()),
            raw("--env"),
            Arg::Env {
                prefix: "NODE_ENV=".to_owned(),
                var: "ZB_SECRET_NODE_ENV".to_owned(),
            },
        ],
        Vec::new(),
        Vec::new(),
    );
    let args = invocation(&railpack, &layout(), &Secrets::new())
        .unwrap()
        .args;
    let at = args.iter().position(|a| a == "--entrypoint").unwrap();
    assert_eq!(
        args[at..],
        [
            "--entrypoint",
            "sh",
            "planner",
            "-c",
            "set -- \"${1}\" \"${2}\" \"${3}\" \"${4}\" \"${5}\" \"${6}\" \"${7}\" \"${8}${ZB_SECRET_NODE_ENV}\"\nexec \"$@\"\n",
            "zeabur",
            "sh",
            "-c",
            "\"$@\"",
            "plan",
            "railpack",
            "/workspace/src/a b",
            "--env",
            "NODE_ENV=",
        ]
    );
    // A shell runs the script as the container would: each argument stays one word, and the
    // value is expanded once, never evaluated.
    let print = step(
        vec![raw("printf"), raw("[%s]")],
        vec![
            Arg::Value("a b".to_owned()),
            Arg::Env {
                prefix: "NODE_ENV=".to_owned(),
                var: "ZB_SECRET_NODE_ENV".to_owned(),
            },
        ],
        Vec::new(),
        Vec::new(),
    );
    let args = invocation(&print, &layout(), &Secrets::new()).unwrap().args;
    let at = args.iter().position(|a| a == "planner").unwrap();
    let output = std::process::Command::new("sh")
        .args(&args[at + 1..])
        .env("ZB_SECRET_NODE_ENV", "production $(id) \"*\"")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "[a b][NODE_ENV=production $(id) \"*\"]"
    );

    let bad = step(
        vec![raw("x")],
        vec![Arg::Env {
            prefix: String::new(),
            var: "A;rm".to_owned(),
        }],
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(
        invocation(&bad, &layout(), &Secrets::new()).unwrap_err(),
        DockerError::Variable("A;rm".to_owned())
    );
}
