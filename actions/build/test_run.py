"""Run after building the actions example. No Docker or live credentials required."""
import json
import unittest
from unittest.mock import patch

import run


class BuildTests(unittest.TestCase):
    def setUp(self):
        self.env = dict(
            GITHUB_REPOSITORY_OWNER="Acme", GITHUB_REPOSITORY="Acme/App",
            GITHUB_RUN_ID="123", GITHUB_REF="refs/heads/main", GITHUB_REF_NAME="main",
            GITHUB_SHA="a" * 40, DEFAULT_BRANCH="main", PROVIDER="openai", MODEL="example",
        )
        self.spec = {
            "source": {"type": "git", "git": {"url": "https://github.com/acme/app.git"},
                       "contextDir": "services/api"},
            "builderRef": "dockerfile",
        }
        self.build = {"apiVersion": run.API, "kind": "Build", "metadata": {"name": "web"},
                      "spec": self.spec}

    def render(self):
        job = run.render(self.build, self.env, "2026-12-13T12:00:00Z",
                         {"builder-job": "job", "builder-railpack": "railpack"})
        pod = job["spec"]["template"]
        plan = json.loads(pod["metadata"]["annotations"]["builder.zeabur.com/build-plan"])
        return pod["spec"], plan

    def test_only_verified_release_indexes(self):
        job = "builder-job index  ghcr.io/zeabur-oss/builder-job@sha256:" + "a" * 64
        railpack = "builder-railpack index  ghcr.io/zeabur-oss/builder-railpack@sha256:" + "b" * 64
        valid = "\n".join([job, railpack, job.replace("index", "linux/arm64")])
        self.assertEqual(run.release_images(valid)["builder-job"], job.split()[2])
        for invalid in (job, valid + "\n" + job, valid.replace("zeabur-oss", "other"),
                        valid.replace("sha256:", "sha256:0")):
            with self.assertRaises(ValueError):
                run.release_images(invalid)

    def test_monorepo_tags_and_secrets(self):
        self.spec["source"]["dockerfile"] = "docker/Prod"
        self.spec["output"] = {"tagTemplate": "{{.BuildRun}}-{{.ShortSHA}}",
                               "extraTags": ["latest", "stable"]}
        self.spec["env"] = [{"name": "AUTH", "valueFrom": {
            "secretKeyRef": {"name": "npm", "key": "token"}}}]
        pod, plan = self.render()
        build = plan["builds"][0]
        self.assertEqual(build["output"]["tags"], ["web-123-aaaaaaa", "latest", "stable"])
        self.assertIn("context=/workspace/src/services/api", build["command"])
        self.assertIn("dockerfile=/workspace/src/services/api/docker", build["command"])
        self.assertIn("filename=Prod", build["command"])
        self.assertIn("id=AUTH,env=ZB_SECRET_AUTH", build["command"])
        container = pod["containers"][0]
        with self.assertRaises(KeyError):
            run.variables(container, {}, "")
        secret = "test-value-$(HOME)"
        values = run.variables(container, {"npm": {"token": secret}}, "")
        self.assertEqual(values["ZB_SECRET_AUTH"], secret)
        self.assertNotIn(secret, json.dumps(plan))

    def test_railpack(self):
        self.spec.update(builderRef="railpack", env=[{"name": "NODE_ENV", "value": "production"}])
        pod, plan = self.render()
        self.assertEqual(plan["secretsHashEnv"], ["ZB_SECRET_NODE_ENV"])
        self.assertEqual(plan["nonRoot"]["plan"], "/workspace/plan")
        self.assertEqual(len(plan["builds"]), 2)
        self.assertEqual(plan["builds"][1]["output"]["tags"], ["main-1797163200-aaaaaaa"])
        with patch("run.subprocess.run") as docker:
            run.execute(pod["initContainers"][1], run.Path("/tmp/work"), {}, "")
        args = docker.call_args.args[0]
        self.assertIn("/workspace/plan/railpack-info.json", args)
        self.assertNotIn("production", " ".join(args))
        self.assertEqual(docker.call_args.kwargs["env"]["ZB_SECRET_NODE_ENV"], "production")

    def test_agent_key_only_goes_to_the_planner(self):
        self.spec["builderRef"] = "agent"
        pod, plan = self.render()
        init = pod["initContainers"][1]
        with self.assertRaises(ValueError):
            run.variables(init, {}, "")
        self.assertEqual(run.variables(init, {}, "secret")["ZB_MODEL_API_KEY"], "secret")
        self.assertNotIn("ZB_MODEL_API_KEY", run.variables(pod["containers"][0], {}, "secret"))
        self.assertIn("savePlan", plan)
        self.assertNotIn("--tlsdir", run.local(init["args"]))

    def test_resume_and_refresh(self):
        self.spec["builderRef"] = "railpack"
        digest = "sha256:" + "a" * 64
        self.env["PREVIOUS_PLAN"] = json.dumps({"builder": "railpack", "image": "ghcr.io/acme/web@" + digest})
        pod, plan = self.render()
        self.assertNotIn("savePlan", plan)
        self.assertIn(digest, pod["initContainers"][1]["command"])
        self.build["metadata"]["annotations"] = {"builder.zeabur.com/plan": "fresh"}
        self.assertIn("savePlan", self.render()[1])
        self.build["metadata"]["annotations"] = {}
        self.spec["builderRef"] = "agent"
        self.assertIn("savePlan", self.render()[1])

    def test_archive(self):
        digest = "sha256:" + "f" * 64
        self.spec["source"] = {"type": "archive", "archive": {"digest": digest}}
        pod, plan = self.render()
        self.assertIn(digest, pod["initContainers"][0]["command"])
        self.assertIn("ghcr.io/acme/web/source", pod["initContainers"][0]["command"])
        self.assertEqual(plan["builds"][0]["output"]["tags"], ["archive-1797163200-fffffff"])

    def test_reject_unsafe_or_unsupported_fields(self):
        for delta in ({"source": {"contextDir": "../etc"}}, {"source": {"type": "git", "git": {"ref": "dev", "url": "https://github.com/acme/app"}}},
                      {"env": [{"name": "INJECT;echo", "value": "a"}]},
                      {"output": {"image": "ghcr.io/other/web"}}, {"unknown": "value"},
                      {"historyLimit": 5}):
            with self.subTest(spec=delta), self.assertRaises(ValueError):
                self.build["spec"] = {**self.spec, **delta}
                self.render()


if __name__ == "__main__":
    unittest.main()
