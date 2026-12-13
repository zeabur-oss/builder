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

    def test_automatic_mode_on_event_branch(self):
        self.env.update(GITHUB_REF="refs/heads/feature/a", GITHUB_REF_NAME="feature/a")
        for present, expected in ((True, "dockerfile"), (False, "railpack")):
            with patch("run.Path.is_file", return_value=present):
                self.build = run.default_build(self.env)
            self.assertEqual(self.build["spec"]["builderRef"], expected)
            output = self.render()[1]["builds"][-1]["output"]
            self.assertEqual(output["repository"], "ghcr.io/acme/app")
            self.assertEqual(output["tags"], [self.env["GITHUB_SHA"], "latest"])

    def test_staging_redirects_intermediate_image_and_plan(self):
        self.spec["builderRef"] = "railpack"
        plan = self.render()[1]
        staged = run.stage_plan(plan)
        self.assertTrue(staged["plainHttp"])
        self.assertNotIn("ghcr.io/acme/web", json.dumps(staged))
        self.assertEqual(staged["savePlan"]["repository"], run.LOCAL)
        self.assertEqual(plan["savePlan"]["repository"], "ghcr.io/acme/web")
        self.assertIn(f"context:app=docker-image://{run.LOCAL}@{{digest}}",
                      staged["builds"][1]["command"])

    @patch("run.output")
    @patch("run.login")
    @patch("run.promote")
    def test_publish_same_image_twice(self, promote, login, output):
        self.spec["builderRef"] = "railpack"
        plan = self.render()[1]
        digest = "sha256:" + "a" * 64
        saved = "sha256:" + "b" * 64
        state = dict(phase="built", staging="127.0.0.1:4021/app", image="ghcr.io/acme/web",
                     result=dict(digest=digest, planDigest=saved), plan=plan, builder="railpack")
        with run.tempfile.TemporaryDirectory() as folder:
            self.env.update(PUBLISH_AUTH="", PUBLISH_IMAGE="")
            run.publish(folder, state, self.env, "test-token")
            login.assert_called_once()
            self.assertEqual(promote.call_count, 2)
            self.assertEqual(promote.call_args.args[2:], (saved, state["image"], [plan["savePlan"]["tag"]]))
            self.assertEqual(output.call_args.kwargs["plan"]["image"], state["image"] + "@" + saved)

            target = "registry.example.com:5050/team/api"
            self.env.update(PUBLISH_IMAGE=target, DOCKER_CONFIG=folder)
            (run.Path(folder) / "config.json").write_text("{}")
            run.publish(folder, state, self.env, "test-token")
            login.assert_called_once()
            self.assertEqual(promote.call_count, 3)
            self.assertEqual(output.call_args.kwargs["image"], target + "@" + digest)
            self.assertEqual(output.call_args.kwargs["plan"], "")
            self.assertNotIn("planDigest", output.call_args.kwargs["result"])

            self.env.update(PUBLISH_AUTH="github")
            with self.assertRaisesRegex(ValueError, "GitHub token"):
                run.publish(folder, state, self.env, "test-token")
            login.assert_called_once()

    def test_promotion_rejects_digest_change_and_invalid_destinations(self):
        for target in ("owner/repo", "foo.com/app:tag", "foo.com/app@digest", "-.com/app"):
            with self.assertRaises(ValueError):
                run.destination(target)
        with patch("run.subprocess.run") as copy, patch("run.subprocess.check_output", return_value="other"):
            digest = "sha256:" + "a" * 64
            with self.assertRaisesRegex(ValueError, "changed the digest"):
                run.promote("/auth", "127.0.0.1:5432/app", digest, "ghcr.io/acme/web", ["one", "two"])
            copy.assert_called_once()
            self.assertIn("127.0.0.1:5432/app@" + digest, copy.call_args.args[0])

    @patch("run.verify_checkout")
    @patch("run.download_images", return_value={"builder-job": "job", "builder-railpack": "railpack"})
    @patch("run.daemon")
    @patch("run.execute")
    @patch("run.output")
    def test_stage_state_never_serializes_credentials(self, output, execute, daemon, images, verify):
        self.env["MODE"] = "agent"
        secrets = {"npm": {"token": "sample-build-secret"}}
        with run.tempfile.TemporaryDirectory() as directory:
            work = run.Path(directory)
            run.prepare(work, self.env, secrets, "sample-api-key", "sample-token")
            state = (work / "state.json").read_text()
            self.assertNotIn("sample-", state)
            state = json.loads(state)
            self.assertEqual(state["phase"], "planned")
            self.assertEqual(execute.call_args.args[3], "sample-api-key")
            result = {"digest": "sha256:" + "a" * 64}
            (work / "termination").write_text(json.dumps(result))
            with patch("run.subprocess.check_output", side_effect=["registry", "127.0.0.1:5001"]):
                run.compile_image(work, state, secrets)
            self.assertEqual(execute.call_args.args[3], "")
            self.assertEqual(execute.call_args.kwargs["registry"], "registry")
            self.assertEqual(output.call_args.kwargs["image"], "127.0.0.1:5001/app@" + result["digest"])
            self.assertNotIn("sample-", (work / "state.json").read_text())
            with self.assertRaisesRegex(ValueError, "Run plan first"):
                run.compile_image(work, state, secrets)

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
