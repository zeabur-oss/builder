const { execFileSync } = require("node:child_process");

const id = process.env.STATE_registry;
if (id) {
  if (!/^[0-9a-f]{64}$/.test(id)) throw new Error("Invalid staging registry ID");
  const env = { ...process.env };
  delete env["INPUT_SECRETS-JSON"];
  delete env["INPUT_GITHUB-TOKEN"];
  const live = execFileSync("docker", ["ps", "-aq", "--no-trunc", "--filter", "id=" + id], { env });
  if (live.toString().trim() === id) {
    execFileSync("docker", ["rm", "-f", id], { env, stdio: "inherit" });
  }
}
