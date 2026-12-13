import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { invocation } from "./docker.ts";
import { API, defaultBuild, releaseImages, render, type Build } from "./manifest.ts";
import type { Env } from "./shared.ts";

function fixture() {
  const env: Env = {
    GITHUB_REPOSITORY_OWNER: "Acme", GITHUB_REPOSITORY: "Acme/App",
    GITHUB_RUN_ID: "123", GITHUB_REF: "refs/heads/main", GITHUB_REF_NAME: "main",
    GITHUB_SHA: "a".repeat(40), DEFAULT_BRANCH: "main", PROVIDER: "openai", MODEL: "example",
  };
  const build: Build = {
    apiVersion: API, kind: "Build", metadata: { name: "web" },
    spec: {
      source: { type: "git", git: { url: "https://github.com/acme/app.git" }, contextDir: "services/api" },
      builderRef: "dockerfile",
    },
  };
  function job(input = build) {
    const images = { "builder-job": "job", "builder-railpack": "railpack" };
    const pod = render(input, env, "2026-12-13T12:00:00Z", images).spec.template;
    const plan = JSON.parse(pod.metadata.annotations["builder.zeabur.com/build-plan"]);
    return { pod: pod.spec, plan };
  }
  return { build, spec: build.spec, env, job };
}

test("accept only the two release indexes", () => {
  const job = "builder-job index  ghcr.io/zeabur-oss/builder-job@sha256:" + "a".repeat(64);
  const railpack = "builder-railpack index  ghcr.io/zeabur-oss/builder-railpack@sha256:" + "b".repeat(64);
  const valid = [job, railpack, job.replace("index", "linux/arm64")].join("\n");
  assert.equal(releaseImages(valid)["builder-job"], job.split(/\s+/)[2]);
  for (const invalid of [job, valid + "\n" + job, valid.replace("zeabur-oss", "other"), valid.replace("sha256:", "sha256:0")]) {
    assert.throws(() => releaseImages(invalid));
  }
});

test("monorepo paths, tags and secret references survive rendering", () => {
  const { spec, job } = fixture();
  spec.source.dockerfile = "docker/Prod";
  spec.output = { tagTemplate: "{{.BuildRun}}-{{.ShortSHA}}", extraTags: ["latest", "stable"] };
  spec.env = [{ name: "AUTH", valueFrom: { secretKeyRef: { name: "npm", key: "token" } } }];
  const { pod, plan } = job();
  const build = plan.builds[0];
  assert.deepEqual(build.output.tags, ["web-123-aaaaaaa", "latest", "stable"]);
  for (const arg of ["context=/workspace/src/services/api", "dockerfile=/workspace/src/services/api/docker",
    "filename=Prod", "id=AUTH,env=ZB_SECRET_AUTH"]) {
    assert.ok(build.command.includes(arg), arg);
  }
  const container = pod.containers[0];
  assert.throws(() => invocation(container, "/work", {}, "", false, "/auth"), /secret/);
  const token = "test-value-$(HOME)";
  const { values, args } = invocation(container, "/work", { npm: { token } }, "", false, "/auth");
  assert.equal(values.ZB_SECRET_AUTH, token);
  assert.ok(!JSON.stringify([plan, args]).includes(token));
});

test("Railpack sends build variables via the environment", () => {
  const { spec, job } = fixture();
  spec.builderRef = "railpack";
  spec.env = [{ name: "NODE_ENV", value: "production" }];
  const { pod, plan } = job();
  assert.deepEqual(plan.secretsHashEnv, ["ZB_SECRET_NODE_ENV"]);
  assert.equal(plan.nonRoot.plan, "/workspace/plan");
  assert.equal(plan.builds.length, 2);
  assert.deepEqual(plan.builds[1].output.tags, ["main-1797163200-aaaaaaa"]);
  const { args, values } = invocation(pod.initContainers[1], "/work", {}, "", false, "/auth");
  assert.ok(args.includes("/workspace/plan/railpack-info.json"));
  assert.ok(!args.join(" ").includes("production"));
  assert.equal(values.ZB_SECRET_NODE_ENV, "production");
});

test("only the agent planner receives the model key", () => {
  const { spec, job } = fixture();
  spec.builderRef = "agent";
  const { pod, plan } = job();
  const init = pod.initContainers[1];
  assert.throws(() => invocation(init, "/work", {}, "", false, "/auth"), /model-key/);
  const { args, values } = invocation(init, "/work", {}, "secret", false, "/auth");
  assert.equal(values.ZB_MODEL_API_KEY, "secret");
  assert.ok(!args.includes("--tlsdir"));
  assert.ok(!("ZB_MODEL_API_KEY" in invocation(pod.containers[0], "/work", {}, "secret", false, "/auth").values));
  assert.ok(plan.savePlan);
});

test("reuse a compatible plan unless a refresh or another builder is requested", () => {
  const { spec, job, env, build } = fixture();
  spec.builderRef = "railpack";
  const digest = "sha256:" + "a".repeat(64);
  env.PREVIOUS_PLAN = JSON.stringify({ builder: "railpack", image: "ghcr.io/acme/web@" + digest });
  const { pod, plan } = job();
  assert.ok(!plan.savePlan);
  assert.ok(pod.initContainers[1].command.includes(digest));
  build.metadata.annotations = { "builder.zeabur.com/plan": "fresh" };
  assert.ok(job().plan.savePlan);
  build.metadata.annotations = {};
  spec.builderRef = "agent";
  assert.ok(job().plan.savePlan);
});

test("automatic and agent modes use a root Dockerfile on the event branch", () => {
  const { env, job } = fixture();
  env.GITHUB_REF = "refs/heads/feature/a";
  env.GITHUB_REF_NAME = "feature/a";
  const cwd = process.cwd();
  const dir = mkdtempSync(join(tmpdir(), "builder-test-"));
  try {
    process.chdir(dir);
    for (const mode of ["railpack", "dockerfile"]) {
      if (mode === "dockerfile") writeFileSync("Dockerfile", "FROM scratch\n");
      const build = defaultBuild(env);
      assert.equal(build.spec.builderRef, mode);
      const output = job(build).plan.builds.at(-1).output;
      assert.equal(output.repository, "ghcr.io/acme/app");
      assert.deepEqual(output.tags, [env.GITHUB_SHA, "latest"]);
    }
    env.MODE = "agent";
    assert.equal(defaultBuild(env).spec.builderRef, "dockerfile");
    rmSync("Dockerfile");
    assert.equal(defaultBuild(env).spec.builderRef, "agent");
  } finally {
    process.chdir(cwd);
    rmSync(dir, { recursive: true });
  }
});

test("archive sources use the namespace repository and source digest", () => {
  const { spec, job } = fixture();
  const digest = "sha256:" + "f".repeat(64);
  spec.source = { type: "archive", archive: { digest } };
  const { pod, plan } = job();
  assert.ok(pod.initContainers[0].command.includes(digest));
  assert.ok(pod.initContainers[0].command.includes("ghcr.io/acme/web/source"));
  assert.deepEqual(plan.builds[0].output.tags, ["archive-1797163200-fffffff"]);
});

test("reject unsafe paths, wrong refs, invalid variables and unsupported fields", () => {
  const { build, job, spec } = fixture();
  for (const delta of [
    { source: { ...spec.source, contextDir: "../etc" } },
    { source: { type: "git", git: { ref: "dev", url: "https://github.com/acme/app" } } },
    { env: [{ name: "INJECT;echo", value: "a" }] },
    { output: { image: "ghcr.io/other/web" } }, { unknown: "value" }, { historyLimit: 5 },
  ]) {
    assert.throws(() => job({ ...build, spec: { ...spec, ...delta } }), JSON.stringify(delta));
  }
});
