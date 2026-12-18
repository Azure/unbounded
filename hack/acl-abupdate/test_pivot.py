# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

"""Drive the demo against fake Kubernetes, VM, front, and Nebraska endpoints."""

from __future__ import annotations

import contextlib
import io
import json
import shlex
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import centerpivot_e2e as e2e
import nebraska
import pivot
import pivot_demo as demo
from errors import StepError


class DemoTest(unittest.TestCase):
    def setUp(self) -> None:
        self.stack = contextlib.ExitStack()
        self.addCleanup(self.stack.close)
        self.root = Path(self.stack.enter_context(tempfile.TemporaryDirectory()))
        for key, value in {"STATE": self.root, "STATE_FILE": self.root / "e2e.json", "BUILD": self.root / "build",
                           "RUNS": self.root / "runs", "TLS_DIR": self.root / "tls"}.items():
            self.patch(e2e, key, value)
        e2e.BUILD.mkdir()
        update = {"version": "3.0.2", "baseVersion": "3.0.1", "filename": "acl.cosi", "size": 123,
                  "path": str(self.root / "image"), "sha384": "ff" * 48}
        Path(update["path"]).touch()
        self.env = e2e.E2E(e2e.cluster.ClusterSpec(), {"update": update, "nodes": {}, "configuration": {}})
        self.a, self.b = [vm.name for vm in self.env.vms]
        for name in (self.a, self.b):
            self.env.record["nodes"][name] = {"uid": f"uid-{name}", "annotations": {"example": "joined"}}
        self.env.record["cluster"] = self.env.spec.to_dict()
        self.env.save()
        self.env.cluster = mock.Mock(spec=e2e.cluster.Cluster)
        self.env.cluster.node.side_effect = lambda name: {"metadata": {"name": name, "uid": f"uid-{name}"}}
        self.env.nebraska = mock.Mock(spec=nebraska.Nebraska)
        self.env.nebraska.url = "http://127.0.0.1:1"
        self.env.nebraska.healthy.return_value = True
        self.env.kubectl = mock.Mock()
        self.env.kubectl_json = mock.Mock()
        self.stdout, self.stderr = io.StringIO(), io.StringIO()
        self.stack.enter_context(contextlib.redirect_stdout(self.stdout))
        self.stack.enter_context(contextlib.redirect_stderr(self.stderr))
        self.patch(demo, "environment", return_value=self.env)
        # A missing fake must fail before a host command, network call, or sleep.
        self.patch(e2e, "host_run", side_effect=AssertionError("unexpected host command"))
        self.patch(e2e.VM, "ssh", side_effect=AssertionError("unexpected SSH"))
        self.patch(demo.serve.Front, "start", autospec=True)
        self.patch(demo.serve.Front, "stop", autospec=True)

    def patch(self, obj, name, *args, **kwargs):
        return self.stack.enter_context(mock.patch.object(obj, name, *args, **kwargs))

    def app(self, version="3.0.2"):
        self.env.nebraska.request.return_value = {
            "id": "app", "groups": [{"id": "g", "channel_id": "c", "track": "e2e"}],
            "channels": [{"id": "c", "name": "demo", "package_id": "p", "package": {"version": version}}]}
        spec = e2e.center_pivot("https://bridge/v1/update", "app", e2e.SETTINGS)
        self.env.kubectl_json.return_value = {"data": {"policies.yaml": json.dumps({"policies": [spec]})}}
        self.env.policy_settings = mock.Mock(return_value=spec)
        return spec

    def held_machine(self, **fields):
        state = {"phase": "Held", "reason": "fallback", **fields}
        machine = {"metadata": {"uid": "machine-uid", "annotations": {e2e.STATE_ANNOTATION: json.dumps(state)}}}
        self.env.kubectl_json.return_value = machine
        return machine

    def test_confirmation_and_lifecycle(self):
        tty = self.patch(pivot.sys.stdin, "isatty", return_value=False)
        down, up, status = (self.patch(e2e, name) for name in ("remove_environment", "cmd_up", "cmd_status"))
        self.assertEqual(pivot.main(["status"]), 0)
        status.assert_called_once()
        for command, function in (("down", down), ("up", up)):
            self.assertEqual(pivot.main([command]), 1)
            function.assert_not_called()
            self.assertEqual(pivot.main([command, "--yes"]), 0)
            function.assert_called_once()
        tty.return_value = True
        with mock.patch("builtins.input", return_value=""):
            self.assertEqual(pivot.main(["down"]), 1)
        self.assertEqual(down.call_count, 1)
        with demo.serving(self.env):
            self.assertEqual(pivot.main(["down", "--yes"]), 1)
        self.assertEqual(down.call_count, 1)

    def test_missing_environment(self):
        e2e.STATE_FILE.unlink()
        self.assertEqual(pivot.main(["status"]), 0)
        self.assertIn("No environment", self.stdout.getvalue())

    def test_overlapping_mutations_refused(self):
        with pivot.exclusive_action():
            self.assertEqual(pivot.main(["disable"]), 1)
            self.assertEqual(pivot.main(["labels"]), 0)
        self.env.kubectl.assert_not_called()

    def test_menu_runs_the_selected_command_and_returns(self):
        with mock.patch("builtins.input", side_effect=["invalid", "Policy and nodes", "label", self.b, "track", "e2e", "0"]):
            self.assertEqual(pivot.main([]), 0)
        self.assertIn("Choose one of", self.stdout.getvalue())
        self.env.kubectl.assert_called_once_with("label", "node", self.b, "--overwrite", f"{e2e.PREFIX}/track=e2e")

    def test_menu_owns_front_until_quit(self):
        states = []
        def answer(_):
            states.append(bool(demo.front_record()))
            return ["Environment", "serve", "0"][len(states) - 1]
        with mock.patch("builtins.input", side_effect=answer):
            self.assertEqual(pivot.main([]), 0)
        self.assertEqual(states, [False, False, True])
        self.assertIsNone(demo.front_record())

    def test_labels_and_targets(self):
        for key in demo.LABELS:
            value = "my.app-v2" if key in ("track", "app") else "true"
            for text in (value, "-"):
                self.assertEqual(pivot.main(["label", "2", key, text]), 0)
                assignment = "-" if text == "-" else "=" + text
                self.env.kubectl.assert_called_with("label", "node", self.b, "--overwrite", demo.LABELS[key] + assignment)
        self.env.kubectl.reset_mock()
        for node, key, value in (("kind", "app", "acl"), ("1", "paused", "yes"), ("1", "app", "!"), ("1", "track", "x" * 64)):
            self.assertEqual(pivot.main(["label", node, key, value]), 1)
        self.env.kubectl.assert_not_called()

    def test_front_starts_only_a_new_database_and_publishes_its_log(self):
        self.env.nebraska.healthy.return_value = False
        with demo.serving(self.env) as owner:
            self.env.nebraska.start.assert_called_once_with(replace=False)
            other = demo.active_front(self.env)
            self.assertEqual(other.update_url, owner.update_url)
            with self.assertRaisesRegex(StepError, "already running"), demo.serving(self.env):
                pass
            row = {"time": "now", "client": "node", "status": 200, "request": "<request/>", "response": "<response/>"}
            owner._record_omaha(row)
            with owner.capture.open("a") as out:
                out.write('{"time":')
            self.assertEqual(other.omaha, [row])
            self.assertEqual(pivot.main(["omaha"]), 0)
            self.assertIn("<request/>", self.stdout.getvalue())
        self.assertIsNone(demo.front_record())
        with self.assertRaisesRegex(StepError, "start the front"):
            demo.active_front(self.env)
        self.assertEqual(demo.omaha_files(), [owner.capture])

    def test_front_failure_and_stale_record(self):
        (e2e.BUILD / e2e.FRONT_RECORD).write_text('{"capture":"old","port":2}')
        self.assertIsNone(demo.front_record())
        self.env.nebraska.healthy.return_value = False
        self.env.nebraska.start.side_effect = StepError("pod exists")
        with self.assertRaisesRegex(StepError, "pod exists"), demo.serving(self.env):
            pass
        self.assertIsNone(demo.front_record())
        demo.serve.Front.stop.assert_called_once()

    def test_start_without_replacing_does_not_remove_an_existing_pod(self):
        run = mock.Mock(return_value=e2e.subprocess.CompletedProcess([], 125, "", "name is in use"))
        server = nebraska.Nebraska(name="pod", port=12345, work_dir=self.root, run=run, log=lambda _: None)
        with self.assertRaisesRegex(StepError, "name is in use"):
            server.start(replace=False)
        run.assert_called_once()
        self.assertEqual(run.call_args.args[0][:3], ["podman", "pod", "create"])

    def test_omaha_reads_harness_artifacts_without_environment(self):
        e2e.STATE_FILE.unlink()
        self.assertEqual(pivot.main(["omaha"]), 0)
        path = e2e.RUNS / "timestamp" / "rolling" / "omaha.json"
        path.parent.mkdir(parents=True)
        rows = [{"time": "now", "status": 200, "request": text, "response": "ok", "client": "node"} for text in ("first", "last")]
        path.write_text(json.dumps(rows))
        self.assertEqual(pivot.main(["omaha", "--list"]), 0)
        self.assertEqual(pivot.main(["omaha", "--file", str(path), "--limit", "1"]), 0)
        self.assertIn("request: last", self.stdout.getvalue())
        self.assertNotIn("request: first", self.stdout.getvalue())
        path.write_text("{}")
        self.assertEqual(pivot.main(["omaha"]), 1)

    def test_presets_enable_and_reuse_app(self):
        self.env.policy_settings = mock.Mock(return_value={})
        self.env.nebraska.create_app.return_value = nebraska.App("app", "demo", "e2e", "g", "c", "p", "3.0.2")
        self.assertEqual(pivot.main(["enable", "rolling"]), 1, "a front must be running")
        self.env.nebraska.create_app.assert_not_called()
        with demo.serving(self.env) as front:
            apply = self.patch(self.env, "policy")
            allow = self.patch(self.env, "allow_sources")
            self.assertEqual(pivot.main(["enable", "rolling"]), 0)
            self.app()
            for preset in ("rebuild", "rolling"):
                self.assertEqual(pivot.main(["enable", preset]), 0)
                spec = apply.call_args.args[0]
                self.assertEqual(spec, e2e.center_pivot(front.update_url, "app", demo.PRESETS[preset]))
                self.assertFalse(e2e.budget_problem(spec))
            self.assertFalse(e2e.budget_problem(demo.PRESETS["paused"]))
            # Pausing changes only the slots, so an update under way keeps its deadlines.
            applied = apply.call_count
            self.assertEqual(pivot.main(["enable", "paused"]), 0)
            self.assertEqual(apply.call_count, applied)
            self.assertEqual(json.loads(json.loads(self.env.kubectl.call_args.args[-1])["data"]["policies.yaml"])["policies"][0]["maxUnavailable"], 0)
            self.env.nebraska.create_app.assert_called_once()
            self.env.nebraska.start.assert_not_called()
            allow.assert_called_with(front.update_url, ["app"])
            self.assertEqual(pivot.main(["disable"]), 0)
            self.assertEqual(json.loads(json.loads(self.env.kubectl.call_args.args[-1])["data"]["policies.yaml"])["policies"][0]["maxUnavailable"], 0)
            allow.assert_called_with(front.update_url, ["app"])

    def test_pausing_needs_no_serve(self):
        self.app()
        self.assertEqual(pivot.main(["enable", "paused"]), 0)
        self.assertEqual(json.loads(json.loads(self.env.kubectl.call_args.args[-1])["data"]["policies.yaml"])["policies"][0]["maxUnavailable"], 0)
        self.assertEqual(pivot.main(["enable", "rolling"]), 1, "a new source needs serve")
        self.assertIn("serve", self.stderr.getvalue())

    def test_channel_move_and_move_back(self):
        spec = self.app()
        app_info = self.env.nebraska.request.return_value
        packages = [{"id": "p", "version": "3.0.2", "arch": 1}]
        self.env.nebraska.request.side_effect = lambda _, url: {"packages": packages} if "packages?" in url else app_info
        self.env.nebraska.add_package.return_value = "later"
        with demo.serving(self.env):
            # No node can install the later version, so new slots must be closed first.
            self.assertEqual(pivot.main(["channel", "later"]), 1)
            self.assertIn("pause new slots first", self.stderr.getvalue())
            self.env.nebraska.point_channel.assert_not_called()
            spec["maxUnavailable"] = 0
            self.assertEqual(pivot.main(["channel", "later"]), 0)
            self.assertEqual(self.env.nebraska.add_package.call_args.kwargs["version"], "3.0.1002")
            app, package = self.env.nebraska.point_channel.call_args.args
            self.assertEqual((app.channel_id, app.name, package), ("c", "demo", "later"))
            app_info["channels"][0]["package"]["version"] = "3.0.1002"
            self.assertEqual(pivot.main(["channel", "later"]), 0)
            self.env.nebraska.point_channel.assert_called_once()
            self.assertEqual(pivot.main(["channel", "update"]), 0)
            self.assertEqual(self.env.nebraska.point_channel.call_args.args[1], "p")
            packages.clear()
            self.assertEqual(pivot.main(["channel", "update"]), 1)
            self.assertEqual(self.env.nebraska.point_channel.call_count, 2)

    def test_hold_removal_checks_scope_and_the_state_seen_at_confirmation(self):
        machine = self.held_machine(heldApp="app")
        self.patch(pivot.sys.stdin, "isatty", return_value=True)
        with mock.patch("builtins.input", return_value="no"):
            self.assertEqual(pivot.main(["clear-hold", "1"]), 1)
        self.assertIn("app app across policies", self.stdout.getvalue())
        self.env.kubectl.assert_not_called()
        self.assertEqual(pivot.main(["clear-hold", "1", "--yes"]), 0)
        args = self.env.kubectl.call_args.args
        self.assertEqual(args[:5], ("patch", "machine", self.a, "--type=json", "-p"))
        uid, state, removal = json.loads(args[-1])
        self.assertEqual(uid, {"op": "test", "path": "/metadata/uid", "value": "machine-uid"})
        self.assertEqual(state, {"op": "test", "path": "/metadata/annotations/centerpivot.unbounded-cloud.io~1state",
                                 "value": machine["metadata"]["annotations"][e2e.STATE_ANNOTATION]})
        self.assertEqual(removal, {"op": "remove", "path": state["path"]})
        self.env.kubectl.side_effect = StepError("state test failed")
        self.assertEqual(pivot.main(["clear-hold", "1", "--yes"]), 1, "a changed state must not be retried")
        self.assertEqual(self.env.kubectl.call_count, 2)

    def test_hold_cannot_discard_an_active_update_or_pending_work(self):
        for fields in ({"phase": "Idle"}, {"phase": "Staging"}, {"workloads": ["web"]},
                       {"grant": {}}, {"endGrant": {"server": "n"}}, {"confirm": {}}):
            self.held_machine(**fields)
            self.assertEqual(pivot.main(["clear-hold", "1", "--yes"]), 1, fields)
        for raw in ("", "[", "[]", "null", "{}"):
            self.env.kubectl_json.return_value = {"metadata": {"annotations": {e2e.STATE_ANNOTATION: raw}}}
            self.assertEqual(pivot.main(["clear-hold", "1", "--yes"]), 1, raw)
        self.env.kubectl.assert_not_called()

    def test_view_joins_real_sample_shapes_and_handles_missing_sources(self):
        spec = self.app()
        machine = self.held_machine(heldApp="app", endGrant={"server": "n"})
        machine["metadata"]["name"] = self.a
        request = '{"operation":"finalize"}'
        node = {"metadata": {"name": self.a, "annotations": {e2e.REQUEST_ANNOTATION: request,
                e2e.AGENT_INFO: '{"currentVersion":"3.0.1","machineId":"id-a"}'}}, "spec": {"taints": [{"key": e2e.UPDATING_TAINT}]}}
        site = {"spec": {"components": {"centerPivot": spec}}, "status": {"conditions": [
            {"type": "CenterPivotReady", "status": "False", "reason": "UpdatesHeld", "message": "fallback"}]}}
        objects = {("get", "nodes"): {"items": [node]}, ("get", "machines"): {"items": [machine]}, ("get", "site", e2e.SITE): site}
        self.env.kubectl_json.side_effect = lambda *args: objects.get(args)
        self.env.nebraska.instances.return_value = [{"id": "id-a", "application": {"version": "3.0.1", "status": nebraska.STATUS_ERROR}}]
        metrics = self.patch(self.env, "metrics", return_value=['centerpivot_updates_blocked{policy="e2e",reason="held"} 1'])
        self.assertEqual(pivot.main(["view"]), 0)
        output = self.stdout.getvalue()
        for expected in ("Held", "fallback", "updating taint: True", "app app (all policies)", "grant: endGrant", request,
                         "Node absent", "False UpdatesHeld", "held=1", "id-a acl-e2e-1  Error", "3.0.1"):
            self.assertIn(expected, output)
        site.pop("status")
        metrics.side_effect = StepError("metrics offline")
        self.env.nebraska.request.side_effect = StepError("Nebraska offline")
        self.assertEqual(pivot.main(["watch", "--count", "1"]), 0)
        for expected in ("CenterPivotReady: not reported", "unavailable: metrics offline", "unavailable: Nebraska offline"):
            self.assertIn(expected, self.stdout.getvalue())

    def test_older_node_without_agent_info_object(self):
        node = {"metadata": {"annotations": {e2e.AGENT_INFO: "null"}}}
        self.assertEqual(e2e.node_view(node, None)["version"], "")

    def test_watch_refreshes_only_as_often_as_requested(self):
        show = self.patch(demo, "show_view")
        sleep = self.patch(pivot.time, "sleep")
        self.assertEqual(pivot.main(["watch", "--count", "2", "--interval", "3"]), 0)
        self.assertEqual(show.call_count, 2)
        sleep.assert_called_once_with(3)
        with self.assertRaises(SystemExit):
            pivot.parser().parse_args(["watch", "--count", "0"])

    def test_recovery_uses_the_same_injections_as_the_walks(self):
        ssh = self.patch(e2e.VM, "ssh")
        for action in ("stop", "start"):
            self.assertEqual(pivot.main(["agent", "1", action]), 0)
        self.assertIn("mask --runtime --now trident-acl-agent", ssh.call_args_list[0].args[0])
        self.assertIn("unmask --runtime", ssh.call_args_list[1].args[0])
        self.assertIn("systemctl start", ssh.call_args_list[1].args[0])
        for action, expected in (("block", {"maxUnavailable": 0, "minAvailable": None}),
                                 ("release", {"maxUnavailable": None, "minAvailable": 1})):
            self.assertEqual(pivot.main(["budget", action]), 0)
            args = self.env.kubectl.call_args.args
            self.assertEqual(args[:5], ("-n", e2e.WORKLOAD_NAMESPACE, "patch", "pdb", e2e.WORKLOAD))
            self.assertEqual(json.loads(args[-1])["spec"], expected)

    def test_walk_prompts_before_reset_and_keeps_artifacts_on_cancel(self):
        reset = self.patch(e2e.Context, "reset")
        self.patch(pivot.sys.stdin, "isatty", return_value=True)
        with demo.serving(self.env), mock.patch("builtins.input", side_effect=["no", "yes", "q"]):
            self.assertEqual(pivot.main(["walk", "rolling"]), 1)
            reset.assert_not_called()
            self.assertEqual(pivot.main(["walk", "rolling"]), 1)
        reset.assert_called_once()
        result, = e2e.RUNS.glob("*/rolling/results.json")
        self.assertFalse(json.loads(result.read_text())[0]["ok"])
        self.assertTrue(result.with_name("omaha.json").exists())
        # The shared reset returns the Nodes' labels, so the walk changes nothing itself.
        self.env.kubectl.assert_not_called()

    def test_a_walk_resets_a_node_whose_node_is_gone(self):
        reset = self.patch(e2e.Context, "reset")
        self.env.cluster.node.side_effect = lambda name: None if name == self.a else {"metadata": {"uid": f"uid-{name}"}}
        with demo.serving(self.env), mock.patch.dict(e2e.SCENARIOS, {"example": ("fake", lambda ctx: ctx.expect(True, "ok"))}):
            self.assertEqual(pivot.main(["walk", "example", "--yes"]), 1)
            reset.assert_not_called()
            self.env.record["nodes"][self.a]["rebuilding"] = {"uid": f"uid-{self.a}"}
            self.assertEqual(pivot.main(["walk", "example", "--yes"]), 0)
        reset.assert_called_once()

    def test_completed_rebuild_can_be_reset_but_an_unknown_uid_cannot(self):
        vm = self.env.vms[0]
        self.patch(e2e.VM, "machines", return_value=["kube2"])
        self.patch(self.env, "load_centerpivot")
        node = {"metadata": {"name": self.a, "uid": "replacement", "labels": {e2e.CONFIG_VERSION_LABEL: "rebuilt"}}}
        other = {"metadata": {"uid": f"uid-{self.b}"}}
        self.env.cluster.node.side_effect = lambda n: node if n == self.a else other
        reset = self.patch(e2e.Context, "reset")
        with demo.serving(self.env), mock.patch.dict(e2e.SCENARIOS, {"example": ("fake", lambda ctx: ctx.expect(True, "ok"))}):
            self.assertEqual(pivot.main(["walk", "example", "--yes"]), 1)
            reset.assert_not_called()
            self.env.record["nodes"][self.a]["rebuilding"] = {"uid": f"uid-{self.a}"}
            self.env.after_rebuild(vm, "kube1")
            stored = json.loads(e2e.STATE_FILE.read_text())["nodes"][self.a]
            self.assertEqual(stored, {"uid": "replacement", "annotations": {"example": "joined"}})
            self.assertEqual(pivot.main(["walk", "example", "--yes"]), 0)
            reset.assert_called_once()
        node["metadata"]["labels"] = {}
        self.env.record["nodes"][self.a]["rebuilding"] = {"uid": "replacement"}
        with self.assertRaisesRegex(StepError, "hasn't registered with its rebuild"):
            self.env.after_rebuild(vm, "kube1")

    def test_registered_walks_prompt_before_the_actual_injections(self):
        # Run up to the third checkpoint. Time-sensitive waits and their injections must
        # already have happened together; the third prompt must still precede recovery.
        self.patch(e2e.time, "sleep")
        self.patch(e2e, "Monitor")
        for name, (_, run) in e2e.SCENARIOS.items():
            with self.subTest(scenario=name):
                ctx = mock.MagicMock()
                ctx.step.side_effect = [None, None, pivot.Canceled("pause")]
                ctx.a.name, ctx.b.name, ctx.target = self.a, self.b, "3.0.2"
                ctx.e2e.record = {"configuration": {}}
                ctx.wait.return_value = {"nodes": {self.a: {"request": '{"nodeUpdateId":"stage"}', "machineId": "ma"}}}
                if name == "status-repair":
                    ctx.wait.return_value["nodes"][self.a].update(phase="Staging", tainted=False)
                ctx.a.popen_abupdate.return_value.communicate.return_value = ("", None)
                with self.assertRaisesRegex(pivot.Canceled, "pause"):
                    run(ctx)
                self.assertEqual(ctx.step.call_count, 3)
                ctx.enable.assert_called_once()
                if name == "rolling":
                    held, unfinished = ctx.e2e.apply.call_args.args
                    self.assertTrue(held["spec"]["suspend"])
                    self.assertEqual(unfinished["spec"]["operationKind"], "HostPowerOn")
                    ctx.e2e.kubectl.assert_not_called()
                elif name == "status-repair":
                    ctx.a.stop_agent.assert_called_once()
                    ctx.a.start_agent.assert_called_once()
                    self.assertTrue(ctx.e2e.kubectl.call_args.args[-1].endswith("/update-status={"))
                elif name == "silent-agent":
                    ctx.a.stop_agent.assert_called_once()
                    ctx.label.assert_called_once_with(ctx.a, e2e.CANARY_LABEL)
                elif name == "blocked-drain":
                    ctx.e2e.drain_budget.assert_called_once_with(block=True)
                    ctx.label.assert_called_once_with(ctx.b, e2e.PAUSED_LABEL)
                elif name == "finalize-hold":
                    ctx.e2e.drain_budget.assert_has_calls([mock.call(block=True), mock.call(block=False)])
                    ctx.a.stop_agent.assert_called_once()
                    ctx.e2e.clear_hold.assert_not_called()
                elif name == "boot-failure":
                    ctx.a.popen_abupdate.assert_called_once_with("--json", "fail-next-boot", "--timeout", "1800")
                elif name == "rebuild":
                    number = ctx.e2e.publish_rebuild.return_value
                    ctx.e2e.rebuild.assert_has_calls([mock.call(ctx.b, number), mock.call(ctx.a, number)])
                    ctx.enable.assert_called_once_with(observe_rebuild=True, **e2e.REBUILD_SETTINGS)
                elif name == "next-grant":
                    ctx.e2e.nebraska.point_channel.assert_called_once_with(ctx.app, ctx.e2e.nebraska.add_package.return_value)

    def test_checkpoint_can_display_evidence_without_advancing(self):
        view = self.patch(demo, "show_view")
        omaha = self.patch(pivot, "show_omaha")
        with mock.patch("builtins.input", side_effect=["v", "o", ""]):
            pivot.checkpoint(self.env, "Inspect the rollout.", False)
        view.assert_called_once_with(self.env)
        omaha.assert_called_once()

    def test_through_the_operator_enable_waits_for_the_policy_and_disable_pauses(self):
        self.env.record["install"] = e2e.INSTALL_OPERATOR
        self.env.nebraska.create_app.return_value = nebraska.App("app", "demo", "e2e", "g", "c", "p", "3.0.2")
        with demo.serving(self.env) as front:
            apply = self.patch(self.env, "policy")
            allow = self.patch(self.env, "allow_sources")
            wait = self.patch(self.env, "wait_for_source")
            # After up, the Site names the placeholder app, so enable makes the demo app.
            self.env.policy_settings = mock.Mock(return_value=self.env.paused_policy())
            self.assertEqual(pivot.main(["enable", "paused"]), 0)
            self.env.nebraska.create_app.assert_called_once()
            wait.assert_called_with(front.update_url, "app")
            # Then enable reuses it, and waits for the operator to allow it again.
            self.app()
            self.assertEqual(pivot.main(["enable", "rolling"]), 0)
            self.assertEqual(apply.call_args.args[0], e2e.center_pivot(front.update_url, "app", demo.PRESETS["rolling"]))
            self.assertEqual(wait.call_count, 2)
            self.env.nebraska.create_app.assert_called_once()
            # Turning centerpivot off would uninstall it.
            self.assertEqual(pivot.main(["disable"]), 0)
            self.assertEqual(json.loads(json.loads(self.env.kubectl.call_args.args[-1])["data"]["policies.yaml"])["policies"][0]["maxUnavailable"], 0)
            self.assertIn("paused", self.stdout.getvalue())
        allow.assert_not_called()

    def test_without_a_demo_app(self):
        self.env.record["install"] = e2e.INSTALL_OPERATOR
        self.env.policy_settings = mock.Mock(return_value=self.env.paused_policy())
        site = {"spec": {"components": {"centerPivot": {"enabled": True}}}}
        objects = {("get", "nodes"): {"items": []}, ("get", "machines"): {"items": []}, ("get", "site", e2e.SITE): site}
        self.env.kubectl_json.side_effect = lambda *args: objects.get(args)
        self.patch(self.env, "metrics", return_value=[])
        self.assertEqual(pivot.main(["view"]), 0)
        self.assertIn("Nebraska: no demo app yet", self.stdout.getvalue())
        self.assertIn("CenterPivotReady: not reported yet", self.stdout.getvalue())
        self.env.nebraska.request.assert_not_called()
        with demo.serving(self.env):
            self.assertEqual(pivot.main(["channel", "later"]), 1)
        self.assertIn("no demo app yet", self.stderr.getvalue())

    def test_recover_brings_back_the_cluster_and_an_empty_nebraska(self):
        self.env.record["install"] = e2e.INSTALL_OPERATOR
        apply = self.patch(self.env, "policy")
        self.patch(pivot.sys.stdin, "isatty", return_value=False)
        self.assertEqual(pivot.main(["recover"]), 1, "it asks first")
        self.env.nebraska.start.assert_not_called()
        self.assertEqual(pivot.main(["recover", "--yes"]), 0)
        self.env.cluster.ensure.assert_called_once()
        self.env.nebraska.start.assert_called_once_with()
        apply.assert_called_once_with(self.env.paused_policy())

    def tmux(self, *, running: bool = False) -> list[list[str]]:
        """Fake tmux, recording its commands: each new pane gets the next ID."""
        calls: list[list[str]] = []

        def run(command, **_):
            calls.append(command)
            code = 0 if command[1] != "has-session" or running else 1
            return subprocess.CompletedProcess(command, code, f"%{len(calls)}\n", "")

        self.patch(pivot.subprocess, "run", side_effect=run)
        self.patch(pivot.shutil, "which", return_value="/usr/bin/tmux")
        return calls

    def test_demo_opens_one_tmux_session(self):
        calls = self.tmux()
        execvp = self.patch(pivot.os, "execvp")
        with mock.patch.dict(pivot.os.environ, {"CP_E2E_STATE_DIR": "/state dir", "HOME": "/home/me"}):
            self.assertEqual(pivot.main(["demo", "finalize-hold"]), 0)
        new = next(call for call in calls if call[1] == "new-session")
        main = shlex.split(new[-1])
        self.assertEqual(main[:2], ["env", "CP_E2E_STATE_DIR=/state dir"], "only the harness's settings are passed on")
        self.assertEqual(main[-3:], ["--wait-for-front", "walk", "finalize-hold"])
        self.assertEqual([shlex.split(call[-1])[-1] for call in calls if call[1] == "split-window"], ["serve", "watch"])
        self.assertEqual([call[-1] for call in calls if call[1] == "select-pane"], ["serve", "watch", "walk finalize-hold"])
        self.assertIn(["tmux", "set-option", "-w", "-t", "%2", "remain-on-exit", "on"], calls)
        # Without a terminal, it says how to attach.
        execvp.assert_not_called()
        self.assertIn("tmux attach -t centerpivot", self.stdout.getvalue())

    def test_demo_uses_a_serve_running_elsewhere(self):
        calls = self.tmux()
        with demo.serving(self.env):
            self.assertEqual(pivot.main(["demo"]), 0)
        self.assertEqual([shlex.split(call[-1])[-1] for call in calls if call[1] == "split-window"], ["watch"])
        self.assertEqual([call[-1] for call in calls if call[1] == "select-pane"], ["watch", "menu"])

    def test_demo_returns_to_a_running_session_and_stops_it(self):
        calls = self.tmux(running=True)
        self.assertEqual(pivot.main(["demo", "rolling"]), 0)
        self.assertFalse([call for call in calls if call[1] == "new-session"])
        self.assertIn("running already", self.stdout.getvalue())
        self.assertEqual(pivot.main(["demo", "stop"]), 0)
        self.assertEqual(calls[-1], ["tmux", "kill-session", "-t", "=centerpivot"])
        calls = self.tmux()
        self.assertEqual(pivot.main(["demo", "stop"]), 0)
        self.assertIn("No demo session", self.stdout.getvalue())
        self.assertFalse([call for call in calls if call[1] == "kill-session"])

    def test_demo_refusals(self):
        calls = self.tmux()
        self.assertEqual(pivot.main(["demo", "no-such-walk"]), 1)
        self.assertFalse([call for call in calls if call[1] == "new-session"])
        self.patch(pivot.shutil, "which", return_value=None)
        self.assertEqual(pivot.main(["demo"]), 1)
        self.assertIn("needs tmux", self.stderr.getvalue())

    def test_the_main_pane_waits_for_serve(self):
        sleep = self.patch(pivot.time, "sleep")
        answers = iter([None, StepError("starting"), {"capture": "c", "port": 1}])

        def record():
            answer = next(answers)
            if isinstance(answer, Exception):
                raise answer
            return answer

        self.patch(demo, "front_record", side_effect=record)
        status = self.patch(e2e, "cmd_status")
        self.assertEqual(pivot.main(["--wait-for-front", "status"]), 0)
        self.assertEqual(sleep.call_count, 2)
        status.assert_called_once()


if __name__ == "__main__":
    unittest.main()
