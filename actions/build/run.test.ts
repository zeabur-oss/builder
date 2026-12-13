import assert from "node:assert/strict";
import { test } from "node:test";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { compileImage, prepare, publish, stagePlan, type Plan } from "./run.ts";
import { destination, promote } from "./docker.ts";

const image = "ghcr.io/acme/web";
const digest = "sha256:" + "a".repeat(64);
const planDigest = "sha256:" + "b".repeat(64);
const plan: Plan = {
  builds: [
    { command: [], output: { repository: image, tags: ["base"] } },
    { command: [`context:app=docker-image://${image}@{digest}`], output: { repository: image, tags: ["latest"] } },
  ],
  savePlan: { repository: image, tag: "plan" },
};

test("stage every image and plan without mutating the publish target", () => {
  const staged = stagePlan(plan);
  assert.equal(staged.plainHttp, true);
  assert.ok(!JSON.stringify(staged).includes(image));
  assert.equal(plan.savePlan?.repository, image);
  assert.equal(staged.savePlan?.repository, "127.0.0.1:5000/app");
  assert.equal(staged.builds[1].command[0], "context:app=docker-image://127.0.0.1:5000/app@{digest}");
});

test("publish the same image to GHCR and a second registry", t => {
  const work = mkdtempSync(tmpdir() + "/publish-");
  t.after(() => rmSync(work, { recursive: true }));
  const state = {
    phase: "built" as const, plan, image, builder: "railpack", staging: "127.0.0.1:5432/app",
    result: { digest, planDigest }, checkout: work, archive: false, revision: "rev",
    container: { name: "build", image: "job", command: [], env: [] },
  };
  const ops = { login: t.mock.fn(() => {}), promote: t.mock.fn((..._args: Parameters<typeof promote>) => {}) };
  const first = publish(work, state, {}, "token", ops);
  assert.deepEqual(first.plan, { builder: "railpack", image: image + "@" + planDigest });
  assert.deepEqual(ops.promote.mock.calls[1].arguments.slice(2), [planDigest, image, ["plan"]]);
  const env = { PUBLISH_IMAGE: "registry.example.com:5050/team/api", DOCKER_CONFIG: work };
  writeFileSync(work + "/config.json", "{}");
  const second = publish(work, state, env, "token", ops);
  assert.equal(second.image, env.PUBLISH_IMAGE + "@" + digest);
  assert.equal(second.plan, "");
  assert.ok(!("planDigest" in second.result));
  assert.throws(() => publish(work, state, { ...env, PUBLISH_AUTH: "github" }, "token", ops), /GitHub token/);
  assert.equal(ops.login.mock.callCount(), 1);
  assert.equal(ops.promote.mock.callCount(), 3);
});

test("reject invalid destinations and stop after a digest mismatch", () => {
  for (const ref of ["owner/repo", "foo.com/app:tag", "foo.com/app@digest", "-.com/app"])
    assert.throws(() => destination(ref));
  const calls: string[][] = [];
  assert.throws(() => promote("/auth", "127.0.0.1:5432/app", digest, image, ["one", "two"], args => {
    calls.push(args);
    return "other";
  }), /changed the digest/);
  assert.equal(calls.length, 2);
  assert.ok(calls[0].includes("127.0.0.1:5432/app@" + digest));
});

test("credentials stay out of state and the build never receives the model key", t => {
  const work = mkdtempSync(tmpdir() + "/state-");
  t.after(() => rmSync(work, { recursive: true }));
  const env = { MODE: "agent", PROVIDER: "openai", MODEL: "test", GITHUB_REPOSITORY_OWNER: "acme",
    GITHUB_REPOSITORY: "acme/web", GITHUB_RUN_ID: "123", GITHUB_REF: "refs/heads/main", GITHUB_SHA: "a".repeat(40) };
  const keys: string[] = [];
  const logins: string[] = [];
  const ops = {
    downloadImages: () => ({ "builder-job": "job", "builder-railpack": "railpack" }),
    withDaemon: (_dir: string, task: () => void) => task(),
    verifyCheckout() {},
    login(_dir: string, token: string) { logins.push(token); },
    execute(_container: unknown, _dir: string, _secrets: unknown, key: string) { keys.push(key); },
    capture: (args: string[]) => args[1] === "port" ? "127.0.0.1:5001" : "registry",
  };
  const secrets = { npm: { token: "sample-build-secret" } };
  const read = () => {
    const data = readFileSync(work + "/state.json", "utf8");
    assert.ok(!data.includes("sample-"));
    return JSON.parse(data);
  };
  prepare(work, env, secrets, "sample-api-key", "sample-token", ops);
  assert.equal(read().phase, "planned");
  writeFileSync(work + "/termination", JSON.stringify({ digest }));
  const before = logins.length;
  assert.equal(compileImage(work, read(), secrets, "sample-token", ops).image, "127.0.0.1:5001/app@" + digest);
  // The build pulls private GHCR base images with the workflow token.
  assert.deepEqual(logins.slice(before), ["sample-token"]);
  assert.deepEqual(keys, ["sample-api-key", ""]);
  assert.throws(() => compileImage(work, read(), secrets, "sample-token", ops), /Run plan first/);
});
