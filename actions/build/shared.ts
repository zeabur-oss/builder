import { spawnSync } from "node:child_process";
import { resolve } from "node:path";

export const ROOT = resolve(import.meta.dirname, "../..");
export type Env = Record<string, string | undefined>;
export type Container = {
  name: string;
  image: string;
  command: string[];
  args?: string[];
  env: { name: string; value?: string; valueFrom?: { secretKeyRef: { name: string; key: string } } }[];
};
export type Job = { spec: { template: {
  metadata: { annotations: Record<string, string> };
  spec: { initContainers: Container[]; containers: Container[] };
} } };

export function check(ok: unknown, message: string): asserts ok {
  if (!ok) throw new Error(message);
}

// Never interpolate credentials into a shell command or include arguments in errors.
export function capture(args: string[], input?: string, env: Env = process.env, stream = false): string {
  const result = spawnSync(args[0], args.slice(1), {
    input, env, encoding: "utf8", stdio: ["pipe", stream ? "inherit" : "pipe", "inherit"],
    maxBuffer: 16 * 1024 * 1024,
  });
  check(result.status === 0, `${args[0]} failed (${result.status ?? result.error?.message})`);
  return result.stdout?.trim() ?? "";
}

export function run(args: string[], input?: string, env?: Env) {
  capture(args, input, env, true);
}
