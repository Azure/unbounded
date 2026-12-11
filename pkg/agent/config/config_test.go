// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package config

import (
	"encoding/json"
	"os"
	"strings"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"k8s.io/apimachinery/pkg/util/validation"
	clientcmdapi "k8s.io/client-go/tools/clientcmd/api"
)

func TestKubeletAuthInfo_Validate(t *testing.T) {
	t.Parallel()

	tests := []struct {
		name    string
		auth    KubeletAuthInfo
		wantErr string
	}{
		{
			name: "bootstrap token only",
			auth: KubeletAuthInfo{
				BootstrapToken: "abc123.secret456",
			},
		},
		{
			name: "exec credential only",
			auth: KubeletAuthInfo{
				ExecCredential: &clientcmdapi.ExecConfig{
					Command:    "/usr/local/bin/kubelogin",
					APIVersion: "client.authentication.k8s.io/v1",
				},
			},
		},
		{
			name: "both set",
			auth: KubeletAuthInfo{
				BootstrapToken: "abc123.secret456",
				ExecCredential: &clientcmdapi.ExecConfig{
					Command: "/usr/local/bin/kubelogin",
				},
			},
			wantErr: "mutually exclusive",
		},
		{
			name:    "neither set",
			auth:    KubeletAuthInfo{},
			wantErr: "one of BootstrapToken or ExecCredential must be set",
		},
		{
			name: "exec credential without command",
			auth: KubeletAuthInfo{
				ExecCredential: &clientcmdapi.ExecConfig{
					APIVersion: "client.authentication.k8s.io/v1",
				},
			},
			wantErr: "Command is required",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			err := tt.auth.Validate()
			if tt.wantErr != "" {
				require.Error(t, err)
				assert.Contains(t, err.Error(), tt.wantErr)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestCRIConfig_JSONRoundTrip(t *testing.T) {
	t.Parallel()

	cfg := AgentConfig{
		MachineName: "test",
		CRI: CRIConfig{
			Containerd: ContainerdConfig{Version: "2.1.0"},
			Runc:       RuncConfig{Version: "1.2.0"},
		},
		CNI:                   CNIConfig{PluginVersion: "1.6.0"},
		AdditionalHostDevices: []string{"/dev/uinput"},
		AdditionalHostMounts: []AdditionalHostMount{{
			Source:   "/opt/config",
			Target:   "/etc/config",
			ReadOnly: true,
		}},
		Gantry: &GantryConfig{Disabled: true},
	}

	data, err := json.Marshal(cfg)
	require.NoError(t, err)

	var decoded AgentConfig
	require.NoError(t, json.Unmarshal(data, &decoded))

	assert.Equal(t, "2.1.0", decoded.CRI.Containerd.Version)
	assert.Equal(t, "1.2.0", decoded.CRI.Runc.Version)
	assert.Equal(t, "1.6.0", decoded.CNI.PluginVersion)
	assert.Equal(t, []string{"/dev/uinput"}, decoded.AdditionalHostDevices)
	assert.Equal(t, []AdditionalHostMount{{
		Source:   "/opt/config",
		Target:   "/etc/config",
		ReadOnly: true,
	}}, decoded.AdditionalHostMounts)
	require.NotNil(t, decoded.Gantry)
	assert.True(t, decoded.Gantry.Disabled)
}

func TestAgentConfig_RegistryMirrorJSONRoundTrip(t *testing.T) {
	t.Parallel()

	cfg := AgentConfig{
		MachineName:    "test",
		RegistryMirror: "10.0.0.1:5000",
	}

	data, err := json.Marshal(cfg)
	require.NoError(t, err)

	var decoded AgentConfig
	require.NoError(t, json.Unmarshal(data, &decoded))

	assert.Equal(t, "10.0.0.1:5000", decoded.RegistryMirror)
}

func TestAgentConfig_MirrorReference(t *testing.T) {
	t.Parallel()

	tests := []struct {
		name   string
		mirror string
		ref    string
		want   string
	}{
		{
			name: "no mirror",
			ref:  "ghcr.io/azure/agent:v1",
			want: "ghcr.io/azure/agent:v1",
		},
		{
			name:   "registry reference",
			mirror: "10.0.0.1:5000",
			ref:    "ghcr.io/azure/agent:v1",
			want:   "10.0.0.1:5000/ghcr.io/azure/agent:v1",
		},
		{
			name:   "oci reference",
			mirror: "10.0.0.1:5000",
			ref:    "oci://ghcr.io/azure/bundle:v1",
			want:   "oci://10.0.0.1:5000/ghcr.io/azure/bundle:v1",
		},
		{
			name:   "oci reference with path",
			mirror: "10.0.0.1:5000",
			ref:    "oci://ghcr.io/azure/bundle:v1#manifest.json",
			want:   "oci://10.0.0.1:5000/ghcr.io/azure/bundle:v1#manifest.json",
		},
		{
			name:   "file URL",
			mirror: "10.0.0.1:5000",
			ref:    "file:///var/lib/unbounded/bundle",
			want:   "file:///var/lib/unbounded/bundle",
		},
		{
			name:   "https URL",
			mirror: "10.0.0.1:5000",
			ref:    "https://example.test/bundle.tar.gz",
			want:   "https://example.test/bundle.tar.gz",
		},
		{
			name:   "mirror with http prefix",
			mirror: "http://10.0.0.1:5000",
			ref:    "ghcr.io/azure/agent:v1",
			want:   "10.0.0.1:5000/ghcr.io/azure/agent:v1",
		},
		{
			name:   "mirror with https prefix",
			mirror: "https://registry.lan:5000",
			ref:    "ghcr.io/azure/agent:v1",
			want:   "registry.lan:5000/ghcr.io/azure/agent:v1",
		},
		{
			name:   "mirror with trailing slash",
			mirror: "http://10.0.0.1:5000/",
			ref:    "ghcr.io/azure/agent:v1",
			want:   "10.0.0.1:5000/ghcr.io/azure/agent:v1",
		},
		{
			name:   "reference with its own host port",
			mirror: "10.0.0.1:5000",
			ref:    "registry.lan:5000/azure/agent:v1",
			want:   "10.0.0.1:5000/registry.lan_5000/azure/agent:v1",
		},
		{
			name:   "oci artifact source with a host port",
			mirror: "10.0.0.1:5000",
			ref:    "oci://registry.lan:5000/azure/bootstrap:tag",
			want:   "oci://10.0.0.1:5000/registry.lan_5000/azure/bootstrap:tag",
		},
		{
			name:   "empty reference",
			mirror: "10.0.0.1:5000",
			ref:    "",
			want:   "",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			cfg := &AgentConfig{RegistryMirror: tt.mirror}
			assert.Equal(t, tt.want, cfg.MirrorReference(tt.ref))
		})
	}
}

func TestIsSystemdDeviceGroupSpecifier(t *testing.T) {
	t.Parallel()

	tests := []struct {
		name  string
		value string
		want  bool
	}{
		{name: "character group", value: "char-input", want: true},
		{name: "character wildcard", value: "char-*", want: true},
		{name: "block group", value: "block-loop", want: true},
		{name: "block wildcard", value: "block-*", want: true},
		{name: "empty group", value: "char-", want: false},
		{name: "slash group", value: "char-/", want: false},
		{name: "slash wildcard", value: "char-/*", want: false},
		{name: "nested group", value: "char-input/foo", want: false},
		{name: "question mark wildcard", value: "block-??", want: false},
		{name: "device path group", value: "block-/dev/sda", want: false},
		{name: "parent traversal group", value: "char-..", want: false},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()
			require.Equal(t, tt.want, IsSystemdDeviceGroupSpecifier(tt.value))
		})
	}
}

func TestValidateAdditionalHostDeviceRejectsInvalidGroupSpecifiers(t *testing.T) {
	t.Parallel()

	for _, value := range []string{"char-/", "char-input/foo", "block-/dev/sda", "char-.."} {
		require.Error(t, validateAdditionalHostDevice(value), value)
	}
}

func TestAgentConfig_Validate(t *testing.T) {
	t.Parallel()

	valid := func() *AgentConfig {
		return &AgentConfig{
			MachineName: "machine-1",
			NodeName:    "node-1",
			Cluster: AgentClusterConfig{
				CaCertBase64: "Y2E=",
				ClusterDNS:   "10.0.0.10",
				Version:      "1.34.0",
			},
			Kubelet: AgentKubeletConfig{
				ApiServer: "https://api.example.com:443",
				Auth: KubeletAuthInfo{
					BootstrapToken: "abc123.secret456",
				},
			},
		}
	}

	tests := []struct {
		name    string
		mutate  func(*AgentConfig)
		wantErr string
	}{
		{
			name: "valid",
		},
		{
			name: "missing machine name",
			mutate: func(cfg *AgentConfig) {
				cfg.MachineName = ""
			},
			wantErr: "MachineName",
		},
		{
			name: "invalid node name",
			mutate: func(cfg *AgentConfig) {
				cfg.NodeName = "Invalid_Node"
			},
			wantErr: "NodeName",
		},
		{
			name: "missing auth allowed",
			mutate: func(cfg *AgentConfig) {
				cfg.Kubelet.Auth = KubeletAuthInfo{}
			},
		},
		{
			name: "additional host device",
			mutate: func(cfg *AgentConfig) {
				cfg.AdditionalHostDevices = []string{"/dev/uinput"}
			},
		},
		{
			name: "additional host device group",
			mutate: func(cfg *AgentConfig) {
				cfg.AdditionalHostDevices = []string{"char-input", "char-pts", "block-*"}
			},
		},
		{
			name: "additional host mount device allow",
			mutate: func(cfg *AgentConfig) {
				cfg.AdditionalHostMounts = []AdditionalHostMount{{Source: "/dev/dri", DeviceAllow: []string{"char-drm", "/dev/dri/card0"}}}
			},
		},
		{
			name: "additional host mount device allow outside dev",
			mutate: func(cfg *AgentConfig) {
				cfg.AdditionalHostMounts = []AdditionalHostMount{{Source: "/dev/dri", DeviceAllow: []string{"/etc/passwd"}}}
			},
			wantErr: "AdditionalHostMounts[0].DeviceAllow[0]",
		},
		{
			name: "additional host device group with invalid characters",
			mutate: func(cfg *AgentConfig) {
				cfg.AdditionalHostDevices = []string{"char-input=all"}
			},
			wantErr: "AdditionalHostDevices",
		},
		{
			name: "additional host device outside dev",
			mutate: func(cfg *AgentConfig) {
				cfg.AdditionalHostDevices = []string{"/sys/class/uinput"}
			},
			wantErr: "AdditionalHostDevices",
		},
		{
			name: "additional host device with bind separator",
			mutate: func(cfg *AgentConfig) {
				cfg.AdditionalHostDevices = []string{"/dev/uinput:/dev/uinput"}
			},
			wantErr: "AdditionalHostDevices",
		},
		{
			name: "additional host mounts",
			mutate: func(cfg *AgentConfig) {
				cfg.AdditionalHostMounts = []AdditionalHostMount{
					{Source: "/opt/config", ReadOnly: true},
					{Source: "/var/lib/data", Target: "/data"},
				}
			},
		},
		{
			name: "additional host mount relative source",
			mutate: func(cfg *AgentConfig) {
				cfg.AdditionalHostMounts = []AdditionalHostMount{{Source: "opt/config"}}
			},
			wantErr: "AdditionalHostMounts[0].Source",
		},
		{
			name: "nspawn lifecycle commands",
			mutate: func(cfg *AgentConfig) {
				cfg.NSpawnLifecycle = &NSpawnLifecycleConfig{
					PreStartCommand:  "/usr/bin/systemctl start app-pre-start@%i.service",
					PostStartCommand: "/usr/bin/systemctl start app-post-start@%i.service",
				}
			},
		},
		{
			name: "nspawn lifecycle without post-start command",
			mutate: func(cfg *AgentConfig) {
				cfg.NSpawnLifecycle = &NSpawnLifecycleConfig{
					PreStartCommand: "/usr/bin/systemctl start app-pre-start@%i.service",
				}
			},
			wantErr: "NSpawnLifecycle.PostStartCommand",
		},
		{
			name: "additional host mount unclean target",
			mutate: func(cfg *AgentConfig) {
				cfg.AdditionalHostMounts = []AdditionalHostMount{{
					Source: "/opt/config",
					Target: "/etc/../config",
				}}
			},
			wantErr: "AdditionalHostMounts[0].Target",
		},
		{
			name: "additional host mount unsafe path",
			mutate: func(cfg *AgentConfig) {
				cfg.AdditionalHostMounts = []AdditionalHostMount{{Source: "/opt/config:/etc/config"}}
			},
			wantErr: "AdditionalHostMounts[0].Source",
		},
		{
			name: "additional host mount control character",
			mutate: func(cfg *AgentConfig) {
				cfg.AdditionalHostMounts = []AdditionalHostMount{{Source: "/opt/config\u0000"}}
			},
			wantErr: "AdditionalHostMounts[0].Source",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			cfg := valid()
			if tt.mutate != nil {
				tt.mutate(cfg)
			}

			err := cfg.Validate()
			if tt.wantErr != "" {
				require.ErrorContains(t, err, tt.wantErr)
				return
			}

			require.NoError(t, err)
		})
	}
}

func TestCRIConfig_OmittedWhenEmpty(t *testing.T) {
	t.Parallel()

	cfg := AgentConfig{MachineName: "test"}

	data, err := json.Marshal(cfg)
	require.NoError(t, err)

	var parsed map[string]interface{}
	require.NoError(t, json.Unmarshal(data, &parsed))

	// CRI sub-structs should have no version keys when empty (omitempty).
	cri := parsed["CRI"].(map[string]interface{})
	containerd := cri["Containerd"].(map[string]interface{})
	assert.NotContains(t, containerd, "Version")

	runc := cri["Runc"].(map[string]interface{})
	assert.NotContains(t, runc, "Version")

	cni := parsed["CNI"].(map[string]interface{})
	assert.NotContains(t, cni, "PluginVersion")
}

func TestAgentConfig_DeepCopy(t *testing.T) {
	t.Parallel()

	original := &AgentConfig{
		MachineName: "machine-a",
		Kubelet: AgentKubeletConfig{
			Labels: map[string]string{
				"env": "test",
			},
			RegisterWithTaints: []string{"dedicated=test:NoSchedule"},
			Configuration: map[string]any{
				"logging":              map[string]any{"verbosity": 2},
				"featureGates":         map[string]bool{"Example": true},
				"allowedUnsafeSysctls": []string{"net.ipv4.ip_local_port_range"},
			},
			ImageCredentialProvider: &ImageCredentialProvider{
				ConfigPath: "/etc/kubernetes/credential-provider.yaml",
				BinDir:     "/usr/local/lib/kubelet-credential-providers",
			},
		},
		AdditionalHostDevices: []string{"/dev/uinput"},
		AdditionalHostMounts: []AdditionalHostMount{{
			Source: "/opt/config",
		}},
		Gantry: &GantryConfig{Disabled: true},
		NSpawnLifecycle: &NSpawnLifecycleConfig{
			PreStartCommand:  "/usr/bin/systemctl start app-pre-start@%i.service",
			PostStartCommand: "/usr/bin/systemctl start app-post-start@%i.service",
		},
	}

	copy := original.DeepCopy()
	require.NotSame(t, original, copy)

	originalJSON, err := json.Marshal(original)
	require.NoError(t, err)
	copyJSON, err := json.Marshal(copy)
	require.NoError(t, err)
	require.JSONEq(t, string(originalJSON), string(copyJSON))

	copy.Kubelet.Labels["env"] = "prod"
	copy.Kubelet.RegisterWithTaints[0] = "dedicated=prod:NoSchedule"
	copy.Kubelet.Configuration["logging"].(map[string]any)["verbosity"] = 4
	copy.Kubelet.Configuration["featureGates"].(map[string]any)["Example"] = false
	copy.Kubelet.Configuration["allowedUnsafeSysctls"].([]any)[0] = "kernel.shm_rmid_forced"
	copy.Kubelet.ImageCredentialProvider.ConfigPath = "/etc/kubernetes/other.yaml"
	copy.AdditionalHostDevices[0] = "/dev/input/event0"
	copy.AdditionalHostMounts[0].Source = "/opt/other"
	copy.Gantry.Disabled = false
	copy.NSpawnLifecycle.PreStartCommand = "/usr/bin/true"

	require.Equal(t, "test", original.Kubelet.Labels["env"])
	require.Equal(t, "dedicated=test:NoSchedule", original.Kubelet.RegisterWithTaints[0])
	require.Equal(t, 2, original.Kubelet.Configuration["logging"].(map[string]any)["verbosity"])
	require.True(t, original.Kubelet.Configuration["featureGates"].(map[string]bool)["Example"])
	require.Equal(t, "net.ipv4.ip_local_port_range", original.Kubelet.Configuration["allowedUnsafeSysctls"].([]string)[0])
	require.Equal(t, "/etc/kubernetes/credential-provider.yaml", original.Kubelet.ImageCredentialProvider.ConfigPath)
	require.Equal(t, "/dev/uinput", original.AdditionalHostDevices[0])
	require.Equal(t, "/opt/config", original.AdditionalHostMounts[0].Source)
	require.True(t, original.Gantry.Disabled)
	require.Equal(t, "/usr/bin/systemctl start app-pre-start@%i.service", original.NSpawnLifecycle.PreStartCommand)
}

func TestGantryConfigValidateAndDeepCopy(t *testing.T) {
	t.Parallel()

	orig := &GantryConfig{
		StartupNoFallbackEnabled:    true,
		StartupNoFallbackRegistries: []string{"myacr.azurecr.io", "registry.example.com:5000", "10.0.0.5:5000"},
		StartupNoFallbackTimeout:    "3m",
	}
	require.NoError(t, orig.Validate())

	copied := orig.DeepCopy()
	copied.StartupNoFallbackRegistries[0] = "other.azurecr.io"
	require.Equal(t, "myacr.azurecr.io", orig.StartupNoFallbackRegistries[0])

	for _, tc := range []struct {
		name    string
		cfg     *GantryConfig
		wantErr string
	}{
		{name: "nil", cfg: nil},
		{name: "empty", cfg: &GantryConfig{}},
		{
			name: "flag off with registries",
			cfg:  &GantryConfig{StartupNoFallbackRegistries: []string{"myacr.azurecr.io"}},
		},
		{
			name:    "flag on without registries",
			cfg:     &GantryConfig{StartupNoFallbackEnabled: true},
			wantErr: "requires at least one entry",
		},
		{
			name:    "disabled with registries",
			cfg:     &GantryConfig{Disabled: true, StartupNoFallbackRegistries: []string{"myacr.azurecr.io"}},
			wantErr: "cannot be set when Gantry.Disabled is true",
		},
		{
			name:    "empty registry",
			cfg:     &GantryConfig{StartupNoFallbackRegistries: []string{""}},
			wantErr: "must not be empty",
		},
		{
			name:    "url with scheme",
			cfg:     &GantryConfig{StartupNoFallbackRegistries: []string{"https://myacr.azurecr.io"}},
			wantErr: "bare registry hostname",
		},
		{
			name:    "path traversal",
			cfg:     &GantryConfig{StartupNoFallbackRegistries: []string{"../etc"}},
			wantErr: "bare registry hostname",
		},
		{
			name:    "default dir reserved",
			cfg:     &GantryConfig{StartupNoFallbackRegistries: []string{"_default"}},
			wantErr: "bare registry hostname",
		},
		{
			name:    "invalid port",
			cfg:     &GantryConfig{StartupNoFallbackRegistries: []string{"myacr.azurecr.io:99999"}},
			wantErr: "invalid port",
		},
		{
			name:    "invalid timeout",
			cfg:     &GantryConfig{StartupNoFallbackTimeout: "not-a-duration"},
			wantErr: "StartupNoFallbackTimeout",
		},
		{
			name:    "non-positive timeout",
			cfg:     &GantryConfig{StartupNoFallbackTimeout: "0s"},
			wantErr: "must be positive",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()

			err := tc.cfg.Validate()
			if tc.wantErr == "" {
				require.NoError(t, err)
				return
			}

			require.ErrorContains(t, err, tc.wantErr)
		})
	}
}

func TestAgentKubeletConfigValidate(t *testing.T) {
	t.Parallel()

	tests := []struct {
		name          string
		configuration map[string]any
		wantErr       string
	}{
		{
			name: "valid nested configuration",
			configuration: map[string]any{
				"maxPods":              250,
				"logging":              map[string]any{"verbosity": 4},
				"featureGates":         map[string]bool{"Example": true},
				"allowedUnsafeSysctls": []string{"net.ipv4.ip_local_port_range"},
				"authorization": map[string]any{
					"webhook": map[string]any{"cacheAuthorizedTTL": "10m"},
				},
			},
		},
		{name: "agent-owned api version", configuration: map[string]any{"apiVersion": "v1"}, wantErr: "apiVersion is not supported"},
		{name: "agent-owned kind", configuration: map[string]any{"kind": "KubeletConfiguration"}, wantErr: "kind is not supported"},
		{name: "agent-owned authentication", configuration: map[string]any{"authentication": map[string]any{}}, wantErr: "authentication is not supported"},
		{name: "authorization is not object", configuration: map[string]any{"authorization": "Webhook"}, wantErr: "authorization must be an object"},
		{name: "agent-owned authorization mode", configuration: map[string]any{"authorization": map[string]any{"mode": "AlwaysAllow"}}, wantErr: "authorization.mode is not supported"},
		{name: "agent-owned cluster DNS", configuration: map[string]any{"clusterDNS": []any{"10.0.0.10"}}, wantErr: "clusterDNS is not supported"},
		{name: "agent-owned runtime endpoint", configuration: map[string]any{"containerRuntimeEndpoint": "unix:///other.sock"}, wantErr: "containerRuntimeEndpoint is not supported"},
		{name: "agent-owned taints", configuration: map[string]any{"registerWithTaints": []any{}}, wantErr: "registerWithTaints is not supported"},
		{name: "agent-owned certificate rotation", configuration: map[string]any{"rotateCertificates": false}, wantErr: "rotateCertificates is not supported"},
		{name: "unsupported nested type", configuration: map[string]any{"logging": make(chan string)}, wantErr: "JSON-compatible values"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			err := (&AgentKubeletConfig{Configuration: tt.configuration}).Validate()
			if tt.wantErr == "" {
				require.NoError(t, err)
				return
			}

			require.ErrorContains(t, err, tt.wantErr)
		})
	}
}

func TestImageCredentialProviderValidate(t *testing.T) {
	t.Parallel()

	tests := []struct {
		name     string
		provider *ImageCredentialProvider
		wantErr  string
	}{
		{name: "unset"},
		{
			name: "valid",
			provider: &ImageCredentialProvider{
				ConfigPath: "/etc/kubernetes/credential-provider.yaml",
				BinDir:     "/usr/local/lib/kubelet-credential-providers",
			},
		},
		{name: "missing config path", provider: &ImageCredentialProvider{BinDir: "/usr/bin"}, wantErr: "ConfigPath"},
		{name: "relative config path", provider: &ImageCredentialProvider{ConfigPath: "config.yaml", BinDir: "/usr/bin"}, wantErr: "absolute path"},
		{name: "unclean binary directory", provider: &ImageCredentialProvider{ConfigPath: "/etc/config.yaml", BinDir: "/usr/local/../bin"}, wantErr: "clean absolute path"},
		{name: "unsafe config path", provider: &ImageCredentialProvider{ConfigPath: `/etc/config"bad.yaml`, BinDir: "/usr/bin"}, wantErr: "unsafe in a systemd argument"},
		{name: "single quote in config path", provider: &ImageCredentialProvider{ConfigPath: "/etc/config'prod'.yaml", BinDir: "/usr/bin"}, wantErr: "Kubelet.ImageCredentialProvider.ConfigPath"},
		{name: "single quote in binary directory", provider: &ImageCredentialProvider{ConfigPath: "/etc/config.yaml", BinDir: "/usr/bin'prod'"}, wantErr: "Kubelet.ImageCredentialProvider.BinDir"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			err := tt.provider.Validate()
			if tt.wantErr == "" {
				require.NoError(t, err)
				return
			}

			require.ErrorContains(t, err, tt.wantErr)
		})
	}
}

func TestKubeletConfigDirValidate(t *testing.T) {
	t.Parallel()

	tests := []struct {
		name      string
		configDir string
		wantErr   string
	}{
		{name: "unset"},
		{name: "absolute path", configDir: "/etc/kubernetes/kubelet.conf.d"},
		{name: "relative path", configDir: "kubelet.conf.d", wantErr: "absolute path"},
		{name: "unclean path", configDir: "/etc/kubernetes/../kubelet.conf.d", wantErr: "clean absolute path"},
		{name: "unsafe path", configDir: `/etc/kubernetes/"config.d`, wantErr: "unsafe in a systemd argument"},
		{name: "single quotes", configDir: "/etc/kubernetes/config'prod'.d", wantErr: "unsafe in a systemd argument"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			err := (&AgentKubeletConfig{ConfigDir: tt.configDir}).Validate()
			if tt.wantErr == "" {
				require.NoError(t, err)
				return
			}

			require.ErrorContains(t, err, tt.wantErr)
		})
	}
}

func TestAgentConfig_DeepCopyNil(t *testing.T) {
	t.Parallel()

	var original *AgentConfig
	require.Nil(t, original.DeepCopy())
}

func TestAgentOfflineArtifacts_DeepCopy(t *testing.T) {
	t.Parallel()

	original := &AgentOfflineArtifacts{Source: "oci://registry.example.com/unbounded/bootstrap-artifacts:v1"}

	copy := original.DeepCopy()
	require.NotSame(t, original, copy)
	require.Equal(t, original, copy)

	copy.Source = "file:///opt/unbounded/artifacts"
	require.Equal(t, "oci://registry.example.com/unbounded/bootstrap-artifacts:v1", original.Source)
}

func TestAgentOfflineArtifacts_DeepCopyNil(t *testing.T) {
	t.Parallel()

	var original *AgentOfflineArtifacts
	require.Nil(t, original.DeepCopy())
}

func TestAgentConfig_OfflineArtifactsConfigured(t *testing.T) {
	t.Parallel()

	tests := []struct {
		name string
		cfg  *AgentConfig
		want bool
	}{
		{name: "nil config"},
		{name: "nil offline artifacts", cfg: &AgentConfig{}},
		{name: "empty source", cfg: &AgentConfig{OfflineArtifacts: &AgentOfflineArtifacts{}}},
		{name: "whitespace source", cfg: &AgentConfig{OfflineArtifacts: &AgentOfflineArtifacts{Source: "   "}}},
		{name: "configured", cfg: &AgentConfig{OfflineArtifacts: &AgentOfflineArtifacts{Source: "file:///opt/unbounded/artifacts"}}, want: true},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			require.Equal(t, tt.want, tt.cfg.OfflineArtifactsConfigured())
		})
	}
}

func TestAgentConfig_BackfillNodeName(t *testing.T) {
	t.Parallel()

	tests := []struct {
		name        string
		nodeName    string
		machineName string
		want        string
		wantErr     string
	}{
		{
			name:        "config override",
			nodeName:    "configured-node",
			machineName: "machine-1",
			want:        "configured-node",
		},
		{
			name:        "trimmed config override",
			nodeName:    " configured-node ",
			machineName: "machine-1",
			want:        "configured-node",
		},
		{
			name:        "invalid config override errors",
			nodeName:    "Configured_Node",
			machineName: "machine-1",
			wantErr:     "node name override",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			cfg := &AgentConfig{
				MachineName: tt.machineName,
				NodeName:    tt.nodeName,
			}

			err := cfg.BackfillNodeName()
			if tt.wantErr != "" {
				require.ErrorContains(t, err, tt.wantErr)
				return
			}

			require.NoError(t, err)
			assert.Equal(t, tt.want, cfg.NodeName)
		})
	}
}

func TestAgentConfig_BackfillNodeName_UsesHostHostname(t *testing.T) {
	t.Parallel()

	cfg := &AgentConfig{MachineName: "machine-1"}

	err := cfg.BackfillNodeName()
	require.NoError(t, err)

	hostname, err := os.Hostname()
	require.NoError(t, err)

	want := "machine-1"
	if nodeName := strings.TrimSpace(hostname); len(validation.IsDNS1123Subdomain(nodeName)) == 0 {
		want = nodeName
	}

	assert.Equal(t, want, cfg.NodeName)
}
