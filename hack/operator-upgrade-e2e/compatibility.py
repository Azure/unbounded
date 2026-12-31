# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

"""Freeze verified release inputs without executing any release payload."""

import argparse
import hashlib
from ipaddress import ip_network
import json
import math
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile


REPO = "Azure/unbounded"
API = f"repos/{REPO}"
CLI = "kubectl-unbounded-linux-amd64.tar.gz"
AGENT = "unbounded-agent-linux-amd64"
FINAL = re.compile(r"v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")
CANDIDATE = re.compile(FINAL.pattern + r"(?:-rc\.[1-9][0-9]*)?")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
JOB_URL = re.compile(r"https://github\.com/[\w.-]+/[\w.-]+/actions/runs/\d+/job/\d+")


def version(tag):
    match = CANDIDATE.fullmatch(tag)
    if not match:
        raise ValueError(f"not a final or rc.N release: {tag}")
    return tuple(map(int, match.groups()))


def sources(target: str, releases: list[dict]) -> list[str]:
    candidate = version(target)
    tags = {r["tag_name"] for r in releases if r["draft"] is False
            and r["prerelease"] is False and FINAL.fullmatch(r["tag_name"])}
    eligible = [tag for tag in tags if version(tag) < candidate and
                (not candidate[2] or version(tag)[:2] == candidate[:2])]
    if not eligible or (not candidate[2] and len(eligible) < 2):
        raise ValueError(f"insufficient stable baselines for {target}")
    selected = sorted(eligible, key=version, reverse=True)[:2]
    if candidate[2]:
        previous = [tag for tag in tags if version(tag)[0] == candidate[0]
                    and version(tag)[1] < candidate[1]]
        if previous:
            selected.append(max(previous, key=version))
    return selected


def plan(target: str, releases: list[dict], platforms: list[dict]) -> dict:
    selected = sources(target, releases)
    seen = set()
    for p in platforms:
        k8s = p["kubernetes"]
        prefix = f"kindest/node:{k8s}@"
        if (set(p) != {"platform", "kubernetes", "node_image"} or
                p["platform"] != "linux-amd64" or not FINAL.fullmatch(k8s) or
                k8s in seen or not p["node_image"].startswith(prefix) or
                not DIGEST.fullmatch(p["node_image"][len(prefix):])):
            raise ValueError("invalid or duplicate Kubernetes platform pin")
        seen.add(k8s)
    if not seen:
        raise ValueError("no reviewed platforms")
    return {"schema_version": 1, "sources": selected, "target": target,
            "missing_second_baseline": len(selected) == 1 or (
                bool(version(target)[2]) and version(selected[1])[:2] != version(target)[:2]),
            "include": [dict(source=s, target=target, **p) for s in selected for p in platforms]}


def select_release(releases, tag, sha, draft_sha=None):
    matches = [r for r in releases if r["tag_name"] == tag]
    if (not CANDIDATE.fullmatch(tag) or len(matches) != 1
            or matches[0]["draft"] is not (draft_sha is not None)
            or matches[0]["prerelease"] is not ("-rc." in tag)
            or not re.fullmatch("[a-f0-9]{40}", sha)
            or (draft_sha is not None and sha != draft_sha)):
        raise ValueError(f"missing, ambiguous or mismatched release: {tag}")
    return matches[0]


def mode(tag, sha, event):
    matches = [r for r in release_list() if r["tag_name"] == tag]
    if not re.fullmatch("[a-f0-9]{40}", sha) or tag_sha(tag) != sha:
        raise ValueError("resolved tag moved")
    # Historical published tags can predate the rc.N policy. Never qualify them as drafts.
    if event == "workflow_dispatch" and len(matches) == 1 and matches[0]["draft"] is False:
        return "redeploy"
    select_release(matches, tag, sha, sha)
    return "draft"


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def check_digest(path, expected):
    if "sha256:" + sha256(path) != expected:
        raise ValueError(f"digest mismatch: {path.name}")


def paginated(endpoint, fields):
    lines = subprocess.check_output(
        ["gh", "api", "--paginate", f"{API}/{endpoint}?per_page=100",
         "--jq", f".[] | {{{fields}}} | @json"], text=True, timeout=180)
    return [json.loads(line) for line in lines.splitlines()]


def release_list():
    return paginated("releases", "id,tag_name,draft,prerelease")


def asset_list(release_id):
    return paginated(f"releases/{release_id}/assets", "id,name,digest")


def tag_sha(tag):
    return subprocess.check_output(
        ["gh", "api", f"{API}/commits/refs/tags/{tag}", "--jq", ".sha"],
        text=True, timeout=60).strip()


def download(asset_id, path):
    with path.open("xb") as stream:
        subprocess.run(["gh", "api", "-H", "Accept: application/octet-stream",
                        f"{API}/releases/assets/{asset_id}"], stdout=stream, check=True, timeout=180)


def verify(folder, tag, sha):
    verifier = Path(__file__).resolve().parents[1] / "release" / "verify-release-artifacts.sh"
    env = os.environ.copy()
    env.pop("GH_TOKEN", None)
    env.pop("GITHUB_TOKEN", None)
    env.update(GITHUB_REPOSITORY=REPO, CHECKSUM_FILES=f"{CLI} {AGENT}",
               RELEASE_ASSETS_FILE=str(folder / "assets.txt"))
    subprocess.run(["bash", verifier, tag, sha, folder], env=env, check=True, timeout=900)


def stage_release(root, releases, tag, draft_sha):
    from release_pair import release_inventory

    sha = tag_sha(tag)
    release = select_release(releases, tag, sha, draft_sha)
    assets = asset_list(release["id"])
    by_name = {asset["name"]: asset for asset in assets}
    if len(by_name) != len(assets) or any(len(n.splitlines()) != 1 or "\n" in n or "\r" in n
                                         for n in by_name):
        raise ValueError(f"ambiguous asset list for {tag}")
    folder = root / tag
    folder.mkdir()
    (folder / "assets.txt").write_text("\n".join(sorted(by_name)) + "\n")
    bom = f"unbounded-release-bom-{tag}.json"
    blobs = [bom, f"unbounded-manifests-{tag}.tar.gz", f"unbounded-operator-{tag}.yaml",
             "checksums.txt"]
    chart = f"gantry-{tag[1:]}.tgz"
    if chart in by_name:
        blobs.append(chart)
    digests = {}
    for name in [CLI, AGENT, *blobs, *(n + ".bundle.json" for n in blobs)]:
        asset = by_name.get(name)
        if not asset or not DIGEST.fullmatch(asset["digest"] or ""):
            raise ValueError(f"missing asset or digest for {tag}: {name}")
        download(asset["id"], folder / name)
        check_digest(folder / name, asset["digest"])
        digests[name] = asset["digest"]
    verify(folder, tag, sha)
    # Require exact signed filenames, not a prefix such as an SBOM sibling.
    checksums = (folder / "checksums.txt").read_text().splitlines()
    for name in (CLI, AGENT):
        if f"{digests[name].removeprefix('sha256:')}  {name}" not in checksums:
            raise ValueError(f"missing signed checksum for {tag}: {name}")
    manifest = json.loads((folder / bom).read_text())
    if chart in by_name and chart not in {a["name"] for a in manifest.get("artifacts", [])}:
        raise ValueError(f"undeclared chart for {tag}")
    images = manifest["images"]
    if not images or not all(i["reference"] and DIGEST.fullmatch(i["digest"]) for i in images):
        raise ValueError(f"missing image identity for {tag}")
    result = {"sha": sha, "id": release["id"], "images": images, "assets": digests,
              "inventory": {name: a["digest"] for name, a in by_name.items()}}
    workloads, _ = release_inventory(folder, result)
    result["components"] = {name: containers for name, (_, containers) in workloads.items()}
    return result


def resolve(target, releases):
    platforms = json.loads(Path(__file__).with_name("platforms.json").read_text())
    return plan(target, releases, platforms)


def encode(value):
    return (json.dumps(value, sort_keys=True, indent=2, allow_nan=False) + "\n").encode()


def stage(root, target, draft_sha=None):
    releases = release_list()
    result = resolve(target, releases)
    root.mkdir()
    result["releases"] = {
        tag: stage_release(root, releases, tag, draft_sha if tag == target else None)
        for tag in [target, *result["sources"]]
    }
    path = root / "plan.json"
    path.write_bytes(encode(result))
    return sha256(path)


def check_image_tags(images):
    for image in images:
        ref = image["reference"]
        digest = subprocess.check_output(
            ["docker", "buildx", "imagetools", "inspect", "--format", "{{.Manifest.Digest}}", ref],
            text=True, timeout=60).strip()
        if digest != image["digest"]:
            raise ValueError(f"image tag changed: {ref}")


def revalidate(plan, target, draft_sha, dist=None):
    releases = release_list()
    current = resolve(target, releases)
    if any(plan[key] != value for key, value in current.items()):
        raise ValueError("qualification baseline or platform changed")
    for tag in [*current["sources"], target]:
        frozen = plan["releases"][tag]
        sha = tag_sha(tag)
        live = select_release(releases, tag, sha, draft_sha if tag == target else None)
        assets = asset_list(live["id"])
        if (sha != frozen["sha"] or live["id"] != frozen["id"] or
                len(assets) != len(frozen["inventory"]) or
                {a["name"]: a["digest"] for a in assets} != frozen["inventory"]):
            raise ValueError(f"qualified release changed: {tag}")
    if dist:
        for name, expected in plan["releases"][target]["assets"].items():
            if name != AGENT:
                check_digest(dist / name, expected)
    check_image_tags(plan["releases"][target]["images"])


def validate_checkpoint(check, index, plan, row):
    from release_pair import CONTROL, KIND_WORKER, GW_NODE, PHASES, running_digest

    if (set(check) != {"phase", "seconds", "agents", "components", "identity"} or
            check["phase"] != PHASES[index] or type(check["seconds"]) not in (float, int)
            or not math.isfinite(check["seconds"]) or check["seconds"] < 0):
        raise ValueError("invalid checkpoint")
    identity = check["identity"]
    names = {CONTROL, KIND_WORKER, GW_NODE, "operator-pair-vm"}
    if (set(identity) != {"nodes", "sites", "cidrs"} or set(identity["nodes"]) != names
            or set(identity["sites"]) != {"cluster", "gateway", "default"}
            or set(identity["cidrs"]) != names
            or len({ip_network(c) for c in identity["cidrs"].values()}) != 4
            or not all(re.fullmatch(r"[0-9a-f-]{36}", uid) for uid in
                       [*identity["sites"].values(), *identity["nodes"].values()])):
        raise ValueError("invalid Site or Node identity")
    expected = {}
    for role, step in (("worker", 2), ("gateway", 3)):
        tag = row["target" if index >= step else "source"]
        expected[role] = {"version": tag, "digest": plan["releases"][tag]["assets"][AGENT]}
    if check["agents"] != expected:
        raise ValueError("wrong guest identity")
    workloads = plan["releases"][row["target" if index else "source"]]["components"]
    if check["components"].keys() != workloads.keys():
        raise ValueError("incomplete workload evidence")
    for name, images in workloads.items():
        observed = check["components"][name]
        if observed.keys() != images.keys():
            raise ValueError("incomplete container evidence")
        for container, image in images.items():
            actual = observed[container]
            running = actual["running"]
            if (actual != dict(reference=image["reference"], digest=image["digest"], running=running)
                    or not isinstance(running, list) or not running or len(set(running)) != len(running)
                    or not all(DIGEST.fullmatch(d) and running_digest(image, d) == d for d in running)):
                raise ValueError("wrong running image evidence")


def trial_url(jobs, row, completed=False):
    name = "upgrade {source} {target} {platform} {kubernetes}".format(**row)
    # Reusable workflow jobs have a caller prefix; dispatch jobs do not.
    matches = [j for j in jobs if j["name"].split(" / ")[-1] == name]
    if (len(matches) != 1 or not JOB_URL.fullmatch(matches[0]["html_url"])
            or (completed and matches[0]["conclusion"] != "success")):
        raise ValueError(f"missing, ambiguous or unsuccessful trial: {name}")
    return matches[0]["html_url"]


def aggregate(plan: dict, results: list[dict]) -> dict:
    from release_pair import PHASES

    digest = hashlib.sha256(encode(plan)).hexdigest()
    ordered = []
    urls = set()
    if not plan["include"] or len(results) != len(plan["include"]):
        raise ValueError("incomplete matrix")
    try:
        for row in plan["include"]:
            result, = [r for r in results if all(r[k] == v for k, v in row.items())]
            url, checks = result["job_url"], result["checkpoints"]
            if (url in urls or not JOB_URL.fullmatch(url)
                    or result != dict(row, schema_version=1, sha=plan["releases"][row["target"]]["sha"],
                                      plan_digest=digest, job_url=url, checkpoints=checks)
                    or not isinstance(checks, list) or len(checks) != len(PHASES)):
                raise ValueError("stale or incomplete trial")
            for i, check in enumerate(checks):
                validate_checkpoint(check, i, plan, row)
                if check["identity"] != checks[0]["identity"]:
                    raise ValueError("trial identity changed")
            ordered.append(result)
            urls.add(url)
    except (KeyError, TypeError, AttributeError, RuntimeError) as exc:
        raise ValueError("invalid trial evidence") from exc
    return {"schema_version": 1, "plan": plan, "plan_digest": digest, "results": ordered}


def collect(root, digest, directory, jobs):
    path = root / "plan.json"
    check_digest(path, "sha256:" + digest)
    plan = json.loads(path.read_text())
    results = [json.loads((d / "operator-pair.json").read_text()) for d in directory.iterdir()]
    evidence = aggregate(plan, results)
    for result in evidence["results"]:
        if trial_url(jobs, result, completed=True) != result["job_url"]:
            raise ValueError("trial is not from the current attempt")
    Path("compatibility.json").write_bytes(encode(evidence))


def unpack(root, digest, source, target):
    path = root / "plan.json"
    check_digest(path, "sha256:" + digest)
    result = json.loads(path.read_text())
    if not any(r["source"] == source and r["target"] == target for r in result["include"]):
        raise ValueError("pair not in verified plan")
    for tag in (source, target):
        for name, expected in result["releases"][tag]["assets"].items():
            check_digest(root / tag / name, expected)
    for tag in (source, target):
        folder = root / tag
        binary = folder / "kubectl-unbounded"
        with tarfile.open(folder / CLI, "r:gz") as archive:
            member = archive.getmember(binary.name)
            if not member.isfile():
                raise ValueError("expected a regular CLI binary")
            with archive.extractfile(member) as src, binary.open("xb") as dst:
                shutil.copyfileobj(src, dst)
        binary.chmod(0o755)
        (folder / AGENT).chmod(0o755)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    classify = commands.add_parser("mode")
    classify.add_argument("target")
    classify.add_argument("sha")
    classify.add_argument("event", choices=["workflow_dispatch", "workflow_run"])
    commands.add_parser("resolve").add_argument("target")
    prepare = commands.add_parser("stage")
    prepare.add_argument("root", type=Path)
    prepare.add_argument("target")
    prepare.add_argument("--draft-sha", help="Require an upstream draft at this exact commit")
    commands.add_parser("trial-url").add_argument("row", type=json.loads)
    gather = commands.add_parser("aggregate")
    gather.add_argument("root", type=Path)
    gather.add_argument("digest")
    gather.add_argument("directory", type=Path)
    live = commands.add_parser("revalidate")
    live.add_argument("evidence", type=Path)
    live.add_argument("digest")
    live.add_argument("target")
    live.add_argument("draft_sha")
    live.add_argument("--dist", type=Path)
    extract = commands.add_parser("unpack")
    extract.add_argument("root", type=Path)
    extract.add_argument("digest")
    extract.add_argument("source")
    extract.add_argument("target")
    args = parser.parse_args()
    if args.command == "mode":
        print(mode(args.target, args.sha, args.event))
    elif args.command == "resolve":
        print(json.dumps(resolve(args.target, release_list())))
    elif args.command == "stage":
        print(stage(args.root, args.target, args.draft_sha))
    elif args.command in ("aggregate", "trial-url"):
        jobs = [json.loads(line) for line in sys.stdin]
        if args.command == "trial-url":
            print(trial_url(jobs, args.row))
        else:
            collect(args.root, args.digest, args.directory, jobs)
    elif args.command == "revalidate":
        check_digest(args.evidence, "sha256:" + args.digest)
        revalidate(json.loads(args.evidence.read_text())["plan"], args.target, args.draft_sha, args.dist)
    else:
        unpack(args.root, args.digest, args.source, args.target)


if __name__ == "__main__":
    main()
