# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

import contextlib
import copy
import io
import json
import sys
import unittest
from pathlib import Path
from unittest import mock

import e2e


class NamespaceCLITest(unittest.TestCase):
    def install_command(self, options):
        commands = []
        with (mock.patch.object(sys, "argv", ["e2e.py", "upgrade", *options]),
              mock.patch.object(e2e, "ensure_kubeconfig"),
              mock.patch.object(e2e, "make"),
              mock.patch.object(Path, "exists", return_value=True),
              mock.patch.object(e2e, "run", side_effect=lambda cmd: commands.append(cmd)),
              contextlib.redirect_stderr(io.StringIO())):
            try:
                e2e.main()
            except SystemExit as exc:
                self.fail(f"namespace option rejected: {exc}")
        return commands[-1]

    def test_default_destination_reaches_current_install(self):
        command = self.install_command([])
        self.assertIn("--namespace", command)
        self.assertEqual("unbounded-system", command[command.index("--namespace") + 1])

    def test_custom_destination_reaches_current_install(self):
        command = self.install_command(["--target-namespace", "upgrade-custom"])
        self.assertIn("--namespace", command)
        self.assertEqual("upgrade-custom", command[command.index("--namespace") + 1])

    def test_custom_destination_does_not_rewrite_released_install(self):
        commands, manifests = [], []
        with (mock.patch.object(sys, "argv", [
                  "e2e.py", "install-old", "--target-namespace", "upgrade-custom",
              ]),
              mock.patch.object(e2e, "ensure_kubeconfig"),
              mock.patch.object(e2e, "download_old_plugin", return_value=Path("released-plugin")),
              mock.patch.object(e2e, "control_plane_node", return_value="task-control-plane"),
              mock.patch.object(e2e, "kind_cluster_node_cidr", return_value="172.20.0.0/16"),
              mock.patch.object(e2e, "_stage_legacy_net_config_payload"),
              mock.patch.object(Path, "unlink"),
              mock.patch.object(e2e, "run", side_effect=lambda cmd: commands.append(cmd)),
              mock.patch.object(e2e, "kubectl", return_value=0),
              mock.patch.object(e2e, "kubectl_apply_stdin", side_effect=manifests.append),
              contextlib.redirect_stderr(io.StringIO())):
            try:
                e2e.main()
            except SystemExit as exc:
                self.fail(f"namespace option rejected: {exc}")
        command = commands[0]
        self.assertEqual(["released-plugin", "site", "init"], command[:3])
        self.assertIn("--manage-cni-plugin=false", command)
        self.assertNotIn("--namespace", command)
        self.assertNotIn("upgrade-custom", "\n".join(manifests))
        self.assertIn("  namespace: unbounded-kube\n", "\n".join(manifests))


class MigrationTest(unittest.TestCase):
    namespace = "upgrade-custom"

    def setUp(self):
        self.payload = {
            "data": {"config.yaml": "legacy: true\n", "sentinel": "keep"},
            "binaryData": {"opaque": "AP8="},
        }
        self.objects = {}
        self.requests = []
        for name in ("cluster", "edge"):
            self.objects[("", "sites.unbounded-cloud.io", name)] = {
                "spec": {"components": {"machina": {"enabled": True}}},
            }
        for kind, name in (
                ("deployment", "unbounded-operator"),
                ("deployment", "unbounded-net-controller"),
                ("deployment", "machina-controller"),
                ("daemonset", "unbounded-net-node")):
            config = {
                "unbounded-operator": "unbounded-operator-config",
                "unbounded-net-controller": "unbounded-net-config",
                "unbounded-net-node": "unbounded-net-config",
                "machina-controller": "machina-config",
            }[name]
            container = {
                "name": "controller", "args": [],
                "env": [{
                    "name": "POD_NAMESPACE",
                    "valueFrom": {"fieldRef": {"fieldPath": "metadata.namespace"}},
                }],
            }
            if name == "unbounded-operator":
                container["args"] = [
                    f"--namespace={self.namespace}",
                    f"--leader-elect-namespace={self.namespace}",
                ]
                container["envFrom"] = [{"configMapRef": {"name": config}}]
            if name == "unbounded-net-controller":
                container["args"] = [f"--leader-elect-resource-namespace={self.namespace}"]
            self.objects[(self.namespace, kind, name)] = {
                "metadata": {"generation": 2},
                "spec": {"replicas": 1, "template": {
                    "metadata": {"annotations": {
                        e2e.NET_CONFIG_HASH_ANNOTATION:
                            e2e._configmap_payload_hash(self.payload),
                    }},
                    "spec": {
                        "serviceAccountName": name,
                        "containers": [container],
                        "volumes": [{"name": "config", "configMap": {"name": config}}],
                    },
                }},
                "status": {
                    "observedGeneration": 2, "replicas": 1, "updatedReplicas": 1,
                    "availableReplicas": 1, "readyReplicas": 1,
                    "desiredNumberScheduled": 2, "currentNumberScheduled": 2,
                    "updatedNumberScheduled": 2, "numberAvailable": 2, "numberReady": 2,
                },
            }
            self.objects[(self.namespace, "serviceaccount", name)] = {"metadata": {"name": name}}
            self.objects[("", "clusterrolebinding", name)] = {
                "subjects": [{"kind": "ServiceAccount", "name": name,
                              "namespace": self.namespace}],
            }
        self.objects[(self.namespace, "secret", "redfish-password")] = {
            "type": "Opaque", "data": {"password": "aHVudGVyMg=="},
        }
        self.objects[(self.namespace, "configmap", "machina-config")] = {
            "data": {
                "config.yaml": "apiServerEndpoint: https://kind\n",
                "operator-upgrade-e2e-sentinel": "machina-legacy-preserved",
            },
        }
        self.objects[(self.namespace, "configmap", "upgrade-user-data")] = {
            "data": {"user-data": "#cloud-config\nhostname: upgrade-e2e\n"},
        }
        self.objects[(self.namespace, "configmap", "unbounded-net-config")] = copy.deepcopy(self.payload)
        self.objects[(self.namespace, "configmap", "unbounded-operator-config")] = {
            "data": {"UNBOUNDED_REAP_LEGACY_RESOURCES": "true"},
        }
        self.objects[("", "machine.unbounded-cloud.io", "m1")] = {
            "spec": {"pxe": {
                "redfish": {
                    "passwordRef": {"name": "redfish-password", "namespace": self.namespace},
                },
                "cloudInit": {"userDataConfigMapRef": {
                    "name": "upgrade-user-data", "namespace": self.namespace, "key": "user-data",
                }},
            }},
        }
        for name in ("unbounded-operator", "unbounded-net-controller"):
            self.objects[(self.namespace, "lease", name)] = {
                "spec": {"holderIdentity": "current-pod", "renewTime": "2026-12-14T22:00:00Z"},
            }
        self.objects[("", "crd", "sites.unbounded-cloud.io")] = {
            "status": {"conditions": [{"type": "Established", "status": "True"}]},
            "metadata": {"managedFields": [{"manager": "unbounded-operator"}]},
        }
        self.stack = contextlib.ExitStack()
        self.addCleanup(self.stack.close)
        self.stack.enter_context(mock.patch.object(e2e, "kubectl_out", side_effect=self.read))
        self.stack.enter_context(mock.patch.object(e2e, "resource_exists", side_effect=self.exists))

    def key(self, args):
        args = list(args)
        namespace = ""
        if "-n" in args:
            index = args.index("-n")
            namespace = args[index + 1]
            del args[index:index + 2]
            self.assertEqual(self.namespace, namespace, f"wrong destination: {args}")
        if args[0] == "get":
            args.pop(0)
        return namespace, args[0], args[1] if len(args) > 1 else ""

    def read(self, args, **kwargs):
        self.requests.append(args)
        if args[:2] == ["get", "nodes"]:
            return "task-control-plane task-worker"
        return json.dumps(self.objects.get(self.key(args), {}))

    def exists(self, args):
        return self.key(args) in self.objects

    def migration(self):
        return e2e._migration_complete(self.payload, self.namespace)

    def test_migration_requires_ready_operator_and_migrated_state(self):
        self.assertEqual((True, "migration complete"), self.migration())
        self.assertIn(["-n", self.namespace, "get", "deployment",
                       "unbounded-operator", "-o", "json"], self.requests)

    def test_rejects_stale_rollout_and_missing_operator(self):
        for key in ((self.namespace, "deployment", "unbounded-operator"),
                    (self.namespace, "daemonset", "unbounded-net-node")):
            with self.subTest(key=key):
                original = self.objects[key]
                self.objects[key] = copy.deepcopy(original)
                self.objects[key]["status"]["observedGeneration"] = 1
                self.assertFalse(self.migration()[0])
                del self.objects[key]
                self.assertFalse(self.migration()[0])
                self.objects[key] = original

    def test_rejects_wrong_secret_payload_config_hash_and_machine_reference(self):
        mutations = [
            ((self.namespace, "secret", "redfish-password"), ("data", "password"), "YmFk"),
            ((self.namespace, "configmap", "unbounded-net-config"), ("binaryData", "opaque"), "YmFk"),
            (("", "machine.unbounded-cloud.io", "m1"),
             ("spec", "pxe", "redfish", "passwordRef", "namespace"), "unbounded-kube"),
        ]
        for key, path, value in mutations:
            with self.subTest(key=key, path=path):
                original = copy.deepcopy(self.objects[key])
                obj = self.objects[key]
                for field in path[:-1]:
                    obj = obj[field]
                obj[path[-1]] = value
                self.assertFalse(self.migration()[0])
                self.objects[key] = original

    def test_rejects_missing_or_legacy_rbac_subject_and_lease(self):
        for name in ("unbounded-operator", "unbounded-net-controller",
                     "unbounded-net-node", "machina-controller"):
            key = ("", "clusterrolebinding", name)
            binding = self.objects.pop(key)
            self.assertFalse(self.migration()[0], name)
            self.objects[key] = copy.deepcopy(binding)
            self.objects[key]["subjects"][0]["namespace"] = "unbounded-kube"
            self.assertFalse(self.migration()[0], name)
            self.objects[key] = binding
        key = (self.namespace, "lease", "unbounded-operator")
        self.objects[key]["spec"]["holderIdentity"] = ""
        self.assertFalse(self.migration()[0])

    def test_rejects_stale_namespace_flags_and_missing_config_reference(self):
        key = (self.namespace, "deployment", "unbounded-operator")
        pod = self.objects[key]["spec"]["template"]["spec"]
        pod["containers"][0]["args"][0] = "--namespace=unbounded-kube"
        self.assertFalse(self.migration()[0])
        pod["containers"][0]["args"][0] = f"--namespace={self.namespace}"
        del self.objects[(self.namespace, "configmap", "machina-config")]
        self.assertFalse(self.migration()[0])

    def test_rejects_remaining_legacy_namespaces_and_crd(self):
        for kind, name in (("ns", "unbounded-kube"), ("ns", "unbounded-net"),
                           ("crd", "sites.net.unbounded-cloud.io")):
            key = ("", kind, name)
            self.objects[key] = {"metadata": {"name": name}}
            self.assertFalse(self.migration()[0])
            del self.objects[key]

    def test_rejects_lost_user_config_and_wrong_reference_names(self):
        mutations = [
            ((self.namespace, "configmap", "upgrade-user-data"),
             ("data", "user-data"), "lost"),
            ((self.namespace, "configmap", "machina-config"),
             ("data", "operator-upgrade-e2e-sentinel"), "lost"),
            (("", "machine.unbounded-cloud.io", "m1"),
             ("spec", "pxe", "redfish", "passwordRef", "name"), "missing"),
            (("", "machine.unbounded-cloud.io", "m1"),
             ("spec", "pxe", "cloudInit", "userDataConfigMapRef", "namespace"), "unbounded-kube"),
        ]
        for key, path, value in mutations:
            with self.subTest(key=key, path=path):
                original = copy.deepcopy(self.objects[key])
                obj = self.objects[key]
                for field in path[:-1]:
                    obj = obj[field]
                obj[path[-1]] = value
                self.assertFalse(self.migration()[0])
                self.objects[key] = original

    def test_optional_config_does_not_block_migration(self):
        pod = self.objects[(self.namespace, "daemonset", "unbounded-net-node")]["spec"]["template"]["spec"]
        pod["volumes"].append({
            "name": "controller-ca",
            "configMap": {"name": "unbounded-net-serving-ca", "optional": True},
        })
        self.assertEqual((True, "migration complete"), self.migration())

    def test_diagnostics_and_continuity_probe_use_destination(self):
        calls = []
        with mock.patch.object(e2e, "kubectl", side_effect=lambda args, **kw: calls.append(args)):
            e2e._dump_diagnostics(self.namespace)
        self.assertIn(["-n", self.namespace, "logs", "deploy/unbounded-operator",
                       "--tail=120"], calls)
        monitor = e2e.ContinuityMonitor(1, True, self.namespace)
        monitor._net_node_pods()
        self.assertEqual(self.namespace, self.requests[-1][1])
        with mock.patch.object(e2e, "run_out", return_value="peer\n") as runner:
            self.assertEqual(1, monitor._wg_peer_count("net-node"))
        self.assertEqual(
            ["kubectl", "--kubeconfig", str(e2e.KUBECONFIG), "-n", self.namespace,
             "exec", "net-node", "--", "wg", "show", "all", "peers"],
            runner.call_args.args[0],
        )

    def test_config_watch_patch_and_restart_use_destination(self):
        def mutate(args, **kwargs):
            self.assertEqual(["-n", self.namespace], args[:2])
            if args[2:4] == ["patch", "configmap"]:
                patch = json.loads(args[args.index("-p") + 1])
                self.payload["binaryData"].update(patch["binaryData"])
                self.objects[(self.namespace, "configmap", "unbounded-net-config")] = copy.deepcopy(self.payload)
                for kind, name in (("deployment", "unbounded-net-controller"),
                                   ("daemonset", "unbounded-net-node")):
                    obj = self.objects[(self.namespace, kind, name)]
                    obj["metadata"]["generation"] = 3
                    obj["status"]["observedGeneration"] = 3
                    obj["spec"]["template"]["metadata"]["annotations"][
                        e2e.NET_CONFIG_HASH_ANNOTATION] = e2e._configmap_payload_hash(self.payload)
            return 0

        with mock.patch.object(e2e, "kubectl", side_effect=mutate):
            e2e._assert_net_config_watch_rollout(
                copy.deepcopy(self.payload), 1, self.namespace,
            )
            e2e._assert_net_controller_restarts(self.namespace)


class DefaultMigrationTest(MigrationTest):
    namespace = "unbounded-system"


if __name__ == "__main__":
    unittest.main()
