import { createHash } from "node:crypto";
import { readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { capture, check, ROOT, type Env, type Job } from "./shared.ts";

export const API = "builder.zeabur.com/v1alpha1";
const FRONTEND = "ghcr.io/railwayapp/railpack-frontend:v0.43.0@sha256:355ef61fae6f2551103cd8b10c710cb07167dd353d561f15c69b8d7ac1c676cc";

export type Build = {
  apiVersion: string;
  kind: string;
  metadata: { name: string; namespace?: string; uid?: string; annotations?: Record<string, string> };
  spec: {
    builderRef: string;
    source: {
      type: string;
      git?: { url: string; ref?: string; credentialsRef?: unknown; githubApp?: unknown };
      archive?: { digest: string };
      contextDir?: string;
      dockerfile?: string;
    };
    output?: { image?: string; pushSecretRef?: unknown; tagTemplate?: string; extraTags?: string[] };
    env?: { name: string; value?: string; valueFrom?: unknown }[];
  };
  status?: { plan: unknown };
};

type Images = Record<"builder-job" | "builder-railpack", string>;

// Only multi-platform indexes from the verified release are eligible.
export function releaseImages(digests: string): Images {
  const records = digests.split("\n").map(line => line.trim().split(/\s+/));
  function index(name: keyof Images) {
    const matches = records.filter(([image, platform]) => image === name && platform === "index");
    check(matches.length === 1 && matches[0].length === 3, `Expected one ${name} index`);
    const ref = matches[0][2];
    const prefix = `ghcr.io/zeabur-oss/${name}@sha256:`;
    check(ref.startsWith(prefix) && /^[0-9a-f]{64}$/.test(ref.slice(prefix.length)), `Invalid ${name} index`);
    return ref;
  }
  return { "builder-job": index("builder-job"), "builder-railpack": index("builder-railpack") };
}

export function downloadImages(folder: string, token: string): Images {
  const tag = "v" + capture(["yq", ".version", join(ROOT, "deploy/chart/Chart.yaml")]);
  const repo = "zeabur-oss/builder";
  const asset = join(folder, "digests.txt");
  const auth = { ...process.env, GH_TOKEN: token };
  capture(["gh", "release", "download", tag, "-R", repo, "-p", "digests.txt", "-O", asset], undefined, auth);
  capture(["gh", "release", "verify-asset", tag, asset, "-R", repo], undefined, auth);
  return releaseImages(readFileSync(asset, "utf8"));
}

type Schema = {
  nullable?: boolean;
  properties?: Record<string, Schema>;
  required?: string[];
  items?: Schema;
  maxItems?: number;
  minLength?: number;
  maxLength?: number;
  pattern?: string;
};

// Apply the generated CRD's field names, limits and path patterns before mounting anything.
function validate(value: unknown, schema: Schema, path = "spec") {
  if (value === null && schema.nullable) return;
  if (Array.isArray(value)) {
    check(schema.items && value.length <= (schema.maxItems ?? Infinity), `Invalid list at ${path}`);
    for (const item of value) validate(item, schema.items, path);
  } else if (value !== null && typeof value === "object") {
    const fields = schema.properties ?? {};
    for (const key of schema.required ?? []) check(Object.hasOwn(value, key), `Missing ${path}.${key}`);
    for (const [key, child] of Object.entries(value)) {
      check(Object.hasOwn(fields, key), `Unknown field ${path}.${key}`);
      validate(child, fields[key], `${path}.${key}`);
    }
  } else if (typeof value === "string") {
    const length = [...value].length;
    check(length >= (schema.minLength ?? 0) && length <= (schema.maxLength ?? Infinity), `Invalid length at ${path}`);
    if (schema.pattern) check(new RegExp(schema.pattern).test(value), `Invalid value at ${path}`);
  }
}

function builder(type: string, env: Env, images: Images) {
  if (type === "railpack") {
    return {
      type, railpack: { image: images["builder-railpack"] },
      frontend: { type: "gateway.v0", source: FRONTEND },
    };
  }
  const frontend = { type: "dockerfile.v0" };
  if (type === "agent") {
    const model = {
      provider: env.PROVIDER, model: env.MODEL,
      auth: { type: "apiKey", apiKey: { name: "model", key: "key" } },
    };
    return { type, frontend, agent: { image: images["builder-job"], model } };
  }
  check(type === "dockerfile", "Only the three chart ClusterBuilders are available");
  return { type, frontend };
}

export function render(build: Build, env: Env, created: string, images: Images): Job {
  check(build.apiVersion === API && build.kind === "Build", `Expected ${API} Build`);
  const { spec, metadata } = build;
  const schema = JSON.parse(capture([
    "yq", "-o=json", 'select(.spec.names.kind == "Build") | .spec.versions[0].schema.openAPIV3Schema.properties.spec',
    join(ROOT, "deploy/chart/crds/crds.yaml"),
  ]));
  validate(spec, schema);
  for (const field of ["triggers", "notify", "historyLimit", "concurrency", "suspend"]) {
    check(!(field in spec), `Configure ${field} on the caller workflow, not this one-run Build`);
  }
  const owner = env.GITHUB_REPOSITORY_OWNER!.toLowerCase();
  const { name } = metadata;
  check(typeof name === "string" && /^[a-z0-9]+(?:[._-][a-z0-9]+)*$/.test(name), "Invalid Build name");
  const namespace = metadata.namespace ??= owner;
  check(/^[a-z0-9]+(?:-[a-z0-9]+)*$/.test(namespace), "Invalid namespace");
  metadata.uid = createHash("sha256").update(`${env.GITHUB_REPOSITORY}/${namespace}/${name}`).digest("hex").slice(0, 32);
  check(!spec.output?.pushSecretRef, "GHCR uses github.token, remove output.pushSecretRef");
  const prefix = `ghcr.io/${owner}/`;
  const image = spec.output?.image || prefix + name;
  check(image.startsWith(prefix) && /^[a-z0-9]+(?:(?:[._/]|__|-+)[a-z0-9]+)*$/.test(image.slice(prefix.length)),
    "output.image must be an untagged GHCR repository of the caller's owner");

  const { source } = spec;
  let revision, ref;
  if (source.type === "git") {
    check(source.git && !("archive" in source), "Expected only a Git source");
    check(!source.git.credentialsRef && !source.git.githubApp, "Use actions/checkout for credentials");
    const gitRef = source.git.ref ?? "HEAD";
    const requested = gitRef === "HEAD" ? "refs/heads/" + env.DEFAULT_BRANCH : gitRef;
    check(requested === env.GITHUB_REF || requested === env.GITHUB_REF_NAME, "Git ref differs from this event");
    revision = env.GITHUB_SHA;
    ref = env.GITHUB_REF;
  } else {
    check(source.type === "archive" && source.archive && !("git" in source), "Expected git or archive source");
    check(namespace === owner, "Archive namespace must match the GHCR owner");
    revision = source.archive.digest;
  }
  const names = new Set<string>();
  for (const variable of spec.env ?? []) {
    check(!names.has(variable.name), "Duplicate build variable");
    names.add(variable.name);
    check(("value" in variable) !== ("valueFrom" in variable), "Choose exactly one of value or valueFrom");
  }
  if (env.PREVIOUS_PLAN) build.status = { plan: JSON.parse(env.PREVIOUS_PLAN) };
  const resource = {
    apiVersion: API, kind: "BuildRun", spec: { buildRef: name, revision, ref },
    metadata: {
      name: `${name.slice(0, 38)}-${env.GITHUB_RUN_ID}`, namespace,
      uid: env.GITHUB_RUN_ID, creationTimestamp: created,
    },
  };
  const payload = [build, resource, builder(spec.builderRef, env, images), image, images["builder-job"],
    `https://github.com/${env.GITHUB_REPOSITORY}`];
  return JSON.parse(capture([join(ROOT, "target/debug/examples/actions")], JSON.stringify(payload)));
}

export function defaultBuild(env: Env): Build {
  let mode = env.MODE || "auto";
  const dockerfile = statSync("Dockerfile", { throwIfNoEntry: false })?.isFile();
  // A root Dockerfile always wins, so the agent never calls a model for an app that has one.
  if (mode === "auto") mode = dockerfile ? "dockerfile" : "railpack";
  else if (mode === "agent" && dockerfile) mode = "dockerfile";
  const repo = env.GITHUB_REPOSITORY!.toLowerCase();
  return {
    apiVersion: API, kind: "Build", metadata: { name: "app" },
    spec: {
      source: { type: "git", git: { url: "https://github.com/" + repo, ref: env.GITHUB_REF } },
      builderRef: mode,
      output: { image: "ghcr.io/" + repo, tagTemplate: "{{.SHA}}", extraTags: ["latest"] },
    },
  };
}
