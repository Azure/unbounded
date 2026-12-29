// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"flag"
	"fmt"
	"net"
	"os"
	"time"

	"github.com/Azure/unbounded/cmd/gantry/internal/containerdconfig"
)

func main() {
	if err := run(os.Args[1:]); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func run(args []string) error {
	fs := flag.NewFlagSet("gantry-node-config", flag.ContinueOnError)
	action := fs.String("action", "apply", "configuration action: apply, restore, deactivate, probe, or watch")
	configPath := fs.String("config", "/host/etc/containerd/config.toml", "host containerd config")
	dropInPath := fs.String("drop-in", "/host/etc/containerd/conf.d/99-gantry-overlaybd.toml", "managed containerd drop-in, which imports the activation")
	activationPath := fs.String("activation", "/host/run/gantry-overlaybd/containerd.d/99-gantry-overlaybd.toml", "drop-in that selects the snapshotter, cleared at every boot")
	activationImport := fs.String("activation-import", "/run/gantry-overlaybd/containerd.d/*.toml", "host path pattern of the activation")
	stateDir := fs.String("state", "/host/var/lib/gantry/snapshotter-config", "configuration state directory")

	address := fs.String("address", "/run/gantry-overlaybd/gantry-overlaybd.sock", "host snapshotter socket")
	socket := fs.String("socket", "/host/run/gantry-overlaybd/gantry-overlaybd.sock", "snapshotter socket to watch, as this process sees the host")
	interval := fs.Duration("interval", 2*time.Second, "time between watch checks")
	failures := fs.Int("failures", 3, "failed watch checks in a row after which the snapshotter counts as stopped")

	snapshotterRoot := fs.String("snapshotter-root", containerdconfig.DefaultSnapshotterRoot, "host-visible snapshotter data root for image filesystem statistics")
	if err := fs.Parse(args); err != nil {
		return err
	}

	if fs.NArg() != 0 {
		return fmt.Errorf("unexpected arguments %v", fs.Args())
	}

	if *action == "watch" {
		if *interval <= 0 || *failures <= 0 {
			return fmt.Errorf("watch needs a positive interval and failure count")
		}

		watchSnapshotter(*socket, *interval, *failures)

		return nil
	}

	if *action == "probe" {
		if !serving(*socket) {
			return fmt.Errorf("the snapshotter does not accept connections on %s", *socket)
		}

		return nil
	}

	manager := containerdconfig.Manager{
		ConfigPath:       *configPath,
		DropInPath:       *dropInPath,
		ActivationPath:   *activationPath,
		ActivationImport: *activationImport,
		StateDir:         *stateDir,
		Address:          *address,
		SnapshotterName:  "gantry-overlaybd",
		SnapshotterRoot:  *snapshotterRoot,
	}

	var (
		result containerdconfig.Result
		err    error
	)

	switch *action {
	case "apply":
		result, err = manager.Apply()
	case "restore":
		result, err = manager.Restore()
	case "deactivate":
		result, err = manager.Deactivate()
	default:
		return fmt.Errorf("unknown action %q", *action)
	}

	if err != nil {
		return err
	}

	if result.Changed {
		fmt.Println("changed")
	} else {
		fmt.Println("unchanged")
	}

	return nil
}

// watchSnapshotter returns once the snapshotter has failed the given number of
// checks in a row, interval apart.
func watchSnapshotter(socket string, interval time.Duration, failures int) {
	for failed := 0; failed < failures; {
		time.Sleep(interval)

		if serving(socket) {
			failed = 0
		} else {
			failed++
		}
	}
}

// serving reports whether a process accepts connections on socket. A socket
// file alone does not show that: a snapshotter that exits removes its socket,
// but one that is killed leaves the socket with nobody listening.
func serving(socket string) bool {
	conn, err := net.DialTimeout("unix", socket, time.Second)
	if err != nil {
		return false
	}

	_ = conn.Close() //nolint:errcheck // the connection only proved the snapshotter accepts

	return true
}
