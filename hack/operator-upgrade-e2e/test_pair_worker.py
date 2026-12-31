# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

import hashlib
import json
import os
from pathlib import Path
import tempfile
import tarfile
import unittest
from unittest.mock import patch

import pair_worker


class WorkerTest(unittest.TestCase):
    def test_join_reconciles_only_the_transient_disabled_default_proxy(self):
        site = {"spec": {"podCidrAssignments": [{"assignmentEnabled": False}]}}
        proxy = {"metadata": {"labels": {"app.kubernetes.io/name": "unbounded-net-kube-proxy",
                                         "unbounded-cloud.io/site": "default"}},
                 "status": {"desiredNumberScheduled": 0, "currentNumberScheduled": 0, "numberMisscheduled": 0},
                 "spec": {"template": {"spec": {"nodeSelector": {"unbounded-cloud.io/site": "default",
                                                                 "net.unbounded-cloud.io/kube-proxy": "managed"}}}}}
        with patch.object(pair_worker, "kubectl", side_effect=[json.dumps(site), json.dumps(proxy), ""]) as cmd:
            pair_worker.reconcile_default_proxy()
            self.assertEqual(cmd.call_args.args[:2], ("delete", "daemonset/unbounded-net-kube-proxy-default"))
            self.assertIn("--wait=true", cmd.call_args.args)
        with patch.object(pair_worker, "kubectl", side_effect=[json.dumps(site), ""]) as cmd:
            pair_worker.reconcile_default_proxy()
            self.assertNotIn("delete", str(cmd.call_args_list))
        for obj, change in ((site["spec"]["podCidrAssignments"][0], {"assignmentEnabled": True}),
                            (proxy["status"], {"currentNumberScheduled": 1}),
                            (proxy["metadata"]["labels"], {"unbounded-cloud.io/site": "cluster"})):
            with (patch.dict(obj, change), patch.object(pair_worker, "kubectl",
                  side_effect=[json.dumps(site), json.dumps(proxy)]) as cmd, self.assertRaises(RuntimeError)):
                pair_worker.reconcile_default_proxy()
            self.assertNotIn("delete", str(cmd.call_args_list))

    def test_guest_pool_uses_kubernetes_allocation_and_rejects_overlap(self):
        self.assertEqual(pair_worker.guest_pool("10.244.4.0/24"), "10.244.4.0/24")
        self.assertEqual(pair_worker.guest_pool("10.244.2.0/24", "10.244.5.0/24"), "10.244.2.0/24")
        for invalid in ("10.244.0.0/24", "10.244.1.0/24", "10.244.5.0/24",
                        "10.244.4.0/25", "10.245.4.0/24", ""):
            with self.subTest(invalid=invalid), self.assertRaises(RuntimeError):
                pair_worker.guest_pool(invalid, "10.244.5.0/24")

    def setUp(self):
        env = patch.dict(os.environ, PAIR_SOURCE="v0.30.0")
        env.start()
        self.addCleanup(env.stop)
        folder = tempfile.TemporaryDirectory(dir=Path(__file__).parent)
        self.addCleanup(folder.cleanup)
        self.config = Path(folder.name) / "config"
        self.config.write_text("original")
        self.root = Path(folder.name) / "verified"
        plan = {"releases": {}}
        for tag in ("v0.29.0", "v0.30.0"):
            (self.root / tag).mkdir(parents=True)
            binary = self.root / tag / "unbounded-agent-linux-amd64"
            binary.write_bytes(tag.encode())
            plan["releases"][tag] = {"assets": {binary.name: "sha256:" + hashlib.sha256(tag.encode()).hexdigest()}}
        manifest = self.root / "plan.json"
        manifest.write_text(json.dumps(plan))
        os.environ["PLAN_DIGEST"] = hashlib.sha256(manifest.read_bytes()).hexdigest()

    def test_refuse_modified_source_agent_before_bootstrap(self):
        (self.root / "v0.30.0" / "unbounded-agent-linux-amd64").write_bytes(b"other")
        with patch.object(pair_worker, "run") as run, self.assertRaisesRegex(ValueError, "digest mismatch"):
            pair_worker.bootstrap(self.root / "v0.30.0" / "cli", self.config, "https://172.18.0.2:6443", ["ssh", "vm"])
        self.assertFalse(run.called)

    def test_worker_receives_pinned_bootstrap_only_over_stdin(self):
        commands = []
        endpoint = "https://172.18.0.2:6443"
        url = "file:///home/ubuntu/pair-source-agent.tar.gz"
        script = f'#!/bin/bash\n  "ApiServer": "{endpoint}",\nexport AGENT_URL=\'{url}\'\n# private data'

        def run(*args, **kwargs):
            commands.append((args, kwargs))
            if "set-cluster" in args:
                copy = Path(args[args.index("--kubeconfig") + 1])
                self.assertNotEqual(copy, self.config)
                self.assertEqual(copy.read_text(), "original")
                if os.name == "posix":
                    self.assertEqual(copy.stat().st_mode & 0o077, 0)
                copy.write_text("rewritten")
            if "manual-bootstrap" in args:
                self.assertEqual(Path(args[args.index("--kubeconfig") + 1]).read_text(), "rewritten")
                return script
            if args[0] == "scp":
                self.assertEqual(args[-1], "ubuntu@192.168.100.10:/home/ubuntu/pair-source-agent.tar.gz")
                with tarfile.open(args[-2]) as archive:
                    self.assertEqual(archive.getnames(), ["unbounded-agent"])
                    self.assertEqual(archive.extractfile("unbounded-agent").read(), b"v0.29.0")
                self.archive_digest = hashlib.sha256(Path(args[-2]).read_bytes()).hexdigest()

        with patch.object(pair_worker, "run", run), patch.dict(os.environ, PAIR_SOURCE="v0.29.0"):
            pair_worker.bootstrap(self.root / "v0.29.0" / "cli", self.config, endpoint, ["ssh", "ubuntu@192.168.100.10"])
        self.assertEqual(self.config.read_text(), "original")
        self.assertCountEqual(self.config.parent.iterdir(), [self.config, self.root])
        render = commands[1]
        ssh = next(c for c in commands if "stdin" in c[1])
        args = render[0]
        self.assertIn("--agent-url", args)
        self.assertEqual(args[args.index("--agent-url") + 1], url)
        self.assertIn("AGENT_SHA256=" + self.archive_digest, ssh[0][-1])
        for flag, expected in (("--agent-version", "v0.29.0"), ("--site", "default"),
                               ("--node-ip", "192.168.100.10")):
            self.assertEqual(args[args.index(flag) + 1], expected)
        self.assertNotIn("private data", str(ssh[0]))
        self.assertEqual(ssh[1]["stdin"].strip(), script)

    def test_gateway_bootstrap_uses_its_own_machine_site_and_address(self):
        endpoint = "https://172.18.0.2:6443"
        script = f'#!/bin/bash\n"ApiServer": "{endpoint}"\nexport AGENT_URL=\'file:///home/ubuntu/pair-source-agent.tar.gz\''
        with patch.object(pair_worker, "run", return_value=script) as run:
            pair_worker.bootstrap(self.root / "v0.30.0" / "cli", self.config, endpoint, ["ssh", "gateway"], gateway=True)
        args = run.call_args_list[1].args
        self.assertEqual(args[3], "operator-pair-gateway")
        self.assertEqual(args[args.index("--site") + 1], "gateway")
        self.assertEqual(args[args.index("--node-ip") + 1], "192.168.100.11")

    def test_refuse_to_send_loopback_config_or_unexpected_output(self):
        for output in ("#!/bin/bash\n# https://127.0.0.1:6443", "", "error https://172.18.0.2:6443",
                       '#!/bin/bash\n"ApiServer": "https://172.18.0.2:6443"'):
            with self.subTest(output=output), patch.object(pair_worker, "run", return_value=output) as run:
                with self.assertRaises(RuntimeError):
                    pair_worker.bootstrap(self.root / "v0.30.0" / "cli", self.config, "https://172.18.0.2:6443", ["ssh", "vm"])
                self.assertCountEqual(self.config.parent.iterdir(), [self.config, self.root])
                self.assertFalse(any(call.args[0] in ("ssh", "scp") for call in run.call_args_list))
