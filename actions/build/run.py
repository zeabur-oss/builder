"""Run the controller's Job on a GitHub-hosted Linux runner rather than a kubelet."""
import copy
from contextlib import contextmanager, nullcontext
import datetime
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[2]
API = "builder.zeabur.com/v1alpha1"
FRONTEND = "ghcr.io/railwayapp/railpack-frontend:v0.43.0@sha256:355ef61fae6f2551103cd8b10c710cb07167dd353d561f15c69b8d7ac1c676cc"
BUILDKIT = "moby/buildkit:v0.34.2@sha256:c5f8862f52499773af85bc07695b2379ef08e8002352b0df2c4864c91d78dabe"


def check(ok, message):
    if not ok:
        raise ValueError(message)


def release_images(digests):
    """Only accept the two multi-platform indexes, never architecture-specific manifests."""
    images = {}
    for name in ("builder-job", "builder-railpack"):
        records = [line.split() for line in digests.splitlines() if line.split()[:2] == [name, "index"]]
        check(len(records) == 1 and len(records[0]) == 3, f"Expected one {name} index")
        image = records[0][2]
        check(re.fullmatch(rf"ghcr\.io/zeabur-oss/{name}@sha256:[0-9a-f]{{64}}", image),
              f"Invalid {name} index")
        images[name] = image
    return images


def download_images(folder, token):
    version = subprocess.check_output(["yq", ".version", ROOT / "deploy/chart/Chart.yaml"], text=True).strip()
    tag = "v" + version
    repo = "zeabur-oss/builder"
    asset = folder / "digests.txt"
    auth = {**os.environ, "GH_TOKEN": token}
    subprocess.run(["gh", "release", "download", tag, "-R", repo, "-p", asset.name, "-O", asset],
                   env=auth, check=True)
    subprocess.run(["gh", "release", "verify-asset", tag, asset, "-R", repo], env=auth, check=True)
    return release_images(asset.read_text())


def validate(value, schema, path="spec"):
    """Use the generated CRD's field names, limits and path patterns before mounting anything."""
    if value is None and schema.get("nullable"):
        return
    if isinstance(value, dict):
        fields = schema["properties"]
        for required in schema.get("required", []):
            check(required in value, f"Missing {path}.{required}")
        for key, child in value.items():
            check(key in fields, f"Unknown field {path}.{key}")
            validate(child, fields[key], f"{path}.{key}")
    elif isinstance(value, list):
        check(len(value) <= schema.get("maxItems", len(value)), f"Too many entries in {path}")
        for item in value:
            validate(item, schema["items"], path)
    elif isinstance(value, str):
        check(schema.get("minLength", 0) <= len(value) <= schema.get("maxLength", len(value)),
              f"Invalid length at {path}")
        if "pattern" in schema:
            check(re.fullmatch(schema["pattern"], value), f"Invalid value at {path}")


def builder(name, env, images):
    spec = {"type": name, "frontend": {"type": "dockerfile.v0"}}
    if name == "railpack":
        spec.update(railpack={"image": images["builder-railpack"]}, frontend={"type": "gateway.v0", "source": FRONTEND})
    elif name == "agent":
        spec["agent"] = {"image": images["builder-job"], "model": {
            "provider": env["PROVIDER"], "model": env["MODEL"],
            "auth": {"type": "apiKey", "apiKey": {"name": "model", "key": "key"}},
        }}
    else:
        check(name == "dockerfile", "Only the three chart ClusterBuilders are available")
    return spec


def render(build, env, created, images):
    check(build["apiVersion"] == API and build["kind"] == "Build", f"Expected {API} Build")
    spec = build["spec"]
    schema = json.loads(subprocess.check_output([
        "yq", "-o=json", 'select(.spec.names.kind == "Build") | .spec.versions[0].schema.openAPIV3Schema.properties.spec',
        ROOT / "deploy/chart/crds/crds.yaml"]))
    validate(spec, schema)
    for field in ("triggers", "notify", "historyLimit", "concurrency", "suspend"):
        check(field not in spec, f"Configure {field} on the caller workflow, not this one-run Build")
    owner = env["GITHUB_REPOSITORY_OWNER"].lower()
    meta = build["metadata"]
    name = meta["name"]
    check(re.fullmatch("[a-z0-9]+(?:[._-][a-z0-9]+)*", name), "Invalid Build name")
    ns = meta.setdefault("namespace", owner)
    check(re.fullmatch("[a-z0-9]+(?:-[a-z0-9]+)*", ns), "Invalid namespace")
    meta["uid"] = hashlib.sha256(f"{env['GITHUB_REPOSITORY']}/{ns}/{name}".encode()).hexdigest()[:32]
    output = spec.get("output") or {}
    check(not output.get("pushSecretRef"), "GHCR uses github.token, remove output.pushSecretRef")
    image = output.get("image") or f"ghcr.io/{owner}/{name}"
    check(re.fullmatch(rf"ghcr\.io/{re.escape(owner)}/[a-z0-9]+(?:(?:[._/]|__|-+)[a-z0-9]+)*", image),
          "output.image must be an untagged GHCR repository of the caller's owner")
    source = spec["source"]
    run = {"buildRef": name}
    if source["type"] == "git":
        check("archive" not in source, "Git source cannot contain archive")
        git = source["git"]
        check(not git.get("credentialsRef") and not git.get("githubApp"), "Use actions/checkout for credentials")
        ref = git.get("ref", "HEAD")
        if ref == "HEAD":
            ref = "refs/heads/" + env["DEFAULT_BRANCH"]
        check(ref in (env["GITHUB_REF"], env["GITHUB_REF_NAME"]), "Git ref differs from this event")
        run.update(revision=env["GITHUB_SHA"], ref=env["GITHUB_REF"])
    else:
        check(source["type"] == "archive" and "git" not in source, "Expected git or archive source")
        check(ns == owner, "Archive namespace must match the GHCR owner")
        run.update(revision=source["archive"]["digest"])
    names = set()
    for var in spec.get("env", []):
        check(var["name"] not in names, "Duplicate build variable")
        names.add(var["name"])
        check(("value" in var) != ("valueFrom" in var), "Choose exactly one of value or valueFrom")
    if env.get("PREVIOUS_PLAN"):
        build["status"] = {"plan": json.loads(env["PREVIOUS_PLAN"])}
    resource = {"apiVersion": API, "kind": "BuildRun", "spec": run, "metadata": {
        "name": f"{name[:38]}-{env['GITHUB_RUN_ID']}", "namespace": ns,
        "uid": env["GITHUB_RUN_ID"], "creationTimestamp": created,
    }}
    payload = [build, resource, builder(spec["builderRef"], env, images), image, images["builder-job"],
               f"https://github.com/{env['GITHUB_REPOSITORY']}"]
    return json.loads(subprocess.check_output([ROOT / "target/debug/examples/actions"],
                                             input=json.dumps(payload).encode()))


def local(command):
    # The shared Unix socket replaces the cluster's mTLS transport.
    if "--tlsdir" in command:
        index = command.index("--tlsdir")
        del command[index:index + 2]
    return command


def variables(container, secrets, key):
    values = {}
    for item in container["env"]:
        name = item["name"]
        if name == "ZB_MODEL_API_KEY":
            check(key, "Set model-key to run the agent")
            values[name] = key
        elif "value" in item:
            values[name] = item["value"]
        else:
            ref = item["valueFrom"]["secretKeyRef"]
            values[name] = secrets[ref["name"]][ref["key"]]
        check(isinstance(values[name], str), "Expected a string for each secret")
    return values


def execute(container, work, secrets, key, archive=False, *, auth=None, registry=None):
    values = variables(container, secrets, key)
    command = container["command"].copy()
    mounts = ["-v", f"{work}/workspace:/workspace", "-v", f"{work}/termination:/dev/termination-log"]
    if registry:
        mounts += ["--network", "container:" + registry]
    if not archive:
        mounts += ["-v", f"{Path.cwd()}:/workspace/src:ro"]
    if "DOCKER_CONFIG" in values:
        mounts += ["-v", f"{auth}:{values['DOCKER_CONFIG']}:ro"]
    if container["name"] == "build":
        mounts += ["-v", f"{work}/plan.json:{command[2]}:ro"]
    if container["name"] == "build" or "ZB_MODEL_API_KEY" in values:
        mounts += ["-v", f"{work}/socket:/run/buildkit"]
    args = local(container.get("args", []).copy())
    if args and args[0] == "railpack":
        # Expand Kubernetes $(VAR) references inside the container, never in the Docker CLI.
        args = args[:7]
        for name in values:
            if name.startswith("ZB_SECRET_"):
                command[2] = command[2].replace('"$@"\n', f'set -- "$@" --env "{name[10:]}=${name}"\n"$@"\n')
    flags = [arg for name in values for arg in ("-e", name)]
    subprocess.run(["docker", "run", "--rm", "--user", f"{os.getuid()}:{os.getgid()}",
                    "--entrypoint", command[0], *flags, *mounts, container["image"],
                    *command[1:], *args], env={**os.environ, **values}, check=True)


REGISTRY = "registry:3@sha256:478f5cb50b0be69cec368703677c25cfc92f69b47dc35ad0d79f797f461f00d2"
CRANE = "gcr.io/go-containerregistry/crane:v0.22.1@sha256:1f968817b95790bed063f71175aa6b8ff879fa17064020415f3e18bb6e6a36e1"
LOCAL = "127.0.0.1:5000/app"


def default_build(env):
    mode = env.get("MODE") or "auto"
    if mode == "auto":
        mode = "dockerfile" if Path("Dockerfile").is_file() else "railpack"
    repository = env["GITHUB_REPOSITORY"].lower()
    return {
        "apiVersion": API, "kind": "Build", "metadata": {"name": "app"},
        "spec": {
            "source": {"type": "git", "git": {"url": "https://github.com/" + repository, "ref": env["GITHUB_REF"]}},
            "builderRef": mode,
            "output": {"image": "ghcr.io/" + repository, "tagTemplate": "{{.SHA}}", "extraTags": ["latest"]},
        },
    }


def output(**values):
    with open(os.environ["GITHUB_OUTPUT"], "a") as stream:
        for key, value in values.items():
            if not isinstance(value, str):
                value = json.dumps(value, separators=(",", ":"))
            check(not re.search(r"[\r\n]", value), "Invalid action output")
            print(f"{key}={value}", file=stream)


def login(folder, token):
    check(token, "A GitHub token is required")
    subprocess.run(["docker", "--config", folder, "login", "ghcr.io", "-u",
                    os.environ["GITHUB_ACTOR"], "--password-stdin"], input=token.encode(), check=True)


@contextmanager
def daemon(work, registry=None):
    options = []
    if registry:
        config = work / "buildkitd.toml"
        config.write_text('[registry."127.0.0.1:5000"]\n  http = true\n')
        options = ["--network", "container:" + registry, "-v", f"{config}:/etc/buildkit/buildkitd.toml:ro"]
    container = subprocess.check_output([
        "docker", "run", "-d", "--privileged", *options, "-v", f"{work}/socket:/run/buildkit",
        BUILDKIT, "--group", str(os.getgid())], text=True).strip()
    try:
        for _ in range(30):
            if not subprocess.run(["docker", "exec", container, "buildctl", "debug", "workers"],
                                  stderr=subprocess.DEVNULL).returncode:
                break
            time.sleep(1)
        else:
            raise ValueError("BuildKit failed to start")
        yield
    finally:
        subprocess.run(["docker", "rm", "-f", container], check=True)


def verify_checkout():
    sha = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    check(sha == os.environ["GITHUB_SHA"], "Check out the exact event commit")


def prepare(work, env, secrets, key, token):
    if env.get("MANIFEST"):
        manifest = Path(env["MANIFEST"]).resolve()
        check(manifest.is_relative_to(Path.cwd()), "Build manifest must be inside the checkout")
        build = json.loads(subprocess.check_output(["yq", "-o=json", ".", manifest]))
    else:
        build = default_build(env)
    archive = build["spec"]["source"]["type"] == "archive"
    if not archive:
        verify_checkout()
    created = datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds")
    job = render(build, env, created, download_images(work, token))
    pod = job["spec"]["template"]
    annotations = pod["metadata"]["annotations"]
    plan = json.loads(annotations["builder.zeabur.com/build-plan"])
    for step in plan["builds"]:
        local(step["command"])
    (work / "termination").touch()
    (work / "workspace/out").mkdir(parents=True)
    (work / "workspace/plan").mkdir()
    (work / "socket").mkdir()
    with tempfile.TemporaryDirectory(dir=work) as auth:
        for container in pod["spec"]["initContainers"]:
            if container["name"] == "fetch" and not archive:
                continue
            names = {item["name"] for item in container["env"]}
            if "DOCKER_CONFIG" in names:
                login(auth, token)
            engine = daemon(work) if "ZB_MODEL_API_KEY" in names else nullcontext()
            with engine:
                execute(container, work, secrets, key, archive, auth=auth)
    builder_name = build["spec"]["builderRef"]
    state = {
        "phase": "planned", "revision": env["GITHUB_SHA"], "checkout": str(Path.cwd()),
        "archive": archive, "builder": builder_name, "plan": plan,
        "container": pod["spec"]["containers"][0], "image": annotations["builder.zeabur.com/image"],
        "previous": annotations.get("builder.zeabur.com/saved-plan"),
    }
    save(work, state)
    output(state=str(work), builder=builder_name)


def save(work, state):
    tmp = work / "state.tmp"
    tmp.write_text(json.dumps(state))
    tmp.replace(work / "state.json")


def stage_plan(plan):
    """Redirect every intermediate, not only the final tag, to the private loopback registry."""
    staged = copy.deepcopy(plan)
    staged["plainHttp"] = True
    for step in staged["builds"]:
        previous = step["output"]["repository"]
        step["output"]["repository"] = LOCAL
        step["command"] = [
            f"context:app=docker-image://{LOCAL}@{{digest}}"
            if arg == f"context:app=docker-image://{previous}@{{digest}}" else arg
            for arg in step["command"]
        ]
    if "savePlan" in staged:
        staged["savePlan"]["repository"] = LOCAL
    return staged


def compile_image(work, state, secrets):
    check(state["phase"] == "planned", "Run plan first")
    os.chdir(state["checkout"])
    if not state["archive"]:
        verify_checkout()
    (work / "plan.json").write_text(json.dumps(stage_plan(state["plan"])))
    registry = subprocess.check_output([
        "docker", "run", "-d", "--rm", "-p", "127.0.0.1::5000", REGISTRY,
    ], text=True).strip()
    try:
        address = subprocess.check_output(["docker", "port", registry, "5000/tcp"], text=True).strip()
        check(re.fullmatch(r"127\.0\.0\.1:[0-9]+", address), "Registry must bind only to loopback")
        with daemon(work, registry), tempfile.TemporaryDirectory(dir=work) as auth:
            execute(state["container"], work, secrets, "", state["archive"], auth=auth, registry=registry)
        result = json.loads((work / "termination").read_text())
        digest = result["digest"]
        check(re.fullmatch("sha256:[a-f0-9]{64}", digest), "Invalid image digest")
        state.update(phase="built", staging=address + "/app", registry=registry, result=result)
        save(work, state)
        output(state=str(work), digest=digest, image=state["staging"] + "@" + digest, result=result)
    except BaseException:
        subprocess.run(["docker", "rm", "-f", registry], check=False)
        raise


def destination(value):
    host, _, path = value.partition("/")
    label = r"[a-z0-9](?:[a-z0-9-]*[a-z0-9])?"
    check(("." in host or ":" in host or host == "localhost") and
          re.fullmatch(rf"{label}(?:\.{label})*(?::[0-9]+)?", host) and
          re.fullmatch(r"[a-z0-9]+(?:(?:[._/]|__|-+)[a-z0-9]+)*", path),
          "Expected a registry host and repository without a tag or digest")
    return host


def promote(auth, source, digest, target, tags):
    check(re.fullmatch("sha256:[a-f0-9]{64}", digest), "Invalid staging digest")
    check(re.fullmatch(r"127\.0\.0\.1:[0-9]+/app", source), "Invalid staging repository")
    crane = ["docker", "run", "--rm", "--network", "host", "--user", f"{os.getuid()}:{os.getgid()}",
             "-e", "HOME=/tmp", "-e", "DOCKER_CONFIG=/auth",
             "-v", f"{auth}:/auth:ro", CRANE]
    for tag in tags:
        check(re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9._-]{0,127}", tag), "Invalid publish tag")
        ref = f"{target}:{tag}"
        subprocess.run([*crane, "copy", source + "@" + digest, ref], check=True)
        actual = subprocess.check_output([*crane, "digest", ref], text=True).strip()
        check(actual == digest, f"Registry changed the digest of {ref}")


def publish(work, state, env, token):
    check(state["phase"] == "built", "Run build first")
    target = env.get("PUBLISH_IMAGE") or state["image"]
    host = destination(target)
    method = env.get("PUBLISH_AUTH") or ("github" if host == "ghcr.io" else "docker")
    result = state["result"]
    digest = result["digest"]
    plan = state["plan"]
    saved = ""
    with tempfile.TemporaryDirectory(dir=work) as folder:
        if method == "github":
            check(host == "ghcr.io", "GitHub token can only publish to GHCR")
            auth = Path(folder)
            login(auth, token)
        else:
            check(method == "docker", "Expected github or docker authentication")
            auth = Path(env.get("DOCKER_CONFIG") or Path.home() / ".docker").resolve()
            check((auth / "config.json").is_file(), "Run docker login before publishing")
        promote(auth, state["staging"], digest, target, plan["builds"][-1]["output"]["tags"])
        if target == state["image"] and host == "ghcr.io":
            if result.get("planDigest"):
                promote(auth, state["staging"], result["planDigest"], target, [plan["savePlan"]["tag"]])
            previous = result.get("planDigest") or state["previous"]
            if previous:
                saved = {"builder": state["builder"], "image": target + "@" + previous}
    if not saved:
        result = {k: v for k, v in result.items() if k != "planDigest"}
    output(image=target + "@" + digest, digest=digest, plan=saved, result=result)


def main():
    env = os.environ
    stage = env.get("STAGE") or "all"
    check(stage in ("all", "plan", "build", "publish"), "Unknown stage")
    token = env.pop("GHCR_TOKEN", "")
    key = env.pop("MODEL_KEY", "")
    secrets = json.loads(env.pop("BUILD_SECRETS", "") or "{}")
    check(env["GITHUB_EVENT_NAME"] in ("push", "workflow_dispatch"), "Run on a trusted push or manual event")
    root = Path(env["RUNNER_TEMP"]).resolve()
    if stage in ("plan", "all"):
        workspace = Path.cwd()
        app = (workspace / (env.get("APP_PATH") or ".")).resolve()
        check(app.is_relative_to(workspace), "APP_PATH must be in the workspace")
        os.chdir(app)
        work = Path(tempfile.mkdtemp(prefix="zeabur-", dir=root))
        prepare(work, env, secrets, key, token)
    else:
        work = Path(env["STATE_DIR"]).resolve()
    check(work.parent == root and work.name.startswith("zeabur-"), "Use the state output from plan")
    state = json.loads((work / "state.json").read_text())
    check(state["revision"] == env["GITHUB_SHA"], "State belongs to a different revision")
    if stage in ("build", "all"):
        compile_image(work, state, secrets)
    if stage in ("publish", "all"):
        publish(work, state, env, token)


if __name__ == "__main__":
    try:
        main()
    except (KeyError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
