import { spawnSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { capture, check, run, type Container } from "./shared.ts";

const BUILDKIT = "moby/buildkit:v0.34.2@sha256:c5f8862f52499773af85bc07695b2379ef08e8002352b0df2c4864c91d78dabe";
const CRANE = "gcr.io/go-containerregistry/crane:v0.22.1@sha256:1f968817b95790bed063f71175aa6b8ff879fa17064020415f3e18bb6e6a36e1";
export const REGISTRY = "registry:3@sha256:478f5cb50b0be69cec368703677c25cfc92f69b47dc35ad0d79f797f461f00d2";
export const digestPattern = /^sha256:[a-f0-9]{64}$/;
const user = `${process.getuid!()}:${process.getgid!()}`;
export type Secrets = Record<string, Record<string, string>>;

export function local(command: string[]) {
  // The shared Unix socket replaces the cluster's mTLS transport.
  const index = command.indexOf("--tlsdir");
  if (index >= 0) command.splice(index, 2);
  return command;
}

export function invocation(container: Container, work: string, secrets: Secrets, key: string,
                           archive: boolean, auth: string, registry?: string) {
  const values: Record<string, string> = Object.create(null);
  for (const item of container.env) {
    const ref = item.valueFrom?.secretKeyRef;
    let value = ref ? secrets[ref.name]?.[ref.key] : item.value;
    if (item.name === "ZB_MODEL_API_KEY") {
      check(key, "Set model-key to run the agent");
      value = key;
    }
    check(typeof value === "string", "Missing or invalid secret");
    values[item.name] = value;
  }
  const command = [...container.command];
  const mounts = ["-v", `${work}/workspace:/workspace`, "-v", `${work}/termination:/dev/termination-log`];
  if (registry) mounts.push("--network", "container:" + registry);
  if (!archive) mounts.push("-v", `${process.cwd()}:/workspace/src:ro`);
  if (values.DOCKER_CONFIG) mounts.push("-v", `${auth}:${values.DOCKER_CONFIG}:ro`);
  if (container.name === "build") mounts.push("-v", `${work}/plan.json:${command[2]}:ro`);
  if (container.name === "build" || values.ZB_MODEL_API_KEY)
    mounts.push("-v", `${work}/socket:/run/buildkit`);
  const args = local([...(container.args ?? [])]);
  if (args[0] === "railpack") {
    // Expand Kubernetes references only inside the container.
    args.splice(7);
    for (const name of Object.keys(values)) {
      if (name.startsWith("ZB_SECRET_")) {
        check(/^[A-Za-z0-9_]+$/.test(name), "Invalid variable");
        command[2] = command[2].replace('"$@"\n', () =>
          `set -- "$@" --env "${name.slice(10)}=$${name}"\n"$@"\n`);
      }
    }
  }
  const flags = Object.keys(values).flatMap(name => ["-e", name]);
  return { args: ["docker", "run", "--rm", "--user", user, "--entrypoint", command[0], ...flags,
    ...mounts, container.image, ...command.slice(1), ...args], values };
}

export function execute(...params: Parameters<typeof invocation>) {
  const { args, values } = invocation(...params);
  run(args, undefined, { ...process.env, ...values });
}

export function login(folder: string, token: string) {
  check(token, "A GitHub token is required");
  run(["docker", "--config", folder, "login", "ghcr.io", "-u", process.env.GITHUB_ACTOR!, "--password-stdin"], token);
}

export function withDaemon(work: string, task: () => void, registry?: string) {
  const options: string[] = [];
  if (registry) {
    const config = work + "/buildkitd.toml";
    writeFileSync(config, '[registry."127.0.0.1:5000"]\n  http = true\n');
    options.push("--network", "container:" + registry, "-v", config + ":/etc/buildkit/buildkitd.toml:ro");
  }
  const id = capture(["docker", "run", "-d", "--privileged", ...options, "-v",
    work + "/socket:/run/buildkit", BUILDKIT, "--group", String(process.getgid!())]);
  try {
    for (let i = 0; i < 30; i++) {
      if (spawnSync("docker", ["exec", id, "buildctl", "debug", "workers"], { stdio: "ignore" }).status === 0)
        return task();
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 1000);
    }
    throw new Error("BuildKit failed to start");
  } finally {
    run(["docker", "rm", "-f", id]);
  }
}

export function destination(value: string) {
  const host = value.split("/")[0];
  const label = "[a-z0-9](?:[a-z0-9-]*[a-z0-9])?";
  check((host.includes(".") || host.includes(":") || host === "localhost") &&
    new RegExp(`^${label}(?:\\.${label})*(?::[0-9]+)?$`).test(host) &&
    /^[a-z0-9]+(?:(?:[._/]|__|-+)[a-z0-9]+)*$/.test(value.slice(host.length + 1)),
    "Expected a registry host and repository without a tag or digest");
  return host;
}

export function promote(auth: string, source: string, digest: string, target: string,
                        tags: string[], invoke = capture) {
  check(digestPattern.test(digest), "Invalid staging digest");
  check(/^127\.0\.0\.1:[0-9]+\/app$/.test(source), "Invalid staging repository");
  const crane = ["docker", "run", "--rm", "--network", "host", "--user", user,
    "-e", "HOME=/tmp", "-e", "DOCKER_CONFIG=/auth", "-v", auth + ":/auth:ro", CRANE];
  for (const tag of tags) {
    check(/^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$/.test(tag), "Invalid publish tag");
    const ref = target + ":" + tag;
    invoke([...crane, "copy", source + "@" + digest, ref]);
    check(invoke([...crane, "digest", ref]) === digest, "Registry changed the digest of " + ref);
  }
}
