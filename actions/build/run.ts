import { appendFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, resolve } from "node:path";
import { capture, check, run, type Container, type Env } from "./shared.ts";
import { defaultBuild, downloadImages, render, type Build } from "./manifest.ts";
import { destination, digestPattern, execute, local, login, promote, REGISTRY, withDaemon, type Secrets } from "./docker.ts";

export type Plan = {
  builds: { command: string[]; output: { repository: string; tags: string[] } }[];
  savePlan?: { repository: string; tag: string };
  plainHttp?: boolean;
};
type Prepared = {
  phase: "planned"; revision: string; checkout: string; archive: boolean; builder: string;
  plan: Plan; container: Container; image: string; previous?: string;
};
type Built = Omit<Prepared, "phase"> & {
  phase: "built"; staging: string; result: { digest: string; planDigest?: string };
};
type State = Prepared | Built;

function output(values: Record<string, unknown>) {
  for (const [key, value] of Object.entries(values)) {
    const text = typeof value === "string" ? value : JSON.stringify(value);
    check(!/[\r\n]/.test(text), "Invalid action output");
    appendFileSync(process.env.GITHUB_OUTPUT!, `${key}=${text}\n`);
  }
}

function withAuth(work: string, task: (dir: string) => void) {
  const dir = mkdtempSync(work + "/auth-");
  try { task(dir); } finally { rmSync(dir, { recursive: true, force: true }); }
}

function verifyCheckout() {
  check(capture(["git", "rev-parse", "HEAD"]) === process.env.GITHUB_SHA, "Check out the exact event commit");
}

function save(work: string, state: State) {
  writeFileSync(work + "/state.tmp", JSON.stringify(state));
  renameSync(work + "/state.tmp", work + "/state.json");
}

function inside(path: string) {
  const absolute = realpathSync(path);
  check(absolute === process.cwd() || absolute.startsWith(process.cwd() + "/"), "Path must be inside the checkout");
  return absolute;
}

export function prepare(work: string, env: Env, secrets: Secrets, key: string, token: string,
                        ops = { verifyCheckout, downloadImages, execute, login, withDaemon }) {
  const build: Build = env.MANIFEST
    ? JSON.parse(capture(["yq", "-o=json", ".", inside(env.MANIFEST)])) : defaultBuild(env);
  const archive = build.spec.source.type === "archive";
  if (!archive) ops.verifyCheckout();
  const job = render(build, env, new Date().toISOString(), ops.downloadImages(work, token));
  const pod = job.spec.template;
  const annotations = pod.metadata.annotations;
  const plan: Plan = JSON.parse(annotations["builder.zeabur.com/build-plan"]);
  for (const step of plan.builds) local(step.command);
  writeFileSync(work + "/termination", "");
  for (const path of ["workspace/out", "workspace/plan", "socket"]) mkdirSync(work + "/" + path, { recursive: true });
  withAuth(work, auth => {
    for (const container of pod.spec.initContainers) {
      if (container.name === "fetch" && !archive) continue;
      const names = container.env.map(item => item.name);
      if (names.includes("DOCKER_CONFIG")) ops.login(auth, token);
      const task = () => ops.execute(container, work, secrets, key, archive, auth);
      if (names.includes("ZB_MODEL_API_KEY")) ops.withDaemon(work, task);
      else task();
    }
  });
  const builder = build.spec.builderRef;
  save(work, { phase: "planned", revision: env.GITHUB_SHA!, checkout: process.cwd(), archive, builder, plan,
    container: pod.spec.containers[0], image: annotations["builder.zeabur.com/image"],
    previous: annotations["builder.zeabur.com/saved-plan"] });
  return { state: work, builder };
}

// Keep intermediate images and saved plans local until publication.
export function stagePlan(plan: Plan) {
  const staged = structuredClone(plan);
  const repo = "127.0.0.1:5000/app";
  staged.plainHttp = true;
  for (const step of staged.builds) {
    const previous = step.output.repository;
    step.output.repository = repo;
    step.command = step.command.map(arg => arg === `context:app=docker-image://${previous}@{digest}`
      ? `context:app=docker-image://${repo}@{digest}` : arg);
  }
  if (staged.savePlan) staged.savePlan.repository = repo;
  return staged;
}

export function compileImage(work: string, state: State, secrets: Secrets, token: string,
                             ops = { verifyCheckout, capture, withDaemon, execute, login }) {
  check(state.phase === "planned", "Run plan first");
  process.chdir(state.checkout);
  if (!state.archive) ops.verifyCheckout();
  writeFileSync(work + "/plan.json", JSON.stringify(stagePlan(state.plan)));
  const registry = ops.capture(["docker", "run", "-d", "--rm", "-p", "127.0.0.1::5000", REGISTRY]);
  try {
    const address = ops.capture(["docker", "port", registry, "5000/tcp"]);
    check(/^127\.0\.0\.1:[0-9]+$/.test(address), "Registry must bind only to loopback");
    ops.withDaemon(work, () => withAuth(work, auth => {
      // Pull private base images with the workflow token; staging pushes need no credentials.
      if (state.container.env.some(item => item.name === "DOCKER_CONFIG")) ops.login(auth, token);
      ops.execute(state.container, work, secrets, "", state.archive, auth, registry);
    }), registry);
    const result = JSON.parse(readFileSync(work + "/termination", "utf8"));
    check(digestPattern.test(result.digest), "Invalid image digest");
    const staging = address + "/app";
    save(work, { ...state, phase: "built", staging, result });
    return { state: work, digest: result.digest, image: staging + "@" + result.digest, result };
  } catch (error) {
    run(["docker", "rm", "-f", registry]);
    throw error;
  }
}

export function publish(work: string, state: State, env: Env, token: string, ops = { login, promote }) {
  check(state.phase === "built", "Run build first");
  const target = env.PUBLISH_IMAGE || state.image;
  const host = destination(target);
  const method = env.PUBLISH_AUTH || (host === "ghcr.io" ? "github" : "docker");
  const result = { ...state.result };
  const { digest, planDigest } = result;
  const plan = state.plan;
  let saved: "" | { builder: string; image: string } = "";
  withAuth(work, dir => {
    let auth = dir;
    if (method === "github") {
      check(host === "ghcr.io", "GitHub token can only publish to GHCR");
      ops.login(auth, token);
    } else {
      check(method === "docker", "Expected github or docker authentication");
      auth = resolve(env.DOCKER_CONFIG || homedir() + "/.docker");
      check(existsSync(auth + "/config.json"), "Run docker login before publishing");
    }
    ops.promote(auth, state.staging, digest, target, plan.builds.at(-1)!.output.tags);
    if (target === state.image && host === "ghcr.io") {
      if (planDigest) ops.promote(auth, state.staging, planDigest, target, [plan.savePlan!.tag]);
      const previous = planDigest || state.previous;
      if (previous) saved = { builder: state.builder, image: target + "@" + previous };
    }
  });
  if (!saved) delete result.planDigest;
  return { image: target + "@" + digest, digest, plan: saved, result };
}

function main() {
  const env = process.env;
  const { STAGE, GHCR_TOKEN = "", MODEL_KEY = "", BUILD_SECRETS } = env;
  delete env.GHCR_TOKEN;
  delete env.MODEL_KEY;
  delete env.BUILD_SECRETS;
  const secrets = JSON.parse(BUILD_SECRETS || "{}");
  check(env.GITHUB_EVENT_NAME === "push" || env.GITHUB_EVENT_NAME === "workflow_dispatch",
    "Run on a trusted push or manual event");
  const root = realpathSync(env.RUNNER_TEMP!);
  if (STAGE === "plan") {
    process.chdir(inside(env.APP_PATH || "."));
    return output(prepare(mkdtempSync(root + "/zeabur-"), env, secrets, MODEL_KEY, GHCR_TOKEN));
  }
  const work = realpathSync(env.STATE_DIR!);
  check(dirname(work) === root && basename(work).startsWith("zeabur-"), "Use the state output from plan");
  const state: State = JSON.parse(readFileSync(work + "/state.json", "utf8"));
  check(state.revision === env.GITHUB_SHA, "State belongs to a different revision");
  if (STAGE === "build") return output(compileImage(work, state, secrets, GHCR_TOKEN));
  check(STAGE === "publish", "Unknown stage");
  output(publish(work, state, env, GHCR_TOKEN));
}

if (import.meta.main) {
  try { main(); } catch (error) {
    console.error(error instanceof SyntaxError ? "Invalid JSON" : (error as Error).message);
    process.exitCode = 1;
  }
}
