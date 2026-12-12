# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

"""The centerpivot demo's front, rollout views, and manual controls."""

from __future__ import annotations

import contextlib
import fcntl
import json
import re
import uuid
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import centerpivot_e2e as e2e
import cluster
import nebraska
import serve
from errors import StepError

PRESETS = {"rolling": e2e.SETTINGS, "rebuild": {**e2e.SETTINGS, **e2e.REBUILD_SETTINGS},
           "paused": {**e2e.SETTINGS, "maxUnavailable": 0}}
LABELS = {"managed": e2e.MANAGED_LABEL, "canary": e2e.CANARY_LABEL, "paused": e2e.PAUSED_LABEL,
          "app": e2e.APP_LABEL, "track": e2e.TRACK_LABEL}


def environment() -> e2e.E2E:
    if not e2e.STATE_FILE.is_file():
        raise StepError(f"no environment in {e2e.STATE}; use up first")
    env = e2e.E2E.load()
    if not env.record.get("nodes") or len(env.vms) != 2:
        raise StepError("the demo needs both joined ACL nodes; check the environment with status")
    return env


def run_directory() -> Path:
    return e2e.RUNS / f"{e2e.stamp()}-pivot-{uuid.uuid4().hex[:8]}"


def read_omaha(path: Path) -> list[dict]:
    if path.suffix == ".jsonl":
        with path.open("rb") as capture:
            # A concurrent writer may still be appending the last record.
            entries = [json.loads(line) for line in capture if line.endswith(b"\n")]
    else:
        entries = json.loads(path.read_text())
    if not isinstance(entries, list) or any(not isinstance(row, dict) for row in entries):
        raise StepError(f"{path} is not an Omaha request log")
    return entries


class DemoFront(serve.Front):
    """The same front in both terminals: only the serving process binds the port."""

    def __init__(self, env: e2e.E2E, port: int, capture: Path) -> None:
        super().__init__(host=env.spec.gateway, port=port, public_host=env.spec.gateway,
                         tls=serve.TLSFiles.at(e2e.TLS_DIR), upstream=env.nebraska.url, log=e2e.log)
        self.capture = capture

    def _record_omaha(self, entry: dict[str, Any]) -> None:
        with self._lock, self.capture.open("a") as out:
            out.write(json.dumps(entry) + "\n")

    @property
    def omaha(self) -> list[dict]:
        return read_omaha(self.capture)


@contextlib.contextmanager
def serving(env: e2e.E2E) -> Iterator[DemoFront]:
    """Publish the listening front only after both Nebraska and the image are ready."""
    with (e2e.BUILD / e2e.FRONT_RECORD).open("a+") as owner:
        try:
            fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise StepError("a demo front is already running; use that session") from error
        owner.truncate(0)
        update = env.record["update"]
        capture = run_directory() / "front" / "omaha.jsonl"
        front = DemoFront(env, e2e.FRONT_PORT, capture)
        front.serve_image(update["filename"], Path(update["path"]))
        capture.parent.mkdir(parents=True)
        capture.touch(exist_ok=False)
        with front:
            if not env.nebraska.healthy():
                env.nebraska.start(replace=False)
            json.dump({"capture": str(capture.resolve()), "port": front.port}, owner)
            owner.flush()
            try:
                yield front
            finally:
                owner.truncate(0)


def front_record() -> dict | None:
    """An unlocked record belongs to a front that exited, even after a crash."""
    try:
        owner = (e2e.BUILD / e2e.FRONT_RECORD).open()
    except FileNotFoundError:
        return None
    with owner:
        try:
            fcntl.flock(owner, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError:
            text = owner.read()
            if not text:
                raise StepError("the demo front is starting or stopping; try again")
            return json.loads(text)
        return None


def active_front(env: e2e.E2E) -> DemoFront:
    record = front_record()
    if record is None:
        raise StepError("start the front with Environment > serve, or keep `pivot.py serve` open in another terminal")
    return DemoFront(env, record["port"], Path(record["capture"]))


def omaha_files() -> list[Path]:
    paths = [*e2e.RUNS.glob("*/*/omaha.json"), *e2e.RUNS.glob("*/front/omaha.jsonl")]
    return sorted(paths, key=lambda p: (p.stat().st_mtime_ns, p), reverse=True)


def node_name(env: e2e.E2E, node: str) -> str:
    for vm in env.vms:
        if node in (vm.name, str(vm.number)):
            return vm.name
    raise StepError(f"{node!r} is not a demo node; choose " + " or ".join(vm.name for vm in env.vms))


def label_node(env: e2e.E2E, node: str, key: str, value: str) -> None:
    name = node_name(env, node)
    if value == "-":
        argument = f"{LABELS[key]}-"
    else:
        if key in ("managed", "canary", "paused") and value not in ("true", "false"):
            raise StepError(f"{key} takes true, false, or - to remove the label")
        if not re.fullmatch(r"[A-Za-z0-9](?:[-A-Za-z0-9_.]{0,61}[A-Za-z0-9])?", value):
            raise StepError(f"{value!r} is not a nonempty Kubernetes label value")
        argument = f"{LABELS[key]}={value}"
    env.kubectl("label", "node", name, "--overwrite", argument)
    print(f"{name}: {argument}")


def labels(env: e2e.E2E) -> None:
    for vm in env.vms:
        node = env.cluster.node(vm.name)
        if node is None:
            print(f"{vm.name}: Node absent")
            continue
        values = node["metadata"].get("labels") or {}
        print(f"{vm.name}: " + "  ".join(f"{key}={values.get(label, '-')}" for key, label in LABELS.items()))


def site_settings(site: dict) -> dict:
    return site.get("spec", {}).get("components", {}).get("centerPivot") or {}


def has_demo_app(spec: dict) -> bool:
    """Whether the Site names a demo app: not none, nor the placeholder that keeps centerpivot
    installed through the operator before a scenario or enable makes one."""
    apps = spec.get("apps") or []
    return bool(apps) and not (len(apps) == 1 and apps[0].get("appID") == e2e.PAUSED_APP_ID)


def app_for(env: e2e.E2E, spec: dict) -> nebraska.App:
    if not has_demo_app(spec):
        raise StepError("there's no demo app yet: enable a preset, or walk a scenario")
    apps = spec.get("apps") or []
    if len(apps) != 1 or apps[0]["name"] != e2e.APP_NAME:
        raise StepError(f"expected the demo Site's single {e2e.APP_NAME} app; check the Site settings")
    app_id = apps[0]["appID"]
    app = env.nebraska.request("GET", f"/api/apps/{app_id}")
    groups = [g for g in (app.get("groups") or []) if g["track"] == e2e.TRACK]
    if len(groups) != 1:
        raise StepError(f"app {app_id} has no unique group on track {e2e.TRACK}")
    group = groups[0]
    for channel in app.get("channels") or []:
        if channel["id"] == group["channel_id"]:
            return nebraska.App(id=app_id, name=channel["name"], track=group["track"], group_id=group["id"],
                                channel_id=channel["id"], package_id=channel["package_id"],
                                version=(channel.get("package") or {}).get("version", ""))
    raise StepError(f"no channel for group {group['id']} of app {app_id}")


def enable(env: e2e.E2E, preset: str) -> None:
    spec = site_settings(env.kubectl_json("get", "site", e2e.SITE))
    settings = PRESETS[preset]
    if preset == "paused" and has_demo_app(spec) and spec.get("enabled"):
        # Only the slots: an update under way keeps the deadlines it started with.
        pause(env)
        print(f"Site {e2e.SITE} paused: no new updates start.")
        return
    front = active_front(env)
    if has_demo_app(spec):
        app = app_for(env, spec)
        if not env.operator:
            env.allow_sources(front.update_url, [app.id])
        env.site(e2e.center_pivot(front.update_url, app.id, settings))
        if env.operator:
            # The operator renders the app into the node admission policy from the Site.
            env.wait_for_source(front.update_url, app.id)
    else:
        ctx = e2e.Context(env, front, f"demo-{uuid.uuid4().hex[:8]}", run_directory())
        ctx.enable(**settings)
    print(f"Site {e2e.SITE} enabled: {preset}, maxUnavailable={settings['maxUnavailable']}")


def pause(env: e2e.E2E) -> None:
    """No new slots, leaving the Site's app and deadlines as they are."""
    patch = {"spec": {"components": {"centerPivot": {"maxUnavailable": 0}}}}
    env.kubectl("patch", "site", e2e.SITE, "--type=merge", "-p", json.dumps(patch))


def disable(env: e2e.E2E) -> None:
    if env.operator:
        # Through the operator, turning centerpivot off would uninstall it.
        pause(env)
        print(f"Site {e2e.SITE} paused: no new updates start. Turning centerpivot off would uninstall it.")
        return
    patch = {"spec": {"components": {"centerPivot": {"enabled": False}}}}
    env.kubectl("patch", "site", e2e.SITE, "--type=merge", "-p", json.dumps(patch))
    env.allow_sources("", [])
    print(f"Site {e2e.SITE} disabled; its app is kept for re-enabling.")


def recover(env: e2e.E2E) -> None:
    """Bring the environment back after the machine restarted: kind and its bridge, and Nebraska,
    with an empty database, so the Site is paused, or turned off, until a scenario or enable names
    a new app. The next walk restores the VMs."""
    env.cluster.ensure()
    env.nebraska.start()
    env.site(env.paused_site() if env.operator else {"enabled": False})
    print("The cluster and Nebraska are back. Start serve, then walk a scenario, which restores the VMs.")


def channel(env: e2e.E2E, target: str) -> None:
    front = active_front(env)
    spec = site_settings(env.kubectl_json("get", "site", e2e.SITE))
    app = app_for(env, spec)
    if target == "later" and spec.get("enabled") and spec.get("maxUnavailable") != 0:
        # No node can boot the later version: it's the update's COSI under another version.
        raise StepError("pause new slots first, with enable paused: no node can install the later version")
    update = env.record["update"]
    version = update["version"] if target == "update" else e2e.later_version(update["version"])
    if app.version != version:
        packages = env.nebraska.request("GET", f"/api/apps/{app.id}/packages?searchVersion={version}")
        matches = [p for p in packages.get("packages") or [] if p["version"] == version and p["arch"] == nebraska.ARCH_AMD64]
        if len(matches) == 1:
            package_id = matches[0]["id"]
        elif not matches and target == "later":
            package_id = env.nebraska.add_package(app, version=version, base_url=front.image_url(""),
                                                  filename=update["filename"], size=update["size"], sha384=update["sha384"])
        else:
            raise StepError(f"expected one {version} package for {app.name}, found {len(matches)}")
        env.nebraska.point_channel(app, package_id)
    print(f"{app.name} on {app.track} offers {version}")


def hold_scope(view: dict) -> str:
    if view["phase"] == "Held":
        return f"app {view['heldApp']} (all Sites)" if view["heldApp"] else "node only"
    return "unknown" if view["phase"] == "Unreadable" else "-"


def show_view(env: e2e.E2E) -> None:
    deployment = env.kubectl_json("-n", e2e.WORKLOAD_NAMESPACE, "get", "deployment", e2e.WORKLOAD, "--ignore-not-found")
    machines = env.kubectl_json("get", "machines")
    states = {item["metadata"]["name"]: e2e.state_of(item) for item in machines["items"]}
    sample = e2e.sample_of([vm.name for vm in env.vms], env.kubectl_json("get", "nodes"), machines, deployment)
    site = env.kubectl_json("get", "site", e2e.SITE)
    spec = site_settings(site)
    print(f"{sample['time']}  Site {e2e.SITE}: {'enabled' if spec.get('enabled') else 'disabled'}  "
          f"available workload replicas: {sample['available'] if deployment else '-'}")
    for name, node in sample["nodes"].items():
        status = ("Ready" if node["ready"] else "NotReady") if node["exists"] else "Node absent"
        state = states.get(name, {})
        grants = [f"{key} {json.dumps(state[key], sort_keys=True)}" for key in ("grant", "confirm", "endGrant") if node[key]]
        print(f"  {name}  {status}  {node['version'] or '?'} -> {node['targetVersion'] or '-'}  {node['phase']}")
        print(f"    reason: {node['reason'] or '-'}; updating taint: {node['tainted']}; hold: {hold_scope(node)}")
        print(f"    grant: {', '.join(grants) or '-'}; moved workloads: {node['workloads']}; request: {node['request'] or '-'}")
    condition = cluster.condition(site, "CenterPivotReady")
    absent = "not reported yet" if env.operator else "not reported: the environment has centerpivot without the operator"
    print("CenterPivotReady:", " ".join(condition.get(k, "") for k in ("status", "reason", "message")).strip()
          or absent)
    try:
        texts = env.metrics()
        reasons = sorted(set().union(*(e2e.blocked_reasons(text, e2e.SITE) for text in texts)))
        metric = ", ".join(f"{reason}=1" for reason in reasons) or "no active reason"
        print("centerpivot_updates_blocked:", metric if texts else "no controller pods")
    except StepError as error:
        print(f"centerpivot_updates_blocked: unavailable: {error}")
    if not has_demo_app(spec):
        print("Nebraska: no demo app yet")
        return
    try:
        app = app_for(env, spec)
        instances = env.nebraska.instances(app)
        print(f"Nebraska: {app.name} ({app.id}), track {app.track}, offering {app.version}; {len(instances)} instances")
        by_id = {view["machineId"]: name for name, view in sample["nodes"].items()}
        for instance in instances:
            value = instance["application"]
            print(f"  {instance['id']} {by_id.get(instance['id'], '?')}  {nebraska.status_name(value.get('status'))}"
                  f"  version {value.get('version') or '?'}")
    except StepError as error:
        print(f"Nebraska: unavailable: {error}")


def walk(env: e2e.E2E, name: str, step: Callable[[str], None], confirm: Callable[[str], None]) -> None:
    front = active_front(env)
    description, scenario = e2e.SCENARIOS[name]
    print(f"{name}: {description}")
    if name == "rebuild" and "configuration" not in env.record:
        raise StepError("rebuild needs the joined MachineConfiguration; use down and up to create it")
    # Check the snapshot's UID guard before reset can leave a VM paused. A Node that's gone, as
    # after a rebuild that didn't finish, is registered again by the reset.
    for vm in env.vms:
        node = env.cluster.node(vm.name)
        if node and node["metadata"]["uid"] != env.record["nodes"][vm.name]["uid"]:
            raise StepError(f"{vm.name} has an unrecognized UID; the harness cannot reset it. "
                            "Check status before starting a new environment with down and up.")
    confirm(f"Restore both VMs to {e2e.SNAPSHOT} for {name}? This discards VM changes, holds and the demo workload.")
    ctx = e2e.Context(env, front, f"{name}-{uuid.uuid4().hex[:8]}", run_directory() / name, step=step, confirm=confirm)
    try:
        # The reset also returns the Nodes' labels to the ones they joined with.
        ctx.reset()
        scenario(ctx)
    except (Exception, KeyboardInterrupt) as error:
        ctx.expect(False, "the walkthrough finished", str(error) or "interrupted")
        raise
    finally:
        ctx.write()
        print(f"Walkthrough artifacts: {ctx.directory}")
    if ctx.failed():
        raise StepError(f"{name} had failed checks; see {ctx.directory / 'results.json'}")
    print(f"{name}: {len(ctx.results)} checks passed. The Site is left enabled for inspection.")
