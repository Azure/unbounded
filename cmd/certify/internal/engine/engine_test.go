// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package engine

import (
	"slices"
	"strings"
	"testing"
)

func TestBuildRunArgsAcrossEngines(t *testing.T) {
	t.Parallel()

	spec := RunSpec{
		ContainerID: "cert-1",
		Image:       "nvcr.io/nvidia/pytorch@sha256:abc",
		Command:     []string{"/bin/bash", "/certification/scripts/gpu-inventory.sh"},
		Env:         map[string]string{"CERTIFICATION_RESULTS_DIR": "/results"},
		Mounts: []Mount{
			{Source: "/tmp/scripts", Target: "/certification/scripts", ReadOnly: true},
			{Source: "/tmp/results", Target: "/results", ReadOnly: false},
		},
		GPUs:        3,
		GPUDevices:  "0,2,3",
		IPCLock:     true,
		HostNetwork: true,
	}

	dockerCLI := &CLI{Kind: KindDocker, Binary: "docker"}
	dArgs := dockerCLI.BuildRunArgs(spec)

	if idx := slices.Index(dArgs, "--gpus"); idx < 0 || idx+1 >= len(dArgs) || dArgs[idx+1] != `"device=0,2,3"` {
		t.Fatalf("docker --gpus must CSV-quote multi-device selector, got %v", dArgs)
	}

	for _, want := range []string{"--cap-add=IPC_LOCK", "--shm-size=1g", "--network=host", "/tmp/scripts:/certification/scripts:ro"} {
		if !slices.Contains(dArgs, want) {
			t.Fatalf("docker args missing %q: %v", want, dArgs)
		}
	}

	podmanCLI := &CLI{Kind: KindPodman, Binary: "podman"}
	pArgs := strings.Join(podmanCLI.BuildRunArgs(spec), " ")

	for _, want := range []string{"--device nvidia.com/gpu=0", "--device nvidia.com/gpu=2", "--device nvidia.com/gpu=3"} {
		if !strings.Contains(pArgs, want) {
			t.Fatalf("podman args missing %q: %s", want, pArgs)
		}
	}

	ctrCLI := &CLI{
		Kind:          KindCtr,
		Binary:        "ctr",
		CtrNamespace:  "k8s.io",
		NvidiaRuntime: "/usr/bin/nvidia-container-runtime",
		Platform:      "linux/arm64",
	}

	cArgs := ctrCLI.BuildRunArgs(spec)
	cJoined := strings.Join(cArgs, " ")

	for _, want := range []string{
		"-n k8s.io run --rm",
		"--runc-binary /usr/bin/nvidia-container-runtime",
		"--env NVIDIA_VISIBLE_DEVICES=0,2,3",
		"--cap-add CAP_IPC_LOCK",
		"dst=/dev/shm",
		"--net-host",
		"nvcr.io/nvidia/pytorch@sha256:abc cert-1 /bin/bash /certification/scripts/gpu-inventory.sh",
	} {
		if !strings.Contains(cJoined, want) {
			t.Fatalf("ctr args missing %q: %s", want, cJoined)
		}
	}

	pullArgs := ctrCLI.BuildPullArgs(spec.Image)
	if !slices.Equal(pullArgs, []string{"-n", "k8s.io", "images", "pull", "--platform", "linux/arm64", spec.Image}) {
		t.Fatalf("unexpected ctr pull args: %v", pullArgs)
	}
}
