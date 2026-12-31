# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

import hashlib
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import compatibility as c
import release_pair as pair
import compatibility_docs as docs


def fixture(target="v0.32.0"):
    tags = ["v0.31.0", "v0.30.0"] if target == "v0.32.0" else ["v0.32.0"]
    plan = c.resolve(target, [dict(tag_name=t, draft=False, prerelease=False) for t in tags])
    plan["releases"] = {}
    for i, tag in enumerate([target, *tags]):
        digest = "sha256:" + str(i) * 64
        components = {}
        for name in pair.STANDARD:
            version = "3.7.2" if name == "gantry" else tag
            components[name] = {"main": dict(reference=f"example/{name}:{version}", digest=digest)}
        plan["releases"][tag] = dict(sha=str(i) * 40, assets={c.AGENT: digest}, components=components)
    nodes = [pair.CONTROL, pair.KIND_WORKER, pair.GW_NODE, "operator-pair-vm"]
    identity = dict(sites={s: str(i) * 36 for i, s in enumerate(("default", "gateway", "cluster"))},
                    nodes={n: str(i) * 36 for i, n in enumerate(nodes)},
                    cidrs={n: f"10.244.{i}.0/24" for i, n in enumerate(nodes)})
    results = []
    for j, row in enumerate(plan["include"]):
        source = row["source"]
        checks = []
        for i, phase in enumerate(pair.PHASES):
            images = plan["releases"][target if i else source]["components"]
            components = {n: {"main": dict(v["main"], running=[v["main"]["digest"]])} for n, v in images.items()}
            agents = {}
            for role, step in (("worker", 2), ("gateway", 3)):
                tag = target if i >= step else source
                agents[role] = dict(version=tag, digest=plan["releases"][tag]["assets"][c.AGENT])
            checks.append(dict(phase=phase, seconds=2, identity=identity, components=components, agents=agents))
        results.append(dict(row, checkpoints=checks, schema_version=1, sha="0" * 40,
                            plan_digest=hashlib.sha256(c.encode(plan)).hexdigest(),
                            job_url=f"https://github.com/Azure/unbounded/actions/runs/1/job/{j+1}"))
    return c.aggregate(plan, results)


class CompatibilityDocsTest(unittest.TestCase):
    def test_exact_versions_links_and_history(self):
        e = fixture()
        page = docs.render("", e, False)
        self.assertEqual(docs.render(page, e, False), page)
        jobs = {(r["kubernetes"], r["source"]): r["job_url"] for r in e["results"]}
        patches = sorted({k for k, _ in jobs}, key=c.version)
        summary, _, details = page.partition("<details>")
        self.assertTrue(details.startswith("\n<summary>"))
        self.assertIn("</summary>\n\n| Kubernetes", details)
        self.assertIn("\n\n</details>\n", details)
        matrix, paths = summary.split("### Verified upgrade paths")
        self.assertEqual(
            [line for line in matrix.splitlines() if line.startswith("| v")],
            [f"| {k} | v0.32.0 | v0.32.0 | v0.32.0 | v0.32.0 | 3.7.2 | v0.32.0 | v0.32.0 |"
             for k in reversed(patches)],
        )
        self.assertNotIn("example/", summary)
        for source in ("v0.31.0", "v0.30.0"):
            links = ", ".join(f"[{k}]({jobs[k, source]})" for k in reversed(patches))
            self.assertIn(f"| {source} | v0.32.0 | {links} |", paths)
        rows = [line.strip("| ").split(" | ") for line in details.splitlines() if line.startswith("| v")]
        self.assertEqual(
            [(row[0], row[1], row[2], row[-1]) for row in rows],
            [(k, f"{source} → v0.32.0", phase, f"[job]({jobs[k, source]})")
             for k in reversed(patches) for source in ("v0.31.0", "v0.30.0")
             for phase in ("source", "managed", "worker", "complete")],
        )
        self.assertIn("example/gantry:3.7.2", page)
        self.assertIn("example/unbounded-operator:v0.31.0", page)
        self.assertIn("v0.32.0 / v0.30.0", page)
        history = docs.render(page, fixture("v0.32.1-rc.1"), False)
        self.assertIn("second baseline", history)
        forced = docs.render(history + "\nCustom note\n", e, True)
        self.assertIn("Forced publication", forced)
        self.assertIn("soak", forced)
        self.assertIn("smoke", forced)
        self.assertIn("v0.32.1-rc.1", forced)
        self.assertIn("Custom note", forced)
        self.assertTrue(forced.endswith(history[len(page):] + "\nCustom note\n"))
        self.assertEqual(forced.count("<details>"), 3)
        self.assertLess(forced.index("Forced publication"), forced.index("<details>"))

    def test_latest_stable_stays_visible_after_old_patch_or_rc_retry(self):
        page = docs.render("", fixture(), False)
        latest = fixture("v0.32.1")
        page = docs.render(page, latest, False)
        page = docs.render(page, fixture("v0.32.2-rc.1"), False)
        self.assertIn("## [v0.32.1]", page.partition("<details>")[0])
        for tag in ("v0.32.0", "v0.32.2-rc.1"):
            self.assertIn(f"<details>\n<summary>{tag}</summary>", page)
        self.assertEqual(docs.render(page, fixture(), False), page)
        self.assertEqual(docs.render(page, latest, False), page)
        with self.assertRaises(ValueError):
            docs.render(page + page, latest, False)

    def test_rejects_invalid_evidence(self):
        for change in (lambda e: e.update(schema_version=2), lambda e: e.update(plan_digest="stale"),
                       lambda e: e["results"].pop(), lambda e: e["results"][0]["checkpoints"].pop(),
                       lambda e: e["results"][1]["checkpoints"][2]["agents"]["worker"].update(version="old")):
            e = fixture()
            change(e)
            with self.assertRaises(ValueError):
                docs.render("", e, False)

    def test_reuse_open_pr(self):
        with patch.object(docs, "run", return_value="https://github.com/Azure/unbounded/pull/1") as run:
            docs.ensure_pr("v0.32.0", "docs/compatibility-v0.32.0")
            run.assert_called_once()
            self.assertIn("Azure:docs/compatibility-v0.32.0", " ".join(run.call_args.args))

    def test_first_push_and_updated_tree_lease_the_observed_branch_tip(self):
        env = dict(GITHUB_REPOSITORY="Azure/unbounded", GITHUB_REF="refs/heads/main",
                   GITHUB_RUN_ID="1", TAG="v0.32.0", SHA="0" * 40, FORCED="false", FROM_MAIN="true")
        ref = "refs/heads/docs/compatibility-v0.32.0"
        for previous in ("", "a" * 40):
            def command(*args):
                if "ls-remote" in args:
                    self.assertEqual(args[-2:], ("origin", ref))
                    return f"{previous}\t{ref}" if previous else ""
                if "rev-parse" in args:
                    return "b" * 40
                if "write-tree" in args:
                    return "c" * 40
                return ""

            with self.subTest(previous=previous), tempfile.TemporaryDirectory() as folder, \
                    patch.dict(os.environ, env), patch.object(docs, "PAGE", Path(folder) / "page.md"), \
                    patch.object(docs, "run", side_effect=command) as run:
                docs.propose(fixture())
                pushes = [call.args[-4:] for call in run.call_args_list if "push" in call.args]
                self.assertEqual(pushes, [("push", f"--force-with-lease={ref}:{previous}", "origin", f"HEAD:{ref}")])

    def test_retry_after_pr_creation_failure_does_not_rewrite_identical_branch(self):
        env = dict(GITHUB_REPOSITORY="Azure/unbounded", GITHUB_REF="refs/heads/main",
                   GITHUB_RUN_ID="1", TAG="v0.32.0", SHA="0" * 40, FORCED="true", FROM_MAIN="false")
        with tempfile.TemporaryDirectory() as folder, patch.dict(os.environ, env), \
                patch.object(docs, "PAGE", Path(folder) / "page.md"), patch.object(docs, "run") as run:
            run.side_effect = lambda *args: "" if "api" in args else "a" * 40
            docs.propose(fixture())
            self.assertIn("Forced publication", docs.PAGE.read_text())
            self.assertIn("smoke tests were skipped", docs.PAGE.read_text())
            self.assertFalse(any("push" in call.args for call in run.call_args_list))
            self.assertEqual(run.call_args.args[:3], ("gh", "pr", "create"))

    def test_proposal_requires_trusted_run_and_bound_candidate(self):
        env = dict(GITHUB_REPOSITORY="Azure/unbounded", GITHUB_REF="refs/heads/main",
                   GITHUB_RUN_ID="1", TAG="v0.32.0", SHA="0" * 40, FORCED="false", FROM_MAIN="true")
        e = fixture()
        for key, value in (("GITHUB_REPOSITORY", "test/repo"), ("GITHUB_REF", "refs/heads/other"),
                           ("SHA", "a" * 40), ("TAG", "v0.32.1"), ("GITHUB_RUN_ID", "2")):
            with patch.dict(os.environ, dict(env, **{key: value})), self.assertRaises(ValueError):
                docs.propose(e)
