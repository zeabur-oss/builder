const { spawnSync } = require("node:child_process");
const { join } = require("node:path");

const env = { ...process.env };
env.ZB_BUILD_SECRETS = env["INPUT_SECRETS-JSON"];
env.ZB_GITHUB_TOKEN = env["INPUT_GITHUB-TOKEN"];
delete env["INPUT_SECRETS-JSON"];
delete env["INPUT_GITHUB-TOKEN"];
const result = spawnSync(join(env.RUNNER_TEMP, "zeabur-builder-actions"),
  ["build", "--state", env.INPUT_STATE], { env, stdio: "inherit" });
if (result.error) throw result.error;
process.exitCode = result.status ?? 1;
