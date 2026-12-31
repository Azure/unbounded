# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

import json
from pathlib import Path
import unittest
from unittest.mock import patch

import release_pair as pair


def node(name, ip, site, pool):
    labels = {"unbounded-cloud.io/site": site}
    if name == pair.CONTROL:
        labels["node-role.kubernetes.io/control-plane"] = ""
    if site == "gateway":
        labels["unbounded-cloud.io/unbounded-net-gateway"] = "true"
    return {
        "metadata": {"name": name, "labels": labels, "uid": name + "-uid"},
        "spec": {"podCIDR": pool},
        "status": {"conditions": [{"type": "Ready", "status": "True"}],
                   "nodeInfo": {"kubeletVersion": "v1.35.0", "operatingSystem": "linux", "architecture": "amd64"},
                   "addresses": [{"type": "InternalIP", "address": ip}]},
    }


class QualificationTest(unittest.TestCase):
    def setUp(self):
        env = patch.dict(pair.os.environ, PAIR_KUBERNETES="v1.35.0",
                         PAIR_GATEWAY_CIDR="10.244.3.0/24", PAIR_WORKER_CIDR="10.244.2.0/24")
        env.start()
        self.addCleanup(env.stop)
        self.cp = node("operator-pair-control-plane", "192.168.100.2", "cluster", "10.244.0.0/24")
        self.extra = node("operator-pair-worker", "192.168.100.3", "cluster", "10.244.1.0/24")
        self.extra["metadata"]["labels"] = {"unbounded-cloud.io/site": "cluster"}
        self.vm = node("agent-e2e", "192.168.100.10", "default", "10.244.2.0/24")
        self.kinds = {"operator-pair-control-plane", "operator-pair-worker"}
        self.gateway = node("operator-pair-gateway", "192.168.100.11", "gateway", "10.244.3.0/24")
        self.nodes = [self.cp, self.extra, self.vm, self.gateway]
        self.sites = {"default": "site-a", "cluster": "site-b"}

    def test_requires_single_real_ready_worker(self):
        self.assertEqual(pair.worker(self.nodes, self.kinds), "agent-e2e")
        for nodes, kinds in [([self.cp, self.vm], self.kinds), (self.nodes + [self.vm], self.kinds),
                             (self.nodes, self.kinds | {"agent-e2e"})]:
            with self.assertRaises(RuntimeError):
                pair.worker(nodes, kinds)
        with patch.dict(self.extra["metadata"]["labels"], {pair.GATEWAY: "true"}), self.assertRaises(RuntimeError):
            pair.worker(self.nodes, self.kinds)
        self.vm["status"]["conditions"] = []
        with self.assertRaises(RuntimeError):
            pair.worker(self.nodes, self.kinds)

    def test_node_platform_comes_from_kubelet_not_matrix(self):
        for candidate, field, bad in ((self.cp, "architecture", "arm64"), (self.vm, "operatingSystem", "windows")):
            with patch.dict(candidate["status"]["nodeInfo"], {field: bad}), self.assertRaises(RuntimeError):
                pair.worker(self.nodes, self.kinds)

    def test_snapshot_requires_idle_cluster_proxy_and_full_provider_coverage(self):
        image = "registry.k8s.io/kube-proxy:v1.35.0"
        app = "unbounded-net-kube-proxy"
        site = "unbounded-cloud.io/site"
        key = "net.unbounded-cloud.io/kube-proxy"
        selector = {"app.kubernetes.io/name": app, site: "cluster"}
        labels = {**selector, "app.kubernetes.io/component": "kube-proxy"}
        spec = {"nodeSelector": {site: "cluster", key: "managed"}, "serviceAccountName": app,
                "hostNetwork": True, "initContainers": [{"name": "kube-proxy-bootstrap", "image": image}],
                "containers": [{"name": "kube-proxy", "image": image,
                                "command": ["kube-proxy", "--cluster-cidr=10.244.0.0/23"]}]}
        generated = {"kind": "DaemonSet", "metadata": {"name": app + "-cluster", "labels": labels,
                                                      "uid": "generated", "generation": 2},
                     "spec": {"selector": {"matchLabels": selector},
                              "template": {"metadata": {"labels": labels}, "spec": spec}},
                     "status": {"observedGeneration": 2, "desiredNumberScheduled": 0,
                                "currentNumberScheduled": 0, "numberMisscheduled": 0, "numberReady": 0}}
        provider_labels = {"k8s-app": "kube-proxy"}
        provider_spec = {"nodeSelector": {"kubernetes.io/os": "linux"}, "hostNetwork": True,
                         "containers": [{"name": "kube-proxy", "image": image}]}
        provider = {"kind": "DaemonSet", "metadata": {"name": "kube-proxy", "generation": 1, "uid": "provider"},
                    "spec": {"selector": {"matchLabels": provider_labels},
                             "template": {"metadata": {"labels": provider_labels}, "spec": provider_spec}},
                    "status": {"observedGeneration": 1, "desiredNumberScheduled": 4, "currentNumberScheduled": 4,
                               "updatedNumberScheduled": 4, "numberMisscheduled": 0, "numberReady": 4, "numberAvailable": 4}}
        pods, objects = [], [generated]
        for n in self.nodes:
            n["metadata"]["labels"]["kubernetes.io/os"] = "linux"
            pods.append({"kind": "Pod", "metadata": {"labels": provider_labels,
                         "ownerReferences": [{"controller": True, "uid": "provider"}]},
                         "spec": dict(provider_spec, nodeName=n["metadata"]["name"]),
                         "status": {"conditions": [{"type": "Ready", "status": "True"}]}})
        kindnet = pods[:2]

        def get(resource, *args):
            if resource == "nodes":
                return {"items": self.nodes}
            if resource == "daemonset/kube-proxy":
                return provider
            if resource == "pods":
                if "app=kindnet" in args:
                    return {"items": kindnet}
                if "k8s-app=kube-proxy" in args:
                    return {"items": [p for p in pods if p["metadata"].get("labels") == provider_labels]}
                return {"items": pods}
            self.assertIn("deployments", resource)
            return {"items": objects}

        with (patch.object(pair, "get", get), patch.object(pair, "run", return_value=" ".join(self.kinds)),
              patch.object(pair, "check_resources"), patch.object(pair, "check_gateway"),
              patch.object(pair, "sites", return_value=self.sites)):
            self.assertEqual(pair.snapshot(({}, {}))[2], {})
            pods.append(dict(pods[0], metadata={"labels": {}}))
            with self.assertRaises(RuntimeError):
                pair.snapshot(({}, {}))
            pods.pop()
            for obj, change in ((spec, {"nodeSelector": {site: "cluster"}}),
                                (generated["spec"], {"selector": {"matchLabels": {site: "gateway"}}}),
                                (generated["status"], {"desiredNumberScheduled": 1}),
                                (generated["status"], {"observedGeneration": 1}),
                                (spec["containers"][0], {"image": "unexpected"}),
                                (provider["status"], {"numberReady": 3}),
                                (self.vm["metadata"]["labels"], {key: "managed"}),
                                (pods[-1]["spec"], {"nodeName": pair.CONTROL}),
                                (pods[-1]["status"], {"conditions": []}),
                                (pods[-1]["metadata"], {"ownerReferences": []})):
                with self.subTest(change=change), patch.dict(obj, change), self.assertRaises(RuntimeError):
                    pair.snapshot(({}, {}))
            for extra in (dict(generated, metadata=dict(generated["metadata"], name=app + "-default")),
                          dict(pods[0], metadata={"labels": labels}),
                          dict(pods[0], metadata={"ownerReferences": [{"controller": True, "uid": "generated"}]})):
                objects.append(extra)
                with self.assertRaises(RuntimeError):
                    pair.snapshot(({}, {}))
                objects.pop()
            objects.clear()
            with self.assertRaises(RuntimeError):
                pair.snapshot(({}, {}))

    def test_unknown_release_workloads_require_explicit_classification(self):
        excluded = {"kind": "CronJob", "metadata": {"name": "inventory-inspector"}}
        self.assertEqual(pair.inventory([excluded], [], set()), {})
        for kind in ("Deployment", "DaemonSet", "StatefulSet", "Job", "CronJob", "Pod"):
            with self.subTest(kind=kind), self.assertRaises(RuntimeError):
                pair.inventory([excluded, {"kind": kind, "metadata": {"name": "new-required"}}], [], set())
        custom = {"kind": "NewController", "metadata": {"name": "new-required"},
                  "spec": {"template": {"spec": {"containers": [{"name": "worker", "image": "unknown"}]}}}}
        with self.assertRaises(RuntimeError):
            pair.inventory([custom], [], set())
        with self.assertRaises(RuntimeError):
            pair.inventory([{"kind": "List", "items": [custom]}], [], set())

    def test_nested_pod_templates_are_workloads_but_crd_schemas_are_not(self):
        schema = {"openAPIV3Schema": {"properties": {"containers": {"type": "array"}}}}
        crd = {"kind": "CustomResourceDefinition", "spec": {"versions": [{"schema": schema}]}}
        self.assertEqual(pair.inventory([crd], [], set()), {})
        job = {"spec": {"template": {"spec": {"containers": [{"name": "worker", "image": "unknown"}]}}}}
        for spec in ({"jobTemplate": job}, {"tasks": [{"jobTemplate": job}]}):
            with self.subTest(spec=spec), self.assertRaises(RuntimeError):
                pair.inventory([{"kind": "NewScheduler", "spec": spec}], [], set())

    def test_service_requires_release_selector_and_owned_ready_endpoint(self):
        spec = {"selector": {"app": "machina-controller"},
                "ports": [{"name": "metrics", "port": 8080, "targetPort": "metrics", "protocol": "TCP"}]}
        service = {"metadata": {"name": "machina-controller"}, "spec": spec}
        pod = {"metadata": {"uid": "live", "labels": {"app": "machina-controller"}},
               "status": {"podIP": "10.244.0.5", "conditions": [{"type": "Ready", "status": "True"}]},
               "spec": {"containers": [{"ports": [{"name": "metrics", "containerPort": 8080}]}]}}
        endpoint = {"addresses": ["10.244.0.5"], "conditions": {"ready": True},
                    "targetRef": {"kind": "Pod", "uid": "live"}}
        slices = [{"metadata": {"labels": {"kubernetes.io/service-name": "machina-controller"}},
                   "ports": [{"name": "metrics", "port": 8080}], "endpoints": [endpoint]}]
        pair.check_service(service, spec, [pod], slices)
        for obj, change in ((service, {"spec": dict(spec, selector={"app": "stale"})}),
                            (endpoint["targetRef"], {"uid": "previous"}), (endpoint["conditions"], {"ready": False})):
            with patch.dict(obj, change), self.assertRaises(RuntimeError):
                pair.check_service(service, spec, [pod], slices)
        # Net has no selector: only the elected leader registers a backend.
        del spec["selector"]
        spec["ports"][0]["targetPort"] = 8080
        standby = dict(pod, metadata={"uid": "standby"}, status=dict(pod["status"], podIP="10.244.0.6"))
        pair.check_service(service, spec, [pod, standby], slices + slices)
        second = dict(endpoint, addresses=["10.244.0.6"], targetRef={"kind": "Pod", "uid": "standby"})
        with self.assertRaises(RuntimeError):
            pair.check_service(service, spec, [pod, standby], slices + [dict(slices[0], endpoints=[second])])
        with self.assertRaises(RuntimeError):
            pair.check_service(service, spec, [pod, standby], [])

    def test_config_must_match_manifest_and_workload_hash(self):
        for component, name, digest in (
                ("net", "unbounded-net-config", "e27b09f7b68b07453ded317eb550ffe6edbeddf8f77115bcfad1b8035da9aa5e"),
                ("token-refresher", "token-refresher", "ba71ee9a6205e2e6c51dd6599ff9a3fcbdd1f33a8a851207ded5e95baacbfd3e")):
            config = {"metadata": {"name": name}, "data": {"config.yaml": "ok"}}
            template = {"metadata": {"annotations": {f"unbounded-cloud.io/{component}-config-hash": digest}}}
            pair.check_config(config, config, component, [template])
            for live, consumer in ((dict(config, data={"config.yaml": "stale"}), template),
                                   (config, {"metadata": {"annotations": {}}})):
                with self.assertRaises(RuntimeError):
                    pair.check_config(live, config, component, [consumer])

    def test_upgrade_preserves_source_configs_but_requires_target_rollouts(self):
        def inventory(folder, release):
            return folder.name, {("ConfigMap", name): {"metadata": {"name": name},
                                                       "data": {"config.yaml": release}}
                                 for name in pair.CONFIGS}

        releases = {"v0.30.0": "ok", "v0.32.0": "new default"}
        with (patch.dict(pair.os.environ, PAIR_SOURCE="v0.30.0"),
              patch.object(pair, "release_inventory", inventory)):
            workloads, resources = pair.checkpoint_inventory(Path("."), releases, "v0.32.0")
        self.assertEqual(workloads, "v0.32.0")
        for name in ("unbounded-operator-config", "token-refresher"):
            self.assertEqual(resources["ConfigMap", name]["data"]["config.yaml"], "new default")
        with self.subTest(name="machina-config"):
            self.assertEqual(resources["ConfigMap", "machina-config"]["data"]["config.yaml"], "ok")
        for component, name in (("net", "unbounded-net-config"), ("gantry", "gantry-config")):
            manifest = resources["ConfigMap", name]
            live = {"metadata": {"name": name}, "data": {"config.yaml": "ok"}}
            key = f"unbounded-cloud.io/{component}-config-hash"
            digest = "e27b09f7b68b07453ded317eb550ffe6edbeddf8f77115bcfad1b8035da9aa5e"
            consumer = {"metadata": {"annotations": {key: digest}}}
            with self.subTest(name=name):
                pair.check_config(live, manifest, component, [consumer])
                with self.assertRaisesRegex(RuntimeError, "stale config"):
                    pair.check_config(dict(live, data={"config.yaml": "new default"}), manifest, component, [consumer])
                with self.assertRaisesRegex(RuntimeError, "stale rollout hash"):
                    pair.check_config(live, manifest, component, [consumer, {"metadata": {}}])

    def test_gateway_must_be_the_dedicated_vm_not_kind(self):
        with patch.dict(self.cp["metadata"]["labels"], {pair.GATEWAY: "true"}), self.assertRaises(RuntimeError):
            pair.worker(self.nodes, self.kinds)
        del self.gateway["metadata"]["labels"][pair.GATEWAY]
        with self.assertRaises(RuntimeError):
            pair.worker(self.nodes, self.kinds)

    def test_worker_accepts_nonsequential_allocation_but_rejects_drift(self):
        with patch.dict(pair.os.environ, PAIR_WORKER_CIDR="10.244.5.0/24"):
            self.vm["spec"]["podCIDR"] = "10.244.5.0/24"
            self.assertEqual(pair.worker(self.nodes, self.kinds), "agent-e2e")
            self.vm["spec"]["podCIDR"] = "10.244.2.0/24"
            with self.assertRaisesRegex(RuntimeError, "expected Pod CIDR"):
                pair.worker(self.nodes, self.kinds)

    def test_gateway_route_and_identity_follow_pinned_allocation(self):
        with patch.dict(pair.os.environ, PAIR_GATEWAY_CIDR="10.244.4.0/24"):
            with self.assertRaisesRegex(RuntimeError, "expected Pod CIDR"):
                pair.worker(self.nodes, self.kinds)
            self.gateway["spec"]["podCIDR"] = "10.244.4.0/24"
            self.assertEqual(pair.worker(self.nodes, self.kinds), "agent-e2e")
            with patch.object(pair, "run", return_value="10.244.4.1 dev unbounded0") as run:
                pair.check_health_route(["ssh", "vm"])
                self.assertEqual(run.call_args.args[-1], "10.244.4.1")

    def test_split_cni_rejects_kindnet_on_vm_and_competing_cidr_assignment(self):
        cluster = {"metadata": {"uid": "a"}, "spec": {"manageCniPlugin": False}}
        remote = {"metadata": {"uid": "b"}, "spec": {"manageCniPlugin": True,
                  "podCidrAssignments": [{"assignmentEnabled": False}]}}
        for cni, allocation in [(True, False), (False, False), (True, True)]:
            remote["spec"]["manageCniPlugin"] = cni
            remote["spec"]["podCidrAssignments"][0]["assignmentEnabled"] = allocation
            gateway = {**remote, "metadata": {"uid": "c"}}
            with patch.object(pair, "get", side_effect=[cluster, remote, gateway]):
                if cni and not allocation:
                    self.assertEqual(pair.sites(), {"cluster": "a", "default": "b", "gateway": "c"})
                else:
                    with self.assertRaises(RuntimeError):
                        pair.sites()

    def test_site_must_have_current_enabled_component_conditions(self):
        conditions = [{"type": key, "status": "True", "reason": "Reconciled", "observedGeneration": 2}
                      for key in ("NetReady", "MachinaReady", "TokenRefresherReady", "GantryReady")]
        sites = [{"metadata": {"uid": str(i), "generation": 2},
                  "spec": {"manageCniPlugin": bool(i), "podCidrAssignments": [
                      {"assignmentEnabled": False, "cidrBlocks": [pool]}]}, "status": {"conditions": conditions}}
                 for i, pool in enumerate(("10.244.0.0/23", "10.244.2.0/24", "10.244.3.0/24"))]
        with patch.object(pair, "get", side_effect=sites):
            self.assertEqual(pair.sites(True), {"cluster": "0", "default": "1", "gateway": "2"})
        for change in ({"observedGeneration": 1}, {"reason": "Disabled"}, {"status": "False"}):
            with (patch.dict(conditions[-1], change), patch.object(pair, "get", side_effect=sites),
                  self.assertRaises(RuntimeError)):
                pair.sites(True)

    def test_reconciled_gateway_requires_peering_and_actual_assigned_node(self):
        pool = {"spec": {"type": "Internal"}, "status": {"nodes": [
            {"name": pair.GW_NODE, "internalIPs": [pair.GW_IP], "podCIDRs": ["10.244.3.0/24"]}]}}
        peering = {"spec": {"sites": ["cluster", "default", "gateway"], "meshNodes": False}}
        assignments = [{"spec": {"gatewayPools": ["gw-main"], "tunnelProtocol": p}} for p in ("None", "WireGuard")]
        with patch.object(pair, "get", side_effect=[pool, peering, *assignments]):
            pair.check_gateway()
        for obj, changes in ((pool["status"]["nodes"][0], {"name": "other"}),
                             (peering["spec"], {"meshNodes": True}),
                             (assignments[-1]["spec"], {"tunnelProtocol": "None"})):
            with (patch.dict(obj, changes), patch.object(pair, "get", side_effect=[pool, peering, *assignments]),
                  self.assertRaises(RuntimeError)):
                pair.check_gateway()

    def test_install_uses_private_bridge_gateway_without_external_ip_or_replacing_kindnet(self):
        with (patch.object(pair, "get", return_value={"items": [self.extra, self.cp]}),
              patch.object(pair, "sites"), patch.object(pair, "run") as run):
            pair.install("cli", "config")
        commands = [call.args for call in run.call_args_list]
        self.assertTrue(any("daemonset/kindnet" in cmd and "patch" in cmd for cmd in commands))
        self.assertTrue(any("sites.unbounded-cloud.io/default" in cmd and "patch" in cmd for cmd in commands))
        assignments = {cmd[2].split("/")[-1]: json.loads(cmd[-1])["spec"]["tunnelProtocol"]
                       for cmd in commands if cmd[:2] == ("kubectl", "patch")
                       and cmd[2].startswith("sitegatewaypoolassignments.net.unbounded-cloud.io/")}
        self.assertEqual(assignments, {"cluster": "None", "default": "WireGuard"})
        init = next(cmd for cmd in commands if cmd[:3] == ("cli", "site", "init"))
        self.assertIn("--manage-cni-plugin=false", init)
        self.assertEqual(init[init.index("--cluster-pod-cidr") + 1], "10.244.0.0/23")
        self.assertEqual(init[init.index("--pod-cidr") + 1], "10.244.2.0/24")
        patches = [cmd for cmd in commands[commands.index(init) + 1:]
                   if cmd[:3] == ("kubectl", "patch", "gatewaypools.net.unbounded-cloud.io/gw-main")]
        self.assertEqual(len(patches), 1)
        self.assertEqual(json.loads(patches[0][-1]), {"spec": {"type": "Internal"}})
        peerings = [json.loads(call.kwargs["stdin"]) for call in run.call_args_list
                    if call.args[:2] == ("kubectl", "create") and "stdin" in call.kwargs]
        gateway, peering = peerings
        self.assertEqual(gateway["kind"], "Site")
        self.assertEqual(gateway["spec"]["nodeCidrs"], ["192.168.100.11/32"])
        self.assertEqual(gateway["spec"]["podCidrAssignments"][0]["cidrBlocks"], ["10.244.3.0/24"])
        self.assertEqual(peering["kind"], "SitePeering")
        self.assertCountEqual(peering["spec"]["sites"], ["cluster", "default", "gateway"])
        self.assertIs(peering["spec"]["meshNodes"], False)

    def test_identity_survives_upgrade_not_replacement(self):
        before = pair.identity(self.sites, [self.cp, self.vm])
        with patch.dict(self.vm["spec"], podCIDR="10.244.6.0/24"), self.assertRaises(RuntimeError):
            pair.check_identity(before, pair.identity(self.sites, [self.cp, self.vm]))
        pair.check_identity(before, pair.identity(self.sites, [self.cp, self.vm]))
        with self.assertRaises(RuntimeError):
            pair.check_identity(before, pair.identity(dict(self.sites, default="new"), [self.cp, self.vm]))
        self.vm["metadata"]["uid"] = "new"
        with self.assertRaises(RuntimeError):
            pair.check_identity(before, pair.identity(self.sites, [self.cp, self.vm]))

    def test_rejects_wrong_worker_ip_and_incorrect_control_plane_site(self):
        for node_obj, key, value in [(self.vm["status"]["addresses"][0], "address", "192.168.100.11"),
                                     (self.cp["metadata"]["labels"], "unbounded-cloud.io/site", "default")]:
            with patch.dict(node_obj, {key: value}), self.assertRaises(RuntimeError):
                pair.worker(self.nodes, self.kinds)

    def test_worker_distinguishes_wrong_address_from_wrong_pod_allocation(self):
        with patch.dict(self.vm["status"]["addresses"][0], address="192.168.100.11"):
            with self.assertRaisesRegex(RuntimeError, r"InternalIP.*192\.168\.100\.11"):
                pair.worker(self.nodes, self.kinds)
        with patch.dict(self.vm["spec"], podCIDR="10.244.3.0/24"):
            with self.assertRaisesRegex(RuntimeError, r"Pod CIDR.*10\.244\.3\.0/24"):
                pair.worker(self.nodes, self.kinds)

    def test_stages_preserve_old_agents_until_their_turn(self):
        with patch.dict(pair.os.environ, PAIR_SOURCE="S", PAIR_TARGET="T"):
            self.assertEqual([pair.versions(p) for p in ("source", "managed", "worker", "complete")],
                             [("S", "S", "S"), ("T", "S", "S"), ("T", "T", "S"), ("T", "T", "T")])

    def test_reverse_down_unavailable_or_wrong_route_resets_streak(self):
        peer = {"name": "agent-e2e/assignment/gw-main", "siteName": "default",
                "tunnel": {"protocol": "WireGuard", "interface": "wg51821"},
                "healthCheck": {"enabled": True, "status": "Up"}}
        gateway = {"nodeInfo": {"name": pair.GW_NODE, "siteName": "gateway", "isGateway": True},
                   "peers": [peer]}
        for bad in (RuntimeError("unavailable"), None, dict(gateway, peers=[dict(peer, healthCheck={
                "enabled": True, "status": "Down"})])):
            with (patch.object(pair, "network_status", side_effect=[gateway, gateway, bad, gateway, gateway]),
                  patch.object(pair, "check_vm_network"), patch.object(pair, "check_health_route")):
                samples = [pair.healthy("agent-e2e", ["worker"], ["gateway"]) for _ in range(5)]
                self.assertEqual(samples, [True, True, False, True, True])
                self.assertEqual(pair.health_streak(samples), 2)
        with patch.object(pair, "run", return_value="10.244.2.1 dev ens3"), self.assertRaises(RuntimeError):
            pair.check_health_route(["gateway"], "PAIR_WORKER_CIDR")

    def test_streak_requires_three_polls_and_times_out(self):
        now = [0]

        def sleep(seconds):
            now[0] += seconds

        with patch.object(pair.time, "monotonic", lambda: now[0]), patch.object(pair.time, "sleep", sleep):
            with patch.object(pair, "healthy", side_effect=[True, True, False, True, True, True]):
                pair.wait_healthy("vm", [], [])
                self.assertEqual(now[0], 25)
            with patch.object(pair, "healthy", return_value=False), self.assertRaises(RuntimeError):
                pair.wait_healthy("vm", [], [])
            self.assertEqual(now[0], 625)

    def test_slow_samples_use_fixed_start_times_and_share_deadline(self):
        now, starts = [0], []

        def advance(seconds):
            now[0] += seconds

        def slow(*args, **kwargs):
            starts.append(now[0])
            advance(2)
            return len(starts) <= 3

        with (patch.object(pair.time, "monotonic", lambda: now[0]), patch.object(pair.time, "sleep", advance),
              patch.object(pair, "healthy", slow)):
            pair.wait_healthy("vm", [], [])
            self.assertEqual(starts, [0, 5, 10])
            with self.assertRaises(RuntimeError):
                pair.wait_healthy("vm", [], [])
            self.assertEqual(now[0], 612)
            self.assertEqual(pair.poll_timeout(613), 1)
            with self.assertRaises(RuntimeError):
                pair.poll_timeout(612)

    def test_oci_index_allows_only_pinned_linux_amd64_child(self):
        amd, arm = "sha256:" + "1" * 64, "sha256:" + "2" * 64
        image = {"reference": "ghcr.io/azure/gantry:v0.32.0", "digest": "sha256:" + "3" * 64,
                 "mediaType": "application/vnd.oci.image.index.v1+json", "amd64": arm}
        index = {"manifests": [{"platform": {"os": "linux", "architecture": arch}, "digest": sha}
                               for arch, sha in (("amd64", amd), ("arm64", arm))]}
        with patch.object(pair, "run", return_value=json.dumps(index)):
            self.assertEqual(pair.running_digest(image, amd), amd)
            with self.assertRaises(RuntimeError):
                pair.running_digest(image, arm)

    def test_missing_component_or_wrong_running_digest_fails(self):
        ref, digest = "ghcr.io/azure/machina:v0.32.0", "sha256:" + "1" * 64
        template = {"containers": [{"name": "machina-controller", "image": ref}]}
        obj = {"kind": "Deployment", "metadata": {"name": "machina-controller", "uid": "d", "generation": 1},
               "spec": {"replicas": 1, "template": {"spec": template}},
               "status": dict(observedGeneration=1, replicas=1, updatedReplicas=1, readyReplicas=1, availableReplicas=1)}
        rs = {"kind": "ReplicaSet", "metadata": {"uid": "rs", "ownerReferences": [{"controller": True, "uid": "d"}]}}
        status = {"name": "machina-controller", "imageID": "ghcr.io/azure/machina@" + digest,
                  "ready": True, "state": {"running": {}}}
        pod = {"kind": "Pod", "metadata": {"ownerReferences": [{"controller": True, "uid": "rs"}]},
               "spec": template, "status": {"conditions": [{"type": "Ready", "status": "True"}],
                                              "containerStatuses": [status]}}
        inventory = pair.inventory([obj], [{"reference": ref, "digest": digest}], {"machina-controller"})
        with self.assertRaises(RuntimeError):
            pair.inventory([obj], [], {"machina-controller"})
        with self.assertRaises(RuntimeError):
            pair.managed(inventory, [rs, pod])
        result = pair.managed(inventory, [obj, rs, pod])
        self.assertIn(digest, json.dumps(result))
        with (patch.dict(status, imageID="sha256:" + "2" * 64), self.assertRaises(RuntimeError)):
            pair.managed(inventory, [obj, rs, pod])

    def test_old_or_incomplete_deployment_cannot_pass(self):
        template = {"containers": [{"name": "controller", "image": "ghcr.io/azure/unbounded-operator:v0.32.0"}]}
        deployment = {"kind": "Deployment", "metadata": {"generation": 3, "name": "unbounded-operator"},
                      "spec": {"template": {"spec": template}, "replicas": 2},
                      "status": {"observedGeneration": 3, "replicas": 2, "updatedReplicas": 2,
                                 "availableReplicas": 2, "readyReplicas": 2}}
        images = {"controller": "ghcr.io/azure/unbounded-operator:v0.32.0"}
        pair.rollout(deployment, images)
        with self.assertRaises(RuntimeError):
            pair.rollout(deployment, {"controller": "ghcr.io/azure/unbounded-operator:v0.30.0"})
        for key, bad in (("observedGeneration", 2), ("updatedReplicas", 1), ("replicas", 3),
                         ("availableReplicas", 1), ("readyReplicas", 1)):
            with self.assertRaises(RuntimeError):
                pair.rollout(dict(deployment, status={**deployment["status"], key: bad}), images)

    def test_net_node_requires_ready_owned_worker_pod(self):
        spec = {"containers": [{"name": "node", "image": "ghcr.io/azure/unbounded-net-node:v0.32.0"}]}
        ds = {"kind": "DaemonSet", "metadata": {"generation": 1, "uid": "ds", "name": "unbounded-net-node"},
              "spec": {"template": {"spec": spec}},
              "status": {"observedGeneration": 1, "desiredNumberScheduled": 4,
                         "updatedNumberScheduled": 4, "numberReady": 4, "numberAvailable": 4,
                         "currentNumberScheduled": 4}}
        digest = "sha256:" + "a" * 64
        inventory = pair.inventory([ds], [{"reference": spec["containers"][0]["image"], "digest": digest}],
                                   {"unbounded-net-node"})
        pods = [{"kind": "Pod", "metadata": {"ownerReferences": [{"uid": "ds", "controller": True}]},
                 "spec": dict(spec, nodeName=name),
                 "status": {"conditions": [{"type": "Ready", "status": "True"}],
                            "containerStatuses": [{"name": "node", "ready": True, "imageID": digest,
                                                   "state": {"running": {}}}]}}
                for name in [pair.CONTROL, pair.KIND_WORKER, pair.GW_NODE, "operator-pair-vm"]]
        pod = pods[-1]
        pair.managed(inventory, [ds, *pods])
        for bad in [dict(pod, metadata={}), dict(pod, status={}),
                    dict(pod, spec=dict(spec, nodeName="operator-pair-control-plane"))]:
            with self.assertRaises(RuntimeError):
                pair.managed(inventory, [ds, *pods[:-1], bad])
        ds["status"]["updatedNumberScheduled"] = 1
        with self.assertRaises(RuntimeError):
            pair.managed(inventory, [ds, *pods])

    def test_both_phases_require_vm_agent_gateway_and_installed_routes_even_with_working_dns_http(self):
        peer = {"name": "operator-pair-gateway", "peerType": "gateway",
                "siteName": "gateway", "tunnel": {"interface": "wg51820", "protocol": "WireGuard"},
                "healthCheck": {"enabled": True, "status": "Up"}}
        status = {"nodeInfo": {"name": "agent-e2e", "siteName": "default"},
                  "peers": [peer], "routingTable": {"managedRouteCount": 1}}

        def get(resource, *args):
            if resource == "service/kubernetes":
                return {"spec": {"clusterIP": "10.96.0.1"}}
            server = resource.startswith("pod/server-")
            return {"metadata": {}, "spec": {"nodeName": pair.CONTROL if server else "agent-e2e"},
                    "status": {"podIP": "10.244.0.9" if server else "10.244.2.9",
                               "conditions": [{"type": "Ready", "status": "True"}]}}

        for phase in ("source", "managed", "worker", "complete"):
            def run(*args, **kwargs):
                if args[0] == "ssh":
                    self.assertEqual(args[-1], "10.244.3.1")
                    return "10.244.3.1 dev unbounded0 src 10.244.2.1"
                self.assertIn("http://192.168.100.10:9998/status/json", args)
                return json.dumps(data)

            for changes in ({}, {"peers": None}, {"peers": [dict(peer, name="other")]},
                            {"peers": [dict(peer, tunnel={"interface": "geneve0", "protocol": "GENEVE"})]},
                            {"peers": [dict(peer, healthCheck={"enabled": False})]},
                            {"peers": [dict(peer, healthCheck={"enabled": True, "status": "down"})]},
                            {"nodeInfo": {"name": "other", "siteName": "default"}},
                            {"routingTable": {}}, {"routingTable": {"managedRouteCount": 0}}):
                data = {**status, **changes}
                with (self.subTest(phase=phase, changes=changes), patch.object(pair, "run", run),
                      patch.object(pair, "get", get), patch.object(pair, "wait", lambda check, seconds: check()),
                      patch.object(pair, "kubectl", return_value="")):
                    pair.workloads(phase, "agent-e2e")
                    if changes:
                        with self.assertRaises(RuntimeError):
                            pair.check_vm_network("agent-e2e")
                    else:
                        pair.check_vm_network("agent-e2e")

    def test_dns_http_must_pass_again_after_overlay_wait(self):
        import guest_upgrade

        clients = []
        plan = {"releases": {"S": {"assets": {pair.AGENT: "agent-digest"}}}}

        def get(resource, *args):
            if resource == "service/kubernetes":
                return {"spec": {"clusterIP": "10.96.0.1"}}
            server = resource.startswith("pod/server-")
            return {"metadata": {}, "spec": {"nodeName": pair.CONTROL if server else "agent-e2e"},
                    "status": {"podIP": "10.244.0.9" if server else "10.244.2.9",
                               "conditions": [{"type": "Ready", "status": "True" if server or len(clients) == 1 else "False"}]}}

        def kubectl(*args, **kwargs):
            if args[0] == "create":
                pod = json.loads(kwargs["stdin"])
                container = pod["spec"]["containers"][0]
                if "readinessProbe" in container:
                    clients.append(pod["metadata"]["name"])
                    self.assertEqual(container["readinessProbe"]["exec"]["command"],
                                     pair.probe("source", "10.244.0.9", "10.96.0.1"))

        with (patch.dict(pair.os.environ, RUNNER_TEMP="runner", PAIR_SOURCE="S", PAIR_TARGET="T"),
              patch.object(Path, "read_text", return_value=json.dumps(plan)), patch.object(pair, "checkpoint_inventory"),
              patch.object(guest_upgrade, "ssh"), patch.object(guest_upgrade, "active"),
              patch.object(pair, "snapshot", return_value=({}, "agent-e2e", {})),
              patch.object(pair, "get", get), patch.object(pair, "kubectl", kubectl),
              patch.object(pair, "wait_healthy", side_effect=lambda *_: self.assertEqual(len(clients), 1)),
              self.assertRaisesRegex(RuntimeError, "invalid client")):
            pair.qualify("source")
        self.assertEqual(len(set(clients)), 2)

    def test_gateway_failure_distinguishes_missing_interface_and_health_without_dumping_status(self):
        peer = {"name": "operator-pair-gateway", "peerType": "gateway", "siteName": "gateway",
                "tunnel": {"interface": "wg0", "protocol": "WireGuard", "publicKey": "not-for-logs"},
                "healthCheck": {"enabled": True, "status": "down"}}
        for peers, reason in [([], "no gateway peer"), ([dict(peer, name="other")], "unexpected gateway"),
                              ([dict(peer, tunnel={})], "missing tunnel interface"), ([peer], "health check")]:
            status = {"nodeInfo": {"name": "vm", "siteName": "default"}, "peers": peers,
                      "routingTable": {"managedRouteCount": 1}}
            with patch.object(pair, "run", return_value=json.dumps(status)), self.assertRaisesRegex(RuntimeError, reason) as error:
                pair.check_vm_network("vm")
            self.assertNotIn("not-for-logs", str(error.exception))

    def test_gateway_baseline_rejects_kindnet_route_even_if_peer_is_up(self):
        for route in ("10.244.0.1 via 192.168.100.2 dev ens3 src 192.168.100.10",
                      "10.244.0.1 dev unbounded0 src 10.244.2.1"):
            with patch.object(pair, "run", return_value=route):
                if "ens3" in route:
                    with self.assertRaisesRegex(RuntimeError, "bypasses unbounded0"):
                        pair.check_health_route(["ssh", "vm"])
                else:
                    pair.check_health_route(["ssh", "vm"])

    def test_health_diagnostics_compare_both_gateway_ips_without_printing_peer_keys(self):
        peer = {"name": "operator-pair-gateway", "peerType": "gateway", "siteName": "gateway",
                "tunnel": {"protocol": "GENEVE", "publicKey": "not-for-logs"},
                "healthCheck": {"enabled": True, "status": "down"}}
        status = {"peers": [peer], "nodeInfo": {"isGateway": True},
                  "nodeErrors": [{"type": "RouteError", "message": "private-detail"}]}
        with patch.object(pair, "run", return_value=json.dumps(status)), \
                patch("builtins.print") as output:
            pair.report_gateway("vm")
        self.assertIn("RouteError", str(output.call_args_list))
        self.assertNotIn("private-detail", str(output.call_args_list))
        self.assertIn("GENEVE", str(output.call_args_list))
        self.assertIn("down", str(output.call_args_list))
        self.assertNotIn("not-for-logs", str(output.call_args_list))

    def test_client_checks_dns_and_http_without_api_server_exec(self):
        import shutil
        import subprocess
        if not shutil.which("sh"):
            self.skipTest("requires a POSIX shell")
        command = pair.probe("before", "10.244.0.9", "10.96.0.1")
        for answer, body, markers in (("10.96.0.1", "before", []),
                                      ("10.96.0.10", "before", ["DNS_WRONG_ADDRESS"]),
                                      ("NXDOMAIN", "after", ["DNS_LOOKUP_FAILED", "HTTP_FAILED"]),
                                      ("10.96.0.1", "after", ["HTTP_FAILED"])):
            stubs = f"""
nslookup() {{ test "$1" = -type=A && test "$2" = kubernetes.default.svc.cluster.local. &&
    test '{answer}' != NXDOMAIN && echo 'Address: {answer}'; }}
wget() {{ test "$4" = http://10.244.0.9:8080/ && echo '{body}'; }}
"""
            result = subprocess.run([*command[:2], stubs + command[2], *command[3:]],
                                    capture_output=True, text=True)
            self.assertEqual(result.stdout.split(), markers)
            self.assertEqual(result.returncode == 0, not markers)

    def test_refuses_host_network_or_host_ip_even_if_pod_is_ready(self):
        for host_network, pod_ip in [(True, "10.244.0.3"), (False, "192.168.100.2")]:
            pod = {"metadata": {}, "spec": {"nodeName": "operator-pair-control-plane",
                                            "hostNetwork": host_network},
                   "status": {"podIP": pod_ip, "conditions": [{"type": "Ready", "status": "True"}]}}
            with (patch.object(pair, "kubectl"), patch.object(pair, "get", side_effect=[pod]),
                  self.assertRaises(RuntimeError)):
                pair.workloads("source", "agent-e2e")
