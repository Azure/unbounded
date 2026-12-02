// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package workload

import (
	"errors"
	"testing"

	corev1 "k8s.io/api/core/v1"
)

func testConfig() Config {
	return DefaultConfig("custom-system", "registry.test/racer:v1", "registry.test/racer-object:v1")
}

func envMap(t *testing.T, c corev1.Container) map[string]corev1.EnvVar {
	t.Helper()

	out := map[string]corev1.EnvVar{}
	for _, e := range c.Env {
		if _, dup := out[e.Name]; dup {
			t.Fatalf("duplicate env %s", e.Name)
		}

		out[e.Name] = e
	}

	return out
}

func TestDaemonSetRuntimeContract(t *testing.T) {
	ds, err := DaemonSet(testConfig())
	if err != nil {
		t.Fatal(err)
	}

	pod := ds.Spec.Template.Spec
	if pod.ServiceAccountName != "racer" || pod.AutomountServiceAccountToken == nil || *pod.AutomountServiceAccountToken {
		t.Fatalf("service account wiring = %q %v", pod.ServiceAccountName, pod.AutomountServiceAccountToken)
	}

	if len(pod.Containers) != 1 {
		t.Fatalf("containers = %d", len(pod.Containers))
	}

	env := envMap(t, pod.Containers[0])
	for name, path := range map[string]string{
		"RACER_NAMESPACE": "metadata.namespace", "RACER_POD_NAME": "metadata.name", "RACER_POD_UID": "metadata.uid",
		"RACER_NODE_NAME": "spec.nodeName", "RACER_POD_IP": "status.podIP",
		"RACER_POD_IPS": "status.podIPs",
	} {
		if e := env[name]; e.ValueFrom == nil || e.ValueFrom.FieldRef == nil || e.ValueFrom.FieldRef.FieldPath != path {
			t.Fatalf("%s = %+v, want downward %s", name, e, path)
		}
	}

	if env["RACER_OBJECT_IMAGE"].Value != "registry.test/racer-object:v1" {
		t.Fatalf("RACER_OBJECT_IMAGE = %q", env["RACER_OBJECT_IMAGE"].Value)
	}

	// The runtime derives the cluster from the state Secret and discovers
	// seats through Leases; no controller wiring may remain. Listeners and
	// paths are fixed in the dataplane, so the Pod does not set them.
	for _, name := range []string{
		ControlSeatsKey, "RACER_CLUSTER_ID", "RACER_CONTROL_ENDPOINT", "RACER_CONTROL_TRUST_BUNDLE",
		"RACER_PEER_LISTEN", "RACER_DIAGNOSTICS_LISTEN", "RACER_CONTROL_LISTEN", "RACER_WEBHOOK_LISTEN",
		"RACER_CONTROL_TOKEN", "RACER_AZURE_FEDERATED_TOKEN_FILE", "RACER_IDENTITY_DIRECTORY",
		"RACER_SLAB_DIRECTORY", "RACER_DEVICE_DIRECTORY",
	} {
		if _, ok := env[name]; ok {
			t.Fatalf("obsolete env %s present", name)
		}
	}

	if len(env) != 9 {
		t.Fatalf("env = %v, want the 7 RACER_* wiring variables and 2 NVIDIA variables", env)
	}

	volumes := map[string]corev1.Volume{}
	for _, v := range pod.Volumes {
		volumes[v.Name] = v
	}

	if _, ok := volumes["bootstrap"]; ok {
		t.Fatal("bootstrap CA volume must not be mounted")
	}

	api := volumes["kube-api-access"].Projected
	if api == nil || len(api.Sources) != 3 || api.Sources[0].ServiceAccountToken == nil || api.Sources[0].ServiceAccountToken.Audience != "" ||
		api.Sources[1].ConfigMap == nil || api.Sources[1].ConfigMap.Name != "kube-root-ca.crt" ||
		api.Sources[2].DownwardAPI == nil || api.Sources[2].DownwardAPI.Items[0].Path != "namespace" {
		t.Fatalf("API credentials = %+v", api)
	}

	control := volumes["token"].Projected
	if control == nil || len(control.Sources) != 1 || control.Sources[0].ServiceAccountToken.Audience != "racer-control" {
		t.Fatalf("control token = %+v", control)
	}

	azure := volumes["azure-identity-token"].Projected
	if azure == nil || len(azure.Sources) != 1 || azure.Sources[0].ServiceAccountToken == nil ||
		azure.Sources[0].ServiceAccountToken.Audience != "api://AzureADTokenExchange" ||
		azure.Sources[0].ServiceAccountToken.Path != "azure-identity-token" ||
		azure.Sources[0].ServiceAccountToken.ExpirationSeconds == nil || *azure.Sources[0].ServiceAccountToken.ExpirationSeconds != 3600 {
		t.Fatalf("Azure federated token = %+v", azure)
	}

	mounts := map[string]string{}
	for _, m := range pod.Containers[0].VolumeMounts {
		mounts[m.Name] = m.MountPath

		if m.Name == "azure-identity-token" && !m.ReadOnly {
			t.Fatal("Azure federated token mount must be read-only")
		}
	}

	if mounts["azure-identity-token"] != "/var/run/secrets/azure/tokens" {
		t.Fatalf("Azure federated token mount = %q", mounts["azure-identity-token"])
	}

	// The dataplane reads these fixed paths, so the mounts must not move.
	for name, path := range map[string]string{
		"kube-api-access": "/var/run/secrets/kubernetes.io/serviceaccount",
		"token":           "/var/run/racer-token",
		"identity":        "/var/lib/racer/identity",
		"slabs":           "/var/lib/racer/slabs",
		"sockets":         "/run/racer",
		"devices":         "/host/dev",
		"infiniband":      "/dev/infiniband",
	} {
		if mounts[name] != path {
			t.Fatalf("mount %s = %q, want %q", name, mounts[name], path)
		}
	}

	ports := map[string]int32{}
	for _, p := range pod.Containers[0].Ports {
		ports[p.Name] = p.ContainerPort
	}

	if ports["peer"] != 8082 || ports["diagnostics"] != 9090 || ports["control"] != 8443 || ports["webhook"] != 9443 {
		t.Fatalf("ports = %v", ports)
	}

	probe := pod.Containers[0].ReadinessProbe
	if probe == nil || probe.HTTPGet == nil || probe.HTTPGet.Port.String() != "diagnostics" {
		t.Fatalf("readiness probe = %+v", probe)
	}
}

func TestDaemonSetUsesPodNetwork(t *testing.T) {
	ds, err := DaemonSet(testConfig())
	if err != nil {
		t.Fatal(err)
	}

	// hostNetwork is an administrator override, not a workload setting.
	if ds.Spec.Template.Spec.HostNetwork || ds.Spec.Template.Spec.DNSPolicy != corev1.DNSClusterFirst {
		t.Fatalf("hostNetwork = %v, dnsPolicy = %s", ds.Spec.Template.Spec.HostNetwork, ds.Spec.Template.Spec.DNSPolicy)
	}
}

func TestConfigValidation(t *testing.T) {
	for name, mutate := range map[string]func(*Config){
		"namespace":       func(c *Config) { c.Namespace = "Bad_NS" },
		"dataplane image": func(c *Config) { c.DataplaneImage = " " },
		"object image":    func(c *Config) { c.ObjectImage = "" },
	} {
		t.Run(name, func(t *testing.T) {
			cfg := testConfig()
			mutate(&cfg)

			if _, err := DaemonSet(cfg); !errors.Is(err, ErrInvalid) {
				t.Fatalf("err = %v, want ErrInvalid", err)
			}
		})
	}
}

func TestDaemonSetRequestsMemoryAndCPUWithoutLimit(t *testing.T) {
	ds, err := DaemonSet(testConfig())
	if err != nil {
		t.Fatal(err)
	}

	resources := ds.Spec.Template.Spec.Containers[0].Resources
	if got := resources.Requests.Memory().String(); got != DataplaneMemoryRequest {
		t.Fatalf("memory request = %q, want %q", got, DataplaneMemoryRequest)
	}

	if got := resources.Requests.Cpu().String(); got != DataplaneCPURequest {
		t.Fatalf("cpu request = %q, want %q", got, DataplaneCPURequest)
	}

	if len(resources.Limits) != 0 {
		t.Fatalf("dataplane must not set a default limit, got %v", resources.Limits)
	}
}

func TestNVIDIAInjectionModes(t *testing.T) {
	for _, tc := range []struct {
		name    string
		mode    NVIDIAInjection
		wantEnv bool
		wantCDI bool
	}{
		{name: "default", wantEnv: true},
		{name: "off", mode: NVIDIAOff},
		{name: "env", mode: NVIDIAEnv, wantEnv: true},
		{name: "cdi", mode: NVIDIACDI, wantEnv: true, wantCDI: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			cfg := testConfig()
			cfg.NVIDIA = tc.mode

			ds, err := DaemonSet(cfg)
			if err != nil {
				t.Fatal(err)
			}

			template := ds.Spec.Template
			container := template.Spec.Containers[0]
			env := envMap(t, container)

			devices, hasDevices := env["NVIDIA_VISIBLE_DEVICES"]
			caps, hasCaps := env["NVIDIA_DRIVER_CAPABILITIES"]

			if hasDevices != tc.wantEnv || hasCaps != tc.wantEnv {
				t.Fatalf("NVIDIA env present = %v/%v, want %v", hasDevices, hasCaps, tc.wantEnv)
			}

			if tc.wantEnv && (devices.Value != "all" || caps.Value != "compute,utility") {
				t.Fatalf("NVIDIA env = %q/%q", devices.Value, caps.Value)
			}

			value, hasCDI := template.Annotations[CDIAnnotation]
			if hasCDI != tc.wantCDI || (hasCDI && value != "nvidia.com/gpu=all") {
				t.Fatalf("CDI annotation = %q (present %v), want present %v", value, hasCDI, tc.wantCDI)
			}

			// /dev/nvidia-fs* reaches the container through privileged
			// mode, not the runtime's NVIDIA_GDS hook.
			if _, ok := env["NVIDIA_GDS"]; ok {
				t.Fatal("NVIDIA_GDS must not be set")
			}

			if container.SecurityContext == nil || container.SecurityContext.Privileged == nil || !*container.SecurityContext.Privileged {
				t.Fatal("dataplane must be privileged to see /dev/nvidia-fs*")
			}

			// cuFile classifies slab devices through the host udev database.
			hasUdevVolume := false

			for _, volume := range template.Spec.Volumes {
				if volume.Name == "udev" {
					hasUdevVolume = volume.HostPath != nil && volume.HostPath.Path == "/run/udev"
				}
			}

			hasUdevMount := false

			for _, mount := range container.VolumeMounts {
				if mount.Name == "udev" {
					hasUdevMount = mount.MountPath == "/run/udev" && mount.ReadOnly
				}
			}

			if hasUdevVolume != tc.wantEnv || hasUdevMount != tc.wantEnv {
				t.Fatalf("udev volume/mount = %v/%v, want %v", hasUdevVolume, hasUdevMount, tc.wantEnv)
			}

			// cuFile writes its log to an emptyDir on the read-only root.
			hasLogVolume, hasLogMount := false, false

			for _, volume := range template.Spec.Volumes {
				if volume.Name == "cufile-log" {
					hasLogVolume = volume.EmptyDir != nil && volume.EmptyDir.SizeLimit != nil && volume.EmptyDir.SizeLimit.String() == CUFileLogSizeLimit
				}
			}

			for _, mount := range container.VolumeMounts {
				if mount.Name == "cufile-log" {
					hasLogMount = mount.MountPath == CUFileLogDirectory && !mount.ReadOnly
				}
			}

			if hasLogVolume != tc.wantEnv || hasLogMount != tc.wantEnv {
				t.Fatalf("cufile-log volume/mount = %v/%v, want %v", hasLogVolume, hasLogMount, tc.wantEnv)
			}

			// GPU libraries must never come from a GPU resource request.
			for _, list := range []corev1.ResourceList{container.Resources.Requests, container.Resources.Limits} {
				if _, ok := list["nvidia.com/gpu"]; ok {
					t.Fatal("dataplane must not request nvidia.com/gpu")
				}
			}
		})
	}
}

func TestNVIDIAInjectionRejectsUnknownMode(t *testing.T) {
	for _, mode := range []NVIDIAInjection{"true", "auto", "CDI"} {
		cfg := testConfig()
		cfg.NVIDIA = mode

		if _, err := DaemonSet(cfg); !errors.Is(err, ErrInvalid) {
			t.Fatalf("mode %q: err = %v, want ErrInvalid", mode, err)
		}
	}
}
