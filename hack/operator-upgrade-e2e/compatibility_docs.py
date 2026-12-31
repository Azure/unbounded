# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

"""Preview verified upgrade records or propose the published tag's record for review."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess

import compatibility as c
from release_pair import STANDARD


PAGE = Path("docs/content/reference/compatibility.md")
HEADER = """---
title: "Unbounded compatibility matrix"
description: "Direct upgrades tested on the standard Unbounded deployment."
---

These component combinations passed all upgrade checkpoints on Linux amd64.
Agent covers both worker and gateway. Select a Kubernetes version in the upgrade
paths table to see the test job. Results do not guarantee uninterrupted service
or support for untested versions, profiles or rollback.
"""
COMPONENTS = ("unbounded-operator", "machina-controller", "unbounded-net-controller",
              "unbounded-net-node", "gantry", "token-refresher")
SECTION = re.compile(r"<!-- compatibility (\S+) -->\n(.*?)\n<!-- /compatibility \1 -->", re.S)


def component_version(containers):
    versions = {}
    for name, image in sorted(containers.items()):
        ref = image["reference"]
        path, _, digest = ref.partition("@")
        tag = path.rsplit("/", 1)[-1].partition(":")[2]
        versions[name] = tag or digest or ref
    if len(set(versions.values())) == 1:
        return next(iter(versions.values()))
    return "<br>".join(f"{name}: {version}" for name, version in versions.items())


def update_history(existing, tag, body):
    matches = list(SECTION.finditer(existing))
    records = {m[1]: m[2] for m in matches}
    if (len(matches) != len(records) or len(matches) != existing.count("<!-- compatibility ")
            or len(matches) != existing.count("<!-- /compatibility ")):
        raise ValueError("ambiguous compatibility section")
    records[tag] = body
    latest = max((t for t in records if c.FINAL.fullmatch(t)), key=c.version, default=None)

    def order(t):
        return t == latest, c.version(t), int(t.partition("-rc.")[2] or 0)

    sections = []
    for t in sorted(records, key=order, reverse=True):
        content = records[t]
        wrapper = f"<details>\n<summary>{t}</summary>\n\n"
        if t != latest and not content.startswith(wrapper):
            content = f"{wrapper}{content}\n\n</details>"
        sections.append(f"<!-- compatibility {t} -->\n{content}\n<!-- /compatibility {t} -->")
    # Replace only generated blocks, leaving hand-written notes untouched.
    blocks = iter(sections)
    page = SECTION.sub(lambda _: next(blocks), existing or HEADER)
    if len(sections) > len(matches):
        page = page.rstrip() + "\n\n" + next(blocks) + "\n"
    return page


def images(components, operator):
    items = []
    for name, containers in sorted(components.items()):
        if (name == "unbounded-operator") != operator:
            continue
        if not containers:
            raise ValueError("missing container versions")
        for container, image in sorted(containers.items()):
            ref = image["reference"]
            if not re.fullmatch(r"[\w.-]+", container) or not re.fullmatch(r"[\w./:@-]+", ref):
                raise ValueError("invalid container or image")
            items.append(f"`{name}/{container}: {ref}`")
    return "<br>".join(items)


def render(existing: str, evidence: dict, forced: bool, *, maintenance=False) -> str:
    try:
        plan = evidence["plan"]
        tag = plan["target"]
        expected = c.resolve(tag, [dict(tag_name=s, draft=False, prerelease=False) for s in plan["sources"]])
        if (any(plan[k] != v for k, v in expected.items())
                or evidence != c.aggregate(plan, evidence["results"])
                or any(r["components"].keys() != STANDARD for r in plan["releases"].values())):
            raise ValueError("invalid compatibility evidence")
    except (KeyError, TypeError, AttributeError) as exc:
        raise ValueError("malformed compatibility evidence") from exc

    lines = [f"## [{tag}](https://github.com/{c.REPO}/releases/tag/{tag})", ""]
    if forced:
        lines.extend(["**Forced publication:** a green soak and smoke suite were not required.", ""])
    if maintenance:
        lines.extend(["Release branch: soak and smoke tests were skipped.", ""])
    if plan["missing_second_baseline"]:
        lines.extend(["No second baseline was available on this patch line.", ""])
    results = sorted(evidence["results"], key=lambda r: c.version(r["kubernetes"]), reverse=True)
    lines.extend(["### Component compatibility", "",
                  "| Kubernetes | Operator | Machina | Net Controller | Net Node | Gantry | Token Refresher | Agent |",
                  "|---|---|---|---|---|---|---|---|"])
    combinations = {}
    paths = {}
    for row in results:
        patch = row["kubernetes"]
        final = row["checkpoints"][-1]
        versions = [component_version(final["components"][name]) for name in COMPONENTS]
        versions.append(final["agents"]["worker"]["version"])
        combinations.setdefault((patch, *versions), None)
        paths.setdefault(row["source"], []).append(f"[{patch}]({row['job_url']})")
    for combination in combinations:
        lines.append("| " + " | ".join(combination) + " |")

    lines.extend(["", "### Verified upgrade paths", "",
                  "| From | To | Tested Kubernetes versions (job links) |", "|---|---|---|"])
    for source, jobs in paths.items():
        lines.append(f"| {source} | {tag} | {', '.join(jobs)} |")

    lines.extend(["", "<details>", "<summary>Component versions and upgrade checkpoints</summary>", "",
                  "| Kubernetes | Direct upgrade | Checkpoint | Operator | Managed components | Worker / gateway agent | Evidence |",
                  "|---|---|---|---|---|---|---|"])
    for row in results:
        for check in row["checkpoints"]:
            agents, components = check["agents"], check["components"]
            lines.append(f"| {row['kubernetes']} | {row['source']} → {tag} | {check['phase']} | "
                         f"{images(components, True)} | {images(components, False)} | "
                         f"{agents['worker']['version']} / {agents['gateway']['version']} | [job]({row['job_url']}) |")
    return update_history(existing, tag, "\n".join([*lines, "", "</details>"]))


def run(*args):
    return subprocess.check_output(args, text=True, timeout=120).strip()


def ensure_pr(tag, branch):
    url = run("gh", "api", f"{c.API}/pulls?state=open&base=main&head=Azure:{branch}", "--jq", ".[].html_url")
    if not url:
        url = run("gh", "pr", "create", "--repo", c.REPO, "--base", "main", "--head", branch,
                  "--title", f"docs: record verified upgrades to {tag}",
                  "--body", "Review the checkpoint versions and linked jobs before merging.")
    print(url)


def propose(evidence):
    env = os.environ
    tag = env["TAG"]
    prefix = f"https://github.com/{c.REPO}/actions/runs/{env['GITHUB_RUN_ID']}/job/"
    if (env["GITHUB_REPOSITORY"] != c.REPO or env["GITHUB_REF"] != "refs/heads/main"
            or tag != evidence["plan"]["target"] or env["FORCED"] not in ("true", "false")
            or env["FROM_MAIN"] not in ("true", "false")
            or any(r["sha"] != env["SHA"] or not r["job_url"].startswith(prefix) for r in evidence["results"])):
        raise ValueError("untrusted context or wrong release evidence")
    existing = PAGE.read_text() if PAGE.exists() else ""
    page = render(existing, evidence, env["FORCED"] == "true", maintenance=env["FROM_MAIN"] == "false")
    if page == existing:
        print(f"{tag} already recorded on main")
        return

    branch = f"docs/compatibility-{tag}"
    ref = f"refs/heads/{branch}"
    git = ("git", "-c", "credential.helper=!gh auth git-credential")
    previous = run(*git, "ls-remote", "origin", ref).partition("\t")[0]
    PAGE.write_text(page)
    run("git", "add", "--", str(PAGE))
    if previous:
        run(*git, "fetch", "--depth=1", "origin", ref)
        if run("git", "rev-parse", "FETCH_HEAD^{tree}") == run("git", "write-tree"):
            ensure_pr(tag, branch)
            return
    run("git", "-c", "user.name=github-actions[bot]",
        "-c", "user.email=41898282+github-actions[bot]@users.noreply.github.com",
        "commit", "-m", f"docs: record verified upgrades to {tag}", "--", str(PAGE))
    run(*git, "push", f"--force-with-lease={ref}:{previous}", "origin", f"HEAD:{ref}")
    ensure_pr(tag, branch)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("file", type=Path)
    parser.add_argument("--propose", action="store_true")
    args = parser.parse_args()
    if args.propose:
        c.check_digest(args.file, "sha256:" + os.environ["DIGEST"])
        propose(json.loads(args.file.read_text()))
    else:
        print(render("", json.loads(args.file.read_text()), False))
