# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

from copy import deepcopy
import hashlib
import io
import json
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch

import compatibility as c
import release_pair as pair


def finals(*tags):
    return [dict(tag_name=t, draft=False, prerelease=False) for t in tags]


class CompatibilityTest(unittest.TestCase):
    def test_trial_selector_matches_exact_matrix_job_and_requires_success_for_aggregation(self):
        row = dict(source="v0.30.0", target="v0.32.0", platform="linux-amd64", kubernetes="v1.35.0")
        trial = "upgrade v0.30.0 v0.32.0 linux-amd64 v1.35.0"
        url = "https://github.com/test/repo/actions/runs/1/job/2"
        for prefix in ("", "compatibility / "):
            job = dict(name=prefix + trial, html_url=url, conclusion=None)
            jobs = [dict(job, name=prefix + trial + "0"), job]
            self.assertEqual(c.trial_url(jobs, row), url)
            for conclusion in (None, "skipped", "cancelled", "failure"):
                job["conclusion"] = conclusion
                with self.assertRaises(ValueError):
                    c.trial_url(jobs, row, completed=True)
            job["conclusion"] = "success"
            self.assertEqual(c.trial_url(jobs, row, completed=True), url)
            with self.assertRaises(ValueError):
                c.trial_url(jobs + [job], row)

    def test_only_complete_current_matrix_is_accepted(self):
        plan = c.resolve("v0.11.0", finals("v0.10.0", "v0.9.0"))
        plan["releases"] = {}
        for i, tag in enumerate([plan["target"], *plan["sources"]]):
            digest = "sha256:" + str(i) * 64
            image = {"reference": "example/operator:" + tag, "digest": digest}
            plan["releases"][tag] = dict(sha=str(i) * 40, assets={c.AGENT: digest},
                                         components={name: {"main": image} for name in pair.STANDARD})
        digest = hashlib.sha256((json.dumps(plan, sort_keys=True, indent=2) + "\n").encode()).hexdigest()
        nodes = [pair.CONTROL, pair.KIND_WORKER, pair.GW_NODE, "operator-pair-vm"]
        identity = dict(sites={s: f"10000000-0000-4000-8000-{i:012}" for i, s in
                               enumerate(("default", "cluster", "gateway"))},
                        nodes={n: f"20000000-0000-4000-8000-{i:012}" for i, n in enumerate(nodes)},
                        cidrs={n: f"10.244.{i}.0/24" for i, n in enumerate(nodes)})
        rows = []
        for j, row in enumerate(plan["include"]):
            checkpoints = []
            for i, phase in enumerate(("source", "managed", "worker", "complete")):
                release = plan["releases"][row["target" if i else "source"]]
                components = deepcopy(release["components"])
                for containers in components.values():
                    containers["main"]["running"] = [containers["main"]["digest"]]
                agents = {}
                for role, step in (("worker", 2), ("gateway", 3)):
                    tag = row["target" if i >= step else "source"]
                    agents[role] = dict(version=tag, digest=plan["releases"][tag]["assets"][c.AGENT])
                checkpoints.append(dict(phase=phase, seconds=1, components=components,
                                        identity=deepcopy(identity), agents=agents))
            rows.append(dict(row, checkpoints=checkpoints, schema_version=1, plan_digest=digest,
                             sha="0" * 40, job_url=f"https://github.com/test/repo/actions/runs/1/job/{j+1}"))
        evidence = c.aggregate(plan, rows[::-1])
        self.assertEqual(evidence["results"], rows)
        self.assertEqual(evidence["plan"], plan)
        for bad in (rows[:-1], rows + rows[:1], rows[:-1] + rows[:1]):
            with self.assertRaises(ValueError):
                c.aggregate(plan, bad)
        for key in ("sha", "plan_digest", "source", "node_image", "job_url"):
            with self.subTest(key=key), self.assertRaises(ValueError):
                c.aggregate(plan, [dict(rows[0], **{key: "stale"}), *rows[1:]])
        for mutate in (lambda x: x.pop(), lambda x: x.reverse(),
                       lambda x: x[0].update(seconds=float("nan")),
                       lambda x: x[1]["agents"].pop("gateway"),
                       lambda x: x[2]["agents"].update(worker=x[0]["agents"]["worker"]),
                       lambda x: x[3]["components"].pop("gantry"),
                       lambda x: x[3]["components"]["gantry"]["main"].update(running=[]),
                       lambda x: x[3]["components"]["gantry"]["main"].update(running=["sha256:" + "f" * 64]),
                       lambda x: x[2]["identity"]["nodes"].pop(pair.CONTROL)):
            bad = deepcopy(rows)
            mutate(bad[0]["checkpoints"])
            with self.assertRaises(ValueError):
                c.aggregate(plan, bad)

    def test_numeric_final_versions_only(self):
        releases = finals("v0.9.0", "v0.10.0", "v0.11.0-rc.1")
        self.assertEqual(c.sources("v0.11.0", releases), ["v0.10.0", "v0.9.0"])
        releases += finals("v0.10.03", "v0.10.2+build", "v0.12.0", "v0.11.0")
        releases += [dict(finals("v0.10.1")[0], draft=True),
                     dict(finals("v0.10.2")[0], prerelease=True)]
        self.assertEqual(c.sources("v0.11.0", releases), ["v0.10.0", "v0.9.0"])

    def test_rc_draft_uses_only_stable_sources_below_its_core(self):
        target, sha = "v0.11.0-rc.12", "a" * 40
        releases = finals("v0.9.0", "v0.10.0", "v0.11.0-rc.11", "v0.11.0")
        candidate = dict(tag_name=target, draft=True, prerelease=True)
        releases.append(candidate)
        self.assertEqual(c.sources(target, releases), ["v0.10.0", "v0.9.0"])
        self.assertEqual(c.sources("v0.11.1-rc.1", releases), ["v0.11.0", "v0.10.0"])
        self.assertEqual(c.select_release(releases, target, sha, sha), candidate)
        with self.assertRaises(ValueError):
            c.select_release(releases, target, sha, "b" * 40)
        candidate["prerelease"] = False
        with self.assertRaises(ValueError):
            c.select_release(releases, target, sha, sha)
        for suffix in ("-rc.0", "-rc.01", "-beta.1", "-rc1"):
            with self.assertRaises(ValueError):
                c.sources("v0.11.0" + suffix, releases)

    def test_only_manual_published_releases_are_redeploys(self):
        sha = "a" * 40
        for tag in ("v0.11.0", "v0.11.0-rc.1"):
            release = dict(tag_name=tag, draft=False, prerelease="-" in tag)
            with patch.object(c, "tag_sha", return_value=sha), \
                    patch.object(c, "release_list", return_value=[release]):
                self.assertEqual(c.mode(tag, sha, "workflow_dispatch"), "redeploy")
                with self.assertRaises(ValueError):
                    c.mode(tag, sha, "workflow_run")
                with self.assertRaises(ValueError):
                    c.mode(tag, "b" * 40, "workflow_dispatch")
                release["draft"] = True
                for event in ("workflow_dispatch", "workflow_run"):
                    self.assertEqual(c.mode(tag, sha, event), "draft")

    def test_legacy_prerelease_can_only_be_redeployed(self):
        tag, sha = "v0.1.2-beta.1", "a" * 40
        release = dict(tag_name=tag, draft=False, prerelease=True)
        releases = [release]
        with patch.object(c, "tag_sha", return_value=sha), \
                patch.object(c, "release_list", return_value=releases):
            self.assertEqual(c.mode(tag, sha, "workflow_dispatch"), "redeploy")
            releases.append(dict(release, draft=True))
            with self.assertRaises(ValueError):
                c.mode(tag, sha, "workflow_dispatch")
            releases.pop(0)
            with self.assertRaises(ValueError):
                c.mode(tag, sha, "workflow_dispatch")

    def test_patch_and_platform_matrix(self):
        releases = finals("v0.10.0", "v0.11.0")
        platforms = json.loads(Path(__file__).with_name("platforms.json").read_text())
        self.assertEqual(c.sources("v0.11.1", releases), ["v0.11.0", "v0.10.0"])
        result = c.plan("v0.11.1", releases, platforms)
        self.assertTrue(result["missing_second_baseline"])
        self.assertEqual(result["include"], [
            dict(source=s, target="v0.11.1", **p) for s in ("v0.11.0", "v0.10.0") for p in platforms])
        for invalid in ([], platforms * 2, [dict(platforms[0], node_image="kindest/node:latest")],
                        [dict(platforms[0], kubernetes="v1.34.0")]):
            with self.assertRaises(ValueError):
                c.plan("v0.11.1", releases, invalid)

    def test_all_pins_cross_two_distinct_same_line_baselines(self):
        releases = finals("v0.10.8", "v0.11.0", "v0.11.1", "v0.11.2", "v0.11.2")
        platforms = json.loads(Path(__file__).with_name("platforms.json").read_text())
        minors = {p["kubernetes"].rsplit(".", 1)[0] for p in platforms}
        self.assertLessEqual({"v1.35", "v1.36", "v1.37"}, minors)
        next_version = f"v1.{max(int(m.split('.')[1]) for m in minors) + 1}.0"
        extra = dict(platform="linux-amd64", kubernetes=next_version,
                     node_image=f"kindest/node:{next_version}@sha256:" + "a" * 64)
        for pins in (platforms, platforms + [extra]):
            with self.subTest(pins=len(pins)):
                result = c.plan("v0.11.3", releases, pins)
                self.assertFalse(result["missing_second_baseline"])
                self.assertEqual(result["include"], [
                    dict(source=s, target="v0.11.3", **p)
                    for s in ("v0.11.2", "v0.11.1", "v0.10.8") for p in pins])

    def test_patch_uses_latest_published_minor_without_crossing_major(self):
        releases = finals("v0.99.0", "v1.30.9", "v1.30.10", "v1.32.0", "v1.33.0")
        releases.extend([dict(finals("v1.31.0")[0], draft=True),
                         dict(finals("v1.31.1")[0], prerelease=True)])
        self.assertEqual(c.sources("v1.32.1", releases), ["v1.32.0", "v1.30.10"])
        self.assertEqual(c.sources("v1.30.11", releases), ["v1.30.10", "v1.30.9"])

    def test_insufficient_or_invalid(self):
        for target in ("v0.11.1", "v0.11.0", "v0.11.0-rc.1", "v0.011.0"):
            with self.subTest(target=target), self.assertRaises(ValueError):
                c.sources(target, finals("v0.10.0"))

    def test_draft_requires_explicit_matching_commit(self):
        releases = finals("v0.11.0")
        releases[0]["draft"] = True
        sha = "a" * 40
        with self.assertRaises(ValueError):
            c.select_release(releases, "v0.11.0", sha)
        with self.assertRaises(ValueError):
            c.select_release(releases, "v0.11.0", sha, "b" * 40)
        self.assertEqual(c.select_release(releases, "v0.11.0", sha, sha), releases[0])

    def test_check_all_digests_before_extracting(self):
        with tempfile.TemporaryDirectory(dir=".") as tmp:
            root = Path(tmp)
            source, target = "v0.10.0", "v0.11.0"
            result = {"include": [dict(source=source, target=target)], "releases": {}}
            for tag in (source, target):
                folder = root / tag
                folder.mkdir()
                with tarfile.open(folder / c.CLI, "w:gz") as archive:
                    member = tarfile.TarInfo("kubectl-unbounded")
                    member.size = 3
                    archive.addfile(member, io.BytesIO(b"cli"))
                (folder / c.AGENT).write_bytes(b"agent")
                result["releases"][tag] = {"assets": {
                    p.name: "sha256:" + hashlib.sha256(p.read_bytes()).hexdigest()
                    for p in folder.iterdir()}}
            data = json.dumps(result).encode()
            (root / "plan.json").write_bytes(data)
            digest = hashlib.sha256(data).hexdigest()
            (root / target / c.AGENT).write_bytes(b"wrong")
            with self.assertRaisesRegex(ValueError, "digest"):
                c.unpack(root, digest, source, target)
            self.assertFalse((root / source / "kubectl-unbounded").exists())
            (root / target / c.AGENT).write_bytes(b"agent")
            with self.assertRaisesRegex(ValueError, "digest"):
                c.unpack(root, "0" * 64, source, target)
            c.unpack(root, digest, source, target)
            self.assertEqual((root / target / "kubectl-unbounded").read_bytes(), b"cli")

    def test_stage_freezes_verified_release_identities(self):
        releases = finals("v0.11.0", "v0.11.1")
        releases[1]["draft"] = True
        sha = "b" * 40
        image = {"reference": "example/operator:v0.11.1", "digest": "sha256:" + "1" * 64}
        payload = {c.AGENT: b"agent", c.CLI: b"cli"}
        for i, release in enumerate(releases):
            tag = release["tag_name"]
            release["id"] = i + 10
            blobs = [f"unbounded-release-bom-{tag}.json", f"unbounded-manifests-{tag}.tar.gz",
                     f"unbounded-operator-{tag}.yaml", f"gantry-{tag[1:]}.tgz", "checksums.txt"]
            for name in blobs:
                payload[name] = b"blob"
                payload[name + ".bundle.json"] = b"signature"
            payload[blobs[0]] = json.dumps({"images": [image], "artifacts": [{"name": blobs[3]}]}).encode()
        payload["checksums.txt"] = "".join(
            f"{hashlib.sha256(payload[name]).hexdigest()}  {name}\n"
            for name in (c.CLI, c.AGENT)).encode()
        assets = [dict(name=name, id=i, digest="sha256:" + hashlib.sha256(data).hexdigest())
                  for i, (name, data) in enumerate(payload.items())]

        def download(asset_id, path):
            path.write_bytes(payload[assets[asset_id]["name"]])

        with tempfile.TemporaryDirectory(dir=".") as tmp, \
                patch.object(c, "release_list", return_value=releases), \
                patch.object(c, "tag_sha", return_value=sha), \
                patch.object(c, "asset_list", return_value=assets), \
                patch.object(c, "download", side_effect=download), \
                patch.object(c, "verify") as verifier, \
                patch.object(c.subprocess, "check_output", return_value=image["digest"]) as inspect, \
                patch.object(pair, "release_inventory", return_value=({"gantry": ("Deployment", {"main": image})}, {})):
            root = Path(tmp) / "staged"
            verifier.side_effect = ValueError("signature rejected")
            with self.assertRaisesRegex(ValueError, "signature rejected"):
                c.stage(root, "v0.11.1", sha)
            self.assertFalse((root / "plan.json").exists())
            verifier.side_effect = None
            root = Path(tmp) / "verified"
            c.stage(root, "v0.11.1", sha)
            result = json.loads((root / "plan.json").read_text())
            candidate = result["releases"]["v0.11.1"]
            self.assertEqual(candidate["sha"], sha)
            self.assertEqual(candidate["images"], [image])
            self.assertEqual(candidate["assets"][c.AGENT], "sha256:" + hashlib.sha256(b"agent").hexdigest())
            self.assertIn("gantry-0.11.1.tgz", candidate["assets"])
            self.assertIn("v0.11.0", result["releases"])

            c.revalidate(result, "v0.11.1", sha)
            inspect.return_value = "sha256:" + "2" * 64
            with self.assertRaisesRegex(ValueError, "image tag changed"):
                c.revalidate(result, "v0.11.1", sha)
            inspect.return_value = image["digest"]
            c.revalidate(result, "v0.11.1", sha, root / "v0.11.1")
            (root / "v0.11.1" / c.CLI).write_bytes(b"stale")
            with self.assertRaisesRegex(ValueError, "digest mismatch"):
                c.revalidate(result, "v0.11.1", sha, root / "v0.11.1")
            original = assets[0]["digest"]
            assets[0]["digest"] = "sha256:" + "0" * 64
            with self.assertRaises(ValueError):
                c.revalidate(result, "v0.11.1", sha)
            assets[0]["digest"] = original
            releases[0]["draft"] = True
            with self.assertRaises(ValueError):
                c.revalidate(result, "v0.11.1", sha)
            releases[0]["draft"] = False
            releases.extend(finals("v0.9.0", "v0.8.0"))
            with self.assertRaisesRegex(ValueError, "baseline"):
                c.revalidate(c.resolve("v0.12.0", finals("v0.9.0", "v0.8.0")), "v0.12.0", sha)
            del releases[2:]

            bom = "unbounded-release-bom-v0.11.1.json"
            asset = next(a for a in assets if a["name"] == bom)
            original = payload[bom]
            payload[bom] = json.dumps({"images": [image]}).encode()
            asset["digest"] = "sha256:" + hashlib.sha256(payload[bom]).hexdigest()
            with self.assertRaisesRegex(ValueError, "chart"):
                c.stage(Path(tmp) / "undeclared", "v0.11.1", sha)
            payload[bom] = original
            asset["digest"] = "sha256:" + hashlib.sha256(original).hexdigest()

            payload[c.AGENT] = b"changed"
            with self.assertRaisesRegex(ValueError, "digest mismatch"):
                c.stage(Path(tmp) / "changed", "v0.11.1", sha)
            assets[0]["digest"] = "sha256:" + hashlib.sha256(payload[c.AGENT]).hexdigest()
            with self.assertRaisesRegex(ValueError, "signed checksum"):
                c.stage(Path(tmp) / "unsigned", "v0.11.1", sha)
