// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package engine provides a unified local container runtime abstraction over
// docker, podman, nerdctl, and bare containerd (ctr) with NVIDIA GPU support.
package engine

import (
	"bytes"
	"cmp"
	"context"
	"errors"
	"fmt"
	"io"
	"maps"
	"os"
	"os/exec"
	"runtime"
	"slices"
	"strings"
	"time"
)

// Kind identifies a supported local container runtime CLI.
type Kind string

const (
	KindDocker  Kind = "docker"
	KindPodman  Kind = "podman"
	KindNerdctl Kind = "nerdctl"
	KindCtr     Kind = "ctr"
)

// Mount describes a bind mount into a stage container.
type Mount struct {
	Source   string
	Target   string
	ReadOnly bool
}

// RunSpec describes a single certification stage container invocation.
type RunSpec struct {
	ContainerID string
	Image       string
	Command     []string
	Args        []string
	Env         map[string]string
	Mounts      []Mount
	GPUs        int
	GPUDevices  string // "all" or comma-separated GPU indices/UUIDs
	Privileged  bool
	HostNetwork bool
	IPCLock     bool
}

// Engine abstracts container image pulls and stage execution.
type Engine interface {
	Name() string
	HasImage(ctx context.Context, image string) (bool, error)
	PullImage(ctx context.Context, image string, out io.Writer) error
	RunContainer(ctx context.Context, spec RunSpec, out io.Writer) (int, error)
}

// CLI implements Engine by shelling out to docker, podman, nerdctl, or ctr.
type CLI struct {
	Kind          Kind
	Binary        string
	CtrNamespace  string
	NvidiaRuntime string
	Platform      string
}

// Detect locates a usable container engine in priority order:
// docker -> podman -> nerdctl -> ctr (or a specific engine if preferred != "" && != "auto").
func Detect(preferred, ctrNamespace string) (*CLI, error) {
	pref := strings.ToLower(strings.TrimSpace(preferred))
	if pref != "" && pref != "auto" {
		kind := Kind(pref)
		if !isSupportedKind(kind) {
			return nil, fmt.Errorf("unsupported container engine %q (supported: auto, docker, podman, nerdctl, ctr)", preferred)
		}

		bin, err := exec.LookPath(string(kind))
		if err != nil {
			return nil, fmt.Errorf("container engine %q not found in PATH: %w", kind, err)
		}

		return newCLI(kind, bin, ctrNamespace), nil
	}

	var firstFound *CLI

	for _, kind := range []Kind{KindDocker, KindPodman, KindNerdctl, KindCtr} {
		bin, err := exec.LookPath(string(kind))
		if err != nil {
			continue
		}

		cand := newCLI(kind, bin, ctrNamespace)
		if firstFound == nil {
			firstFound = cand
		}

		probeCtx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		vErr := cand.Verify(probeCtx)

		cancel()

		if vErr == nil {
			return cand, nil
		}
	}

	if firstFound != nil {
		return firstFound, nil
	}

	return nil, fmt.Errorf("no supported container engine found in PATH (tried: docker, podman, nerdctl, ctr)")
}

func isSupportedKind(k Kind) bool {
	return k == KindDocker || k == KindPodman || k == KindNerdctl || k == KindCtr
}

func newCLI(kind Kind, bin, ctrNamespace string) *CLI {
	c := &CLI{
		Kind:         kind,
		Binary:       bin,
		CtrNamespace: cmp.Or(strings.TrimSpace(ctrNamespace), "k8s.io"),
		Platform:     "linux/" + runtime.GOARCH,
	}

	if kind == KindCtr {
		if rt, err := exec.LookPath("nvidia-container-runtime"); err == nil {
			c.NvidiaRuntime = rt
		} else if info, statErr := os.Stat("/usr/bin/nvidia-container-runtime"); statErr == nil && !info.IsDir() {
			c.NvidiaRuntime = "/usr/bin/nvidia-container-runtime"
		}
	}

	return c
}

// Name returns the engine identifier (e.g. "docker", "ctr (k8s.io)").
func (c *CLI) Name() string {
	if c.Kind == KindCtr {
		return fmt.Sprintf("ctr (%s)", c.CtrNamespace)
	}

	return string(c.Kind)
}

// HasImage reports whether image is already present in the local runtime cache.
func (c *CLI) HasImage(ctx context.Context, image string) (bool, error) {
	switch c.Kind {
	case KindCtr:
		cmd := exec.CommandContext(ctx, c.Binary, "-n", c.CtrNamespace, "images", "ls", "-q")

		out, err := cmd.Output()
		if err != nil {
			return false, err
		}

		for line := range strings.SplitSeq(string(out), "\n") {
			if strings.TrimSpace(line) == image {
				return true, nil
			}
		}

		return false, nil

	default:
		cmd := exec.CommandContext(ctx, c.Binary, "image", "inspect", image)
		if err := cmd.Run(); err != nil {
			return false, nil
		}

		return true, nil
	}
}

// PullImage pulls image from its registry, streaming progress to out.
func (c *CLI) PullImage(ctx context.Context, image string, out io.Writer) error {
	args := c.BuildPullArgs(image)
	cmd := exec.CommandContext(ctx, c.Binary, args...)
	cmd.Stdout = out
	cmd.Stderr = out

	return cmd.Run()
}

// BuildPullArgs returns the CLI arguments to pull an image.
func (c *CLI) BuildPullArgs(image string) []string {
	if c.Kind == KindCtr {
		return []string{"-n", c.CtrNamespace, "images", "pull", "--platform", c.Platform, image}
	}

	return []string{"pull", image}
}

// RunContainer executes spec synchronously, streaming combined stdout/stderr to
// out and returning the container's exit code.
func (c *CLI) RunContainer(ctx context.Context, spec RunSpec, out io.Writer) (int, error) {
	args := c.BuildRunArgs(spec)
	cmd := exec.CommandContext(ctx, c.Binary, args...)
	cmd.Stdout = out
	cmd.Stderr = out

	err := cmd.Run()

	if ctx.Err() != nil {
		// Ensure the container process is cleaned up in the daemon if canceled.
		c.forceCleanup(spec.ContainerID)
	}

	if err == nil {
		return 0, nil
	}

	var exitErr *exec.ExitError
	if errors.As(err, &exitErr) {
		return exitErr.ExitCode(), err
	}

	return -1, err
}

func (c *CLI) forceCleanup(containerID string) {
	if containerID == "" {
		return
	}

	cleanCtx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	switch c.Kind {
	case KindCtr:
		_ = exec.CommandContext(cleanCtx, c.Binary, "-n", c.CtrNamespace, "tasks", "kill", "-s", "SIGKILL", containerID).Run() //nolint:errcheck // best-effort cleanup
		_ = exec.CommandContext(cleanCtx, c.Binary, "-n", c.CtrNamespace, "tasks", "rm", "-f", containerID).Run()              //nolint:errcheck // best-effort cleanup
		_ = exec.CommandContext(cleanCtx, c.Binary, "-n", c.CtrNamespace, "containers", "rm", containerID).Run()               //nolint:errcheck // best-effort cleanup
	default:
		_ = exec.CommandContext(cleanCtx, c.Binary, "rm", "-f", containerID).Run() //nolint:errcheck // best-effort cleanup
	}
}

// BuildRunArgs builds the exact container runtime arguments for spec.
func (c *CLI) BuildRunArgs(spec RunSpec) []string {
	if c.Kind == KindCtr {
		return c.buildCtrRunArgs(spec)
	}

	return c.buildOCIArgs(spec)
}

func (c *CLI) buildOCIArgs(spec RunSpec) []string {
	args := []string{"run", "--rm"}
	if spec.ContainerID != "" {
		args = append(args, "--name", spec.ContainerID)
	}

	devices := cmp.Or(strings.TrimSpace(spec.GPUDevices), "all")
	if spec.GPUs > 0 {
		switch c.Kind {
		case KindPodman:
			if strings.EqualFold(devices, "all") {
				args = append(args, "--device", "nvidia.com/gpu=all")
			} else {
				for d := range strings.SplitSeq(devices, ",") {
					if tok := strings.TrimSpace(d); tok != "" {
						args = append(args, "--device", "nvidia.com/gpu="+tok)
					}
				}
			}
		default: // docker, nerdctl
			if strings.EqualFold(devices, "all") {
				args = append(args, "--gpus", "all")
			} else if c.Kind == KindDocker && strings.Contains(devices, ",") {
				// Docker parses --gpus as CSV, so multi-device selectors must be CSV-quoted.
				args = append(args, "--gpus", fmt.Sprintf(`"device=%s"`, devices))
			} else {
				args = append(args, "--gpus", "device="+devices)
			}
		}
	}

	if spec.IPCLock {
		args = append(args, "--cap-add=IPC_LOCK", "--shm-size=1g", "--ulimit", "memlock=-1:-1")
	}

	if spec.HostNetwork {
		args = append(args, "--network=host")
	}

	if spec.Privileged {
		args = append(args, "--privileged")
	}

	for _, m := range spec.Mounts {
		mode := "rw"
		if m.ReadOnly {
			mode = "ro"
		}

		args = append(args, "-v", fmt.Sprintf("%s:%s:%s", m.Source, m.Target, mode))
	}

	for _, k := range slices.Sorted(maps.Keys(spec.Env)) {
		args = append(args, "-e", fmt.Sprintf("%s=%s", k, spec.Env[k]))
	}

	args = append(args, spec.Image)
	args = append(args, spec.Command...)
	args = append(args, spec.Args...)

	return args
}

func (c *CLI) buildCtrRunArgs(spec RunSpec) []string {
	// Bare ctr has no bridge/CNI plugin and does not populate /etc/hosts unless
	// --net-host is set, which causes NCCL localhost bootstrap/RAS lookups to fail.
	args := []string{"-n", c.CtrNamespace, "run", "--rm", "--net-host"}

	if spec.GPUs > 0 {
		if c.NvidiaRuntime != "" {
			args = append(args, "--runc-binary", c.NvidiaRuntime)
		}

		devices := cmp.Or(strings.TrimSpace(spec.GPUDevices), "all")
		args = append(args,
			"--env", "NVIDIA_VISIBLE_DEVICES="+devices,
			"--env", "NVIDIA_DRIVER_CAPABILITIES=all",
		)
	}

	if spec.IPCLock {
		args = append(args,
			"--cap-add", "CAP_IPC_LOCK",
			"--mount", "type=tmpfs,src=tmpfs,dst=/dev/shm,options=nosuid:nodev:mode=1777:size=1g",
		)
	}

	if spec.Privileged {
		args = append(args, "--privileged")
	}

	for _, m := range spec.Mounts {
		opt := "rbind:rw"
		if m.ReadOnly {
			opt = "rbind:ro"
		}

		args = append(args, "--mount", fmt.Sprintf("type=bind,src=%s,dst=%s,options=%s", m.Source, m.Target, opt))
	}

	for _, k := range slices.Sorted(maps.Keys(spec.Env)) {
		args = append(args, "--env", fmt.Sprintf("%s=%s", k, spec.Env[k]))
	}

	// ctr run expects: <image> <container-id> [command args...]
	args = append(args, spec.Image, cmp.Or(spec.ContainerID, "certify-stage"))
	args = append(args, spec.Command...)
	args = append(args, spec.Args...)

	return args
}

// Verify checks that the detected container runtime daemon is responsive.
func (c *CLI) Verify(ctx context.Context) error {
	var cmd *exec.Cmd

	switch c.Kind {
	case KindCtr:
		cmd = exec.CommandContext(ctx, c.Binary, "version")
	default:
		cmd = exec.CommandContext(ctx, c.Binary, "info")
	}

	var stderr bytes.Buffer

	cmd.Stderr = &stderr

	if err := cmd.Run(); err != nil {
		msg := strings.TrimSpace(stderr.String())
		if msg != "" {
			return fmt.Errorf("%s daemon check failed: %s", c.Kind, msg)
		}

		return fmt.Errorf("%s daemon check failed: %w", c.Kind, err)
	}

	return nil
}
