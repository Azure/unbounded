#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

"""Explore centerpivot on the ACL end-to-end environment. Run without arguments for the menu."""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import shlex
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path

import centerpivot_e2e as e2e
import pivot_demo as demo
from errors import StepError


GROUPS = {
    "Environment": {
        "status": "Show the harness environment, VM versions and SSH commands.",
        "up": "Build kind and join two ACL VMs, then save the joined snapshots.",
        "serve": "Serve the COSI and Omaha on the bridge. Keep this session open during the demo.",
        "recover": "After the machine restarts: bring kind and Nebraska back, with an empty database.",
        "down": "Remove the VMs, snapshots, cluster, bridge and Nebraska. Keep the run artifacts.",
    },
    "Site and nodes": {
        "site": "Show the Site's current centerPivot configuration.",
        "enable": "Allow the demo app and enable updates with a settings preset.",
        "disable": "Stop new updates: pauses centerpivot through the operator, or turns it off with --direct.",
        "labels": "Show managed, canary, paused, app and track on both Nodes.",
        "label": "Edit one live Node label. Use a MachineConfiguration for labels that must survive a rebuild.",
    },
    "Observe": {
        "view": "Show one sample of the rollout, Site condition, blocked metric and Nebraska instances.",
        "watch": "Refresh the rollout view until Ctrl-C. Use a second terminal to follow a walkthrough.",
        "omaha": "Read the front's recorded request and response bodies, including earlier harness runs.",
    },
    "Walkthroughs": {"walk": "Restore the joined snapshots, then try a scenario with the harness's own injections and checks."},
    "Recovery": {
        "agent": "Restart a masked Trident agent, or silence it as in silent-agent.",
        "budget": "Release or block the demo workload's PodDisruptionBudget.",
        "clear-hold": "After fixing the cause, remove a held Machine's state to let updates resume.",
        "channel": "Point the current app's channel at the real update or the later demo version.",
    },
}
PRESET_HELP = {"rolling": "One slot, normal test deadlines.", "rebuild": "One slot, extended restart deadline for a repave.",
               "paused": "Zero new slots; updates already under way continue."}
LABEL_HELP = {"managed": "Include this Node in updates.", "canary": "Prefer this Node among those due.",
              "paused": "Start no new update here.", "app": "Site app name (acl in the demo).",
              "track": "Override the default Nebraska track (e2e in the demo)."}
DEMO_HELP = ("Open the demo in a tmux session: the menu, or a walkthrough, beside the live view, with the front "
             "below. Again to return to it.")
# The demo's tmux session.
SESSION = "centerpivot"
# The settings a demo pane needs, which a running tmux server's environment may not have.
PASSED_ON = ("CP_E2E_", "ACL_AB_")


class Canceled(StepError):
    """The user declined an action."""


def confirm(message: str, yes: bool) -> None:
    print(message)
    if yes:
        return
    if not sys.stdin.isatty():
        raise Canceled("confirmation required: use --yes to authorize this action in a script")
    if input("Type yes to proceed [no]: ").strip().lower() != "yes":
        raise Canceled("Canceled.")


def positive(text: str) -> int:
    number = int(text)
    if number < 1:
        raise argparse.ArgumentTypeError("use a positive integer")
    return number


def parser() -> argparse.ArgumentParser:
    cli = argparse.ArgumentParser(description=__doc__)
    # The demo's main pane waits for its front before the menu or a walk needs it.
    cli.add_argument("--wait-for-front", action="store_true", help=argparse.SUPPRESS)
    commands = cli.add_subparsers(dest="command")
    session = commands.add_parser("demo", help=DEMO_HELP, description=DEMO_HELP)
    session.add_argument("target", nargs="?", metavar="SCENARIO|stop",
                         help=f"a walkthrough to start, one of {', '.join(e2e.SCENARIOS)}; or stop, to end the session")
    for group in GROUPS.values():
        for name, help_text in group.items():
            action = commands.add_parser(name, help=help_text, description=help_text)
            if name in ("up", "down", "clear-hold", "walk", "recover"):
                action.add_argument("--yes", action="store_true", help="confirm the described changes and skip pauses")
            if name in ("clear-hold", "label", "agent"):
                action.add_argument("node", help="VM number or full node name")
            if name == "up":
                action.add_argument("--direct", action="store_true",
                                    help="install centerpivot and machina from their manifests, not through the operator")
            if name == "label":
                action.add_argument("key", choices=demo.LABELS)
                action.add_argument("value", help="true/false, app name, track, or - to remove the label")
            elif name == "enable":
                action.add_argument("preset", choices=demo.PRESETS)
            elif name == "walk":
                action.add_argument("scenario", choices=e2e.SCENARIOS)
            elif name == "channel":
                action.add_argument("target", choices=("update", "later"), help="later is a version alias, for next-grant only")
            elif name == "agent":
                action.add_argument("state", choices=("start", "stop"))
            elif name == "budget":
                action.add_argument("state", choices=("release", "block"))
            elif name == "watch":
                action.add_argument("--interval", type=positive, default=e2e.SAMPLE_SECONDS, help="seconds between views")
                action.add_argument("--count", type=positive, help="stop after this many views")
            elif name == "omaha":
                source = action.add_mutually_exclusive_group()
                source.add_argument("--file", type=Path, help="read this saved omaha.json or live .jsonl capture")
                source.add_argument("--list", action="store_true", help="list saved captures, newest first")
                action.add_argument("--limit", type=positive, default=5, help="show the last N exchanges (default 5)")
    return cli


def show_omaha(path: Path | None = None, limit: int = 5) -> None:
    if path is None:
        running = demo.front_record()
        if running:
            path = Path(running["capture"])
        else:
            files = demo.omaha_files()
            if not files:
                print("No Omaha requests recorded yet.")
                return
            path = files[0]
    entries = demo.read_omaha(path)
    print(f"{path}: {len(entries)} exchanges")
    for row in entries[-limit:]:
        print(f"{row['time']}  {row['client']}  HTTP {row['status']}\n  request: {row['request']}\n  response: {row['response']}")


def checkpoint(env: e2e.E2E, message: str, yes: bool) -> None:
    print(f"\n{message}", flush=True)
    if yes:
        return
    while True:
        choice = input("Enter: take this step | v: view rollout | o: Omaha | q: stop here > ").strip().lower()
        if not choice:
            return
        if choice == "q":
            raise Canceled("Walk stopped here; inspect the environment with view.")
        if choice == "v":
            demo.show_view(env)
        elif choice == "o":
            show_omaha()


def observe(env: e2e.E2E, args: argparse.Namespace) -> None:
    remaining = args.count
    try:
        while True:
            demo.show_view(env)
            if remaining == 1:
                return
            if remaining is not None:
                remaining -= 1
            sys.stdout.flush()
            time.sleep(args.interval)
            print()
    except KeyboardInterrupt:
        print("Watch stopped.")


def exclusive_action():
    """Two demo commands, or a demo command and a scenario run, can't change the environment at
    once."""
    return e2e.exclusive()


def pane(*args: str) -> str:
    """The shell command a tmux pane runs this tool with: with the harness's settings, which the tmux
    server's environment may not have."""
    settings = [f"{key}={value}" for key, value in sorted(os.environ.items()) if key.startswith(PASSED_ON)]
    return shlex.join(["env", *settings, sys.executable, str(Path(__file__).resolve()), *args])


def tmux(*args: str) -> str:
    result = subprocess.run(["tmux", *args], capture_output=True, text=True, check=False)
    if result.returncode != 0:
        raise StepError(f"tmux {args[0]} exited {result.returncode}: {result.stderr.strip()}")
    return result.stdout.strip()


def open_demo(target: str | None) -> int:
    """Open the demo's tmux session, or return to it: the menu, or a walkthrough, beside the live
    view, with serve below, unless it runs already. The menu or walkthrough waits for serve."""
    if not shutil.which("tmux"):
        raise StepError("the demo session needs tmux")
    running = subprocess.run(["tmux", "has-session", "-t", f"={SESSION}"], capture_output=True,
                             check=False).returncode == 0
    if target == "stop":
        if running:
            tmux("kill-session", "-t", f"={SESSION}")
        else:
            print("No demo session is running.")
        return 0
    if target is not None and target not in e2e.SCENARIOS:
        raise StepError(f"{target!r} isn't a walkthrough: choose one of {', '.join(e2e.SCENARIOS)}, or stop")
    if running:
        if target:
            print("The demo session is running already; returning to it as it is.")
    else:
        demo.environment()
        size: list[str] = []
        if sys.stdout.isatty():
            columns, lines = shutil.get_terminal_size()
            size = ["-x", str(columns), "-y", str(lines)]
        main = tmux("new-session", "-d", "-P", "-F", "#{pane_id}", "-s", SESSION, "-n", "demo", *size,
                    pane("--wait-for-front", *(["walk", target] if target else [])))
        # A pane that exits keeps its output, so a failure stays readable.
        tmux("set-option", "-w", "-t", main, "remain-on-exit", "on")
        tmux("set-option", "-w", "-t", main, "pane-border-status", "top")
        if demo.front_record():
            print("serve is running already, outside the session, so the session uses it.")
        else:
            serve = tmux("split-window", "-d", "-P", "-F", "#{pane_id}", "-t", main, "-v", "-f", "-l", "10",
                         pane("serve"))
            tmux("select-pane", "-t", serve, "-T", "serve")
        watch = tmux("split-window", "-d", "-P", "-F", "#{pane_id}", "-t", main, "-h", "-l", "40%", pane("watch"))
        tmux("select-pane", "-t", watch, "-T", "watch")
        tmux("select-pane", "-t", main, "-T", f"walk {target}" if target else "menu")
    if not sys.stdout.isatty():
        print(f"The demo session is running; attach with: tmux attach -t {SESSION}")
        return 0
    os.execvp("tmux", ["tmux", "switch-client" if os.environ.get("TMUX") else "attach-session", "-t", f"={SESSION}"])
    return 0


def wait_for_front() -> None:
    print("Waiting for serve...", flush=True)
    while True:
        with contextlib.suppress(StepError):
            if demo.front_record():
                return
        time.sleep(1)


class Session:
    def __init__(self, stack: contextlib.ExitStack) -> None:
        self.stack = stack
        self.front: demo.DemoFront | None = None

    def run(self, args: argparse.Namespace, *, menu: bool = False) -> None:
        command = args.command
        if command == "status":
            if not e2e.STATE_FILE.is_file():
                print(f"No environment in {e2e.STATE}. Use up to create one.")
            else:
                e2e.cmd_status(args)
            return
        if command == "up":
            confirm(f"Build the environment in {e2e.STATE}? This can replace the same-named kind cluster and bridge.", args.yes)
            e2e.cmd_up(args)
            return
        if command == "down":
            confirm(f"Delete the environment in {e2e.STATE}, including the joined snapshots and Nebraska database?", args.yes)
            if e2e.STATE_FILE.is_file():
                with exclusive_action():
                    if self.front:
                        self.stack.close()
                        self.front = None
                    if demo.front_record():
                        raise StepError("stop the serving terminal before removing the environment")
                    e2e.remove_environment()
            else:
                e2e.cmd_down(args)
            return
        if command == "omaha":
            if args.list:
                print("\n".join(map(str, demo.omaha_files())) or "No Omaha captures yet.")
            else:
                show_omaha(args.file, args.limit)
            return
        env = demo.environment()
        if command == "recover":
            confirm("Bring kind and Nebraska back? Nebraska starts with an empty database, so the demo app goes.",
                    args.yes)
            with exclusive_action():
                demo.recover(env)
            return
        if command == "serve":
            if self.front is None:
                with exclusive_action():
                    self.front = self.stack.enter_context(demo.serving(env))
            print(f"Serving {self.front.update_url}; Omaha capture: {self.front.capture}", flush=True)
            if menu:
                print("The front stays up while this menu is open.")
            else:
                print("Leave this terminal open. Ctrl-C stops the front.", flush=True)
                try:
                    threading.Event().wait()
                except KeyboardInterrupt:
                    # Ctrl-C is how serve stops: the front shuts down as the command returns.
                    pass
        elif command == "site":
            print(json.dumps(demo.site_settings(env.kubectl_json("get", "site", e2e.SITE)), indent=2))
        elif command == "view":
            demo.show_view(env)
        elif command == "watch":
            observe(env, args)
        elif command == "labels":
            demo.labels(env)
        else:
            with exclusive_action():
                if command == "enable":
                    demo.enable(env, args.preset)
                elif command == "disable":
                    demo.disable(env)
                elif command == "label":
                    demo.label_node(env, args.node, args.key, args.value)
                elif command == "agent":
                    name = demo.node_name(env, args.node)
                    vm = next(vm for vm in env.vms if vm.name == name)
                    if args.state == "stop":
                        vm.stop_agent()
                    else:
                        vm.start_agent()
                    print(f"{name}: agent {args.state} completed.")
                elif command == "budget":
                    env.drain_budget(block=args.state == "block")
                    print("Budget allows no disruption." if args.state == "block" else "Budget keeps one replica available.")
                elif command == "channel":
                    demo.channel(env, args.target)
                elif command == "clear-hold":
                    env.clear_hold(demo.node_name(env, args.node), lambda text: confirm(text, args.yes))
                    print("Hold cleared.")
                elif command == "walk":
                    demo.walk(env, args.scenario, lambda text: checkpoint(env, text, args.yes),
                              lambda text: confirm(text, args.yes))


def choose(title: str, options: dict[str, str]) -> str | None:
    print(f"\n{title}")
    keys = list(options)
    for i, (key, description) in enumerate(options.items(), 1):
        print(f"  {i}. {key}" + (f": {description}" if description else ""))
    while True:
        value = input("Choose a number or name (0 to go back): ").strip()
        if value in ("0", "q"):
            return None
        if value in options:
            return value
        if value.isascii() and value.isdecimal() and 1 <= int(value) <= len(keys):
            return keys[int(value) - 1]
        print("Choose one of the listed entries.")


def menu_arguments(command: str) -> list[str] | None:
    args = [command]
    if command == "walk":
        options = {key: description for key, (description, _) in e2e.SCENARIOS.items()}
        choice = choose("Choose a walkthrough", options)
    elif command == "enable":
        choice = choose("Choose Site settings", PRESET_HELP)
    elif command == "channel":
        choice = choose("Choose the version to offer", {"update": "The real update image.",
                        "later": "The same COSI with a later version; pause new slots first, as in next-grant."})
    elif command == "budget":
        choice = choose("Set the disruption budget", {"release": "Keep one replica available.", "block": "Deny evictions."})
    elif command in ("label", "clear-hold", "agent"):
        env = demo.environment()
        choice = choose("Choose a node", {vm.name: "" for vm in env.vms})
        if choice and command == "agent":
            args.append(choice)
            choice = choose("Trident agent", {"start": "Unmask and start the service.", "stop": "Mask until the next boot."})
        elif choice and command == "label":
            args.append(choice)
            key = choose("Choose a live label", LABEL_HELP)
            if key is None:
                return None
            args.append(key)
            if key in ("app", "track"):
                choice = input(f"{key} value (- to remove, Enter to cancel): ").strip() or None
            else:
                choice = choose(f"Set {key}", {"true": "On", "false": "Off", "-": "Remove label"})
    elif command == "omaha":
        choice = choose("Choose a capture", {"latest": "Current front or newest saved capture.", "saved": "Pick a recorded run."})
        if choice == "latest":
            return args
        if choice == "saved":
            paths = demo.omaha_files()
            if not paths:
                print("No Omaha captures yet.")
                return None
            choice = choose("Saved captures", {str(path): "" for path in paths})
            args.append("--file")
    else:
        return args
    return [*args, choice] if choice is not None else None


def menu(session: Session, cli: argparse.ArgumentParser) -> None:
    print(f"centerpivot demo | Site {e2e.SITE} | {e2e.STATE}\n"
          "Start with Environment > status. After up, select serve before enabling updates or walking a scenario.")
    while group := choose("Main menu (0 to quit)", {key: "" for key in GROUPS}):
        try:
            command = "walk" if group == "Walkthroughs" else choose(group, GROUPS[group])
            if command and (argv := menu_arguments(command)):
                session.run(cli.parse_args(argv), menu=True)
        except (StepError, OSError, ValueError, KeyError) as error:
            print(str(error), file=sys.stderr)
        except SystemExit as error:
            print(f"Command exited {error.code}.", file=sys.stderr)
        except KeyboardInterrupt:
            print("\nStopped. Returning to the menu.")


def main(argv: list[str] | None = None) -> int:
    cli = parser()
    args = cli.parse_args(argv)
    try:
        if args.command == "demo":
            return open_demo(args.target)
        if args.wait_for_front:
            wait_for_front()
        with contextlib.ExitStack() as stack:
            session = Session(stack)
            if args.command:
                session.run(args)
            else:
                menu(session, cli)
    except (EOFError, KeyboardInterrupt):
        print("\nSession ended.", file=sys.stderr)
        return 130 if args.command else 0
    except (StepError, OSError, ValueError, KeyError) as error:
        print(f"pivot: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
