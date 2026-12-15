// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package goalstates

import (
	"fmt"
	"log/slog"
	"os"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	clientcmdapi "k8s.io/client-go/tools/clientcmd/api"

	"github.com/Azure/unbounded/pkg/agent/config"
)

// discardLogger returns a logger that silently drops all output.
func discardLogger() *slog.Logger {
	return slog.New(slog.DiscardHandler)
}

func TestResolveNSpawnConfigDoesNotResolveLocalDNS(t *testing.T) {
	t.Parallel()

	cfg := &config.AgentConfig{
		LocalDNS: &config.AgentLocalDNSConfig{Enabled: true},
	}

	got, err := ResolveNSpawnConfig(cfg, NSpawnMachineKube1)
	require.NoError(t, err)
	require.Equal(t, "/var/lib/machines/kube1", got.MachineDir)
	require.Equal(t, "/etc/systemd/nspawn/kube1.nspawn", got.NSpawnConfigFile)
}

func TestResolveMachineUsesCurrentNVIDIAHostDiscovery(t *testing.T) {
	t.Parallel()

	t.Run("complete GPU discovery enables NVIDIA", func(t *testing.T) {
		gs, err := resolveMachine(
			discardLogger(), &config.AgentConfig{}, NSpawnMachineKube1, nil,
			func(string) (NvidiaHost, error) { return completeResolvedNVIDIA(), nil }, true,
		)
		require.NoError(t, err)
		require.True(t, gs.RootFS.Nvidia.Required)
		require.True(t, gs.NodeStart.Nvidia.Required)
		require.True(t, gs.NodeStart.Containerd.NvidiaRuntime.Enabled)
	})

	t.Run("empty discovery produces CPU state", func(t *testing.T) {
		gs, err := resolveMachine(
			discardLogger(), &config.AgentConfig{}, NSpawnMachineKube1, nil,
			func(string) (NvidiaHost, error) { return NvidiaHost{}, nil }, true,
		)
		require.NoError(t, err)
		require.False(t, gs.RootFS.Nvidia.Required)
		require.False(t, gs.NodeStart.Containerd.NvidiaRuntime.Enabled)
	})

	t.Run("incomplete GPU discovery fails", func(t *testing.T) {
		_, err := resolveMachine(
			discardLogger(), &config.AgentConfig{}, NSpawnMachineKube1, nil,
			func(string) (NvidiaHost, error) {
				return NvidiaHost{GPUDevicePaths: []string{"/dev/nvidia0"}}, nil
			}, true,
		)
		require.ErrorIs(t, err, ErrNVIDIAStateUnavailable)
	})

	t.Run("unusable GPUs prevent worker goal resolution", func(t *testing.T) {
		gs, err := resolveMachine(
			discardLogger(), &config.AgentConfig{}, NSpawnMachineKube1, nil,
			func(string) (NvidiaHost, error) {
				return NvidiaHost{}, fmt.Errorf("%w: nvidia-smi did not report valid NVIDIA GPU enumeration", ErrNVIDIAStateUnavailable)
			}, true,
		)
		require.ErrorIs(t, err, ErrNVIDIAStateUnavailable)
		require.Nil(t, gs)
	})
}

func TestResolveMachineNvidiaToolkit(t *testing.T) {
	t.Parallel()

	toolkit := &config.NvidiaToolkitConfig{CTKPath: "/opt/tk/nvidia-ctk", ContainerRuntimePath: "/opt/tk/nvidia-container-runtime"}
	resolve := func(t *testing.T, cfg *config.AgentConfig) *MachineGoalState {
		t.Helper()

		gs, err := resolveMachine(
			discardLogger(), cfg, NSpawnMachineKube1, nil,
			func(string) (NvidiaHost, error) { return completeResolvedNVIDIA(), nil }, true,
		)
		require.NoError(t, err)

		return gs
	}

	t.Run("mode none uses the configured paths", func(t *testing.T) {
		gs := resolve(t, &config.AgentConfig{Isolation: "none", NvidiaToolkit: toolkit})
		require.Equal(t, "/opt/tk/nvidia-ctk", gs.NodeStart.NvidiaToolkit.CTK())
		require.Equal(t, "/opt/tk/nvidia-container-runtime", gs.NodeStart.NvidiaToolkit.ContainerRuntime())
		require.Equal(t, "/opt/tk/nvidia-container-runtime", gs.NodeStart.Containerd.NvidiaRuntime.RuntimePath)
	})

	t.Run("no setting is the default for every mode", func(t *testing.T) {
		for _, mode := range []string{"", "nspawn", "none", "container"} {
			gs := resolve(t, &config.AgentConfig{Isolation: mode})
			require.Equal(t, NvidiaToolkit{}, gs.NodeStart.NvidiaToolkit, mode)
			require.Equal(t, NvidiaContainerRuntimePath, gs.NodeStart.Containerd.NvidiaRuntime.RuntimePath, mode)
		}
	})

	t.Run("the other modes ignore it", func(t *testing.T) {
		for _, mode := range []string{"", "nspawn", "container"} {
			gs := resolve(t, &config.AgentConfig{Isolation: mode, NvidiaToolkit: toolkit})
			require.Equal(t, NvidiaToolkit{}, gs.NodeStart.NvidiaToolkit, mode)
			require.Equal(t, NvidiaContainerRuntimePath, gs.NodeStart.Containerd.NvidiaRuntime.RuntimePath, mode)
		}
	})
}

func completeResolvedNVIDIA() NvidiaHost {
	return NvidiaHost{
		GPUDevicePaths: []string{"/dev/nvidia0"},
		LibMappings:    []NvidiaLibMapping{{HostPath: "/host/libcuda.so.1"}},
		DriverVersion:  "580.1",
	}
}

func TestResolveMachineForPreflightPreservesIncompleteNVIDIA(t *testing.T) {
	t.Parallel()

	gs, err := resolveMachine(
		discardLogger(), &config.AgentConfig{}, NSpawnMachineKube1, nil,
		func(string) (NvidiaHost, error) {
			return NvidiaHost{GPUDevicePaths: []string{"/dev/nvidia0"}}, nil
		}, false,
	)
	require.NoError(t, err)
	require.True(t, gs.RootFS.Nvidia.Required)
	require.Equal(t, []string{"/dev/nvidia0"}, gs.RootFS.Nvidia.GPUDevicePaths)
	require.True(t, gs.NodeStart.Nvidia.Required)
}

func TestResolveOCIImage_ConfigImageTakesPrecedence(t *testing.T) {
	// Even when env vars and GPU are present, configImage wins.
	t.Setenv("AGENT_OCI_IMAGE", "env-image:latest")
	t.Setenv("AGENT_DISABLE_OCI_IMAGE", "true")

	got := resolveOCIImage(discardLogger(), "config-image:v1", true, hostDistroUbuntu2404)
	assert.Equal(t, "config-image:v1", got)
}

func TestResolveOCIImage_DisableEnvVar(t *testing.T) {
	tests := []struct {
		name  string
		value string
		want  string
	}{
		{"true", "true", ""},
		{"1", "1", ""},
		{"TRUE", "TRUE", ""},
		// Falsy or unrecognized values should NOT disable; expect the default image.
		{"false", "false", DefaultOCIImage},
		{"0", "0", DefaultOCIImage},
		{"empty", "", DefaultOCIImage},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Setenv("AGENT_DISABLE_OCI_IMAGE", tt.value)
			t.Setenv("AGENT_OCI_IMAGE", "")

			got := resolveOCIImage(discardLogger(), "", false, hostDistroUbuntu2404)
			assert.Equal(t, tt.want, got)
		})
	}
}

func TestResolveOCIImage_DisableDoesNotOverrideConfig(t *testing.T) {
	t.Setenv("AGENT_DISABLE_OCI_IMAGE", "true")

	got := resolveOCIImage(discardLogger(), "config-image:v2", false, hostDistroUbuntu2404)
	assert.Equal(t, "config-image:v2", got)
}

func TestResolveOCIImage_EnvVarFallback(t *testing.T) {
	t.Setenv("AGENT_DISABLE_OCI_IMAGE", "")
	t.Setenv("AGENT_OCI_IMAGE", "env-image:v3")

	got := resolveOCIImage(discardLogger(), "", false, hostDistroUbuntu2404)
	assert.Equal(t, "env-image:v3", got)
}

func TestResolveOCIImage_EnvVarTrimmed(t *testing.T) {
	t.Setenv("AGENT_DISABLE_OCI_IMAGE", "")
	t.Setenv("AGENT_OCI_IMAGE", "  env-image:v4  ")

	got := resolveOCIImage(discardLogger(), "", false, hostDistroUbuntu2404)
	assert.Equal(t, "env-image:v4", got)
}

func TestResolveOCIImage_EnvVarWhitespaceOnly(t *testing.T) {
	t.Setenv("AGENT_DISABLE_OCI_IMAGE", "")
	t.Setenv("AGENT_OCI_IMAGE", "   ")

	got := resolveOCIImage(discardLogger(), "", false, hostDistroUbuntu2404)
	assert.Equal(t, DefaultOCIImage, got)
}

func TestResolveOCIImage_DefaultNoGPU(t *testing.T) {
	t.Setenv("AGENT_DISABLE_OCI_IMAGE", "")
	t.Setenv("AGENT_OCI_IMAGE", "")

	got := resolveOCIImage(discardLogger(), "", false, hostDistroUbuntu2404)
	assert.Equal(t, DefaultOCIImage, got)
}

func TestResolveOCIImage_DefaultWithGPU(t *testing.T) {
	t.Setenv("AGENT_DISABLE_OCI_IMAGE", "")
	t.Setenv("AGENT_OCI_IMAGE", "")

	got := resolveOCIImage(discardLogger(), "", true, hostDistroUbuntu2404)
	assert.Equal(t, DefaultNvidiaOCIImage, got)
}

func TestResolveOCIImage_Priority(t *testing.T) {
	// Verify the full priority chain: config > disable > env var > default.
	log := discardLogger()

	// 1. Config set - everything else ignored.
	t.Setenv("AGENT_OCI_IMAGE", "env")
	t.Setenv("AGENT_DISABLE_OCI_IMAGE", "1")

	assert.Equal(t, "config", resolveOCIImage(log, "config", true, hostDistroUbuntu2404))

	// 2. No config, disable set - returns empty despite env var being set.
	assert.Equal(t, "", resolveOCIImage(log, "", true, hostDistroUbuntu2404))

	// 3. No config, disable off, env var set.
	t.Setenv("AGENT_DISABLE_OCI_IMAGE", "0")

	assert.Equal(t, "env", resolveOCIImage(log, "", true, hostDistroUbuntu2404))

	// 4. No config, disable off, no env var - GPU default.
	t.Setenv("AGENT_OCI_IMAGE", "")

	assert.Equal(t, DefaultNvidiaOCIImage, resolveOCIImage(log, "", true, hostDistroUbuntu2404))
	assert.Equal(t, DefaultOCIImage, resolveOCIImage(log, "", false, hostDistroUbuntu2404))
}

func TestResolveOCIImage_DefaultForHostDistro(t *testing.T) {
	tests := []struct {
		name      string
		distro    string
		nvidiaGPU bool
		want      string
	}{
		{
			name:   "ubuntu 2404",
			distro: hostDistroUbuntu2404,
			want:   DefaultOCIImage,
		},
		{
			name:      "ubuntu 2404 nvidia",
			distro:    hostDistroUbuntu2404,
			nvidiaGPU: true,
			want:      DefaultNvidiaOCIImage,
		},
		{
			name:   "ubuntu 2604",
			distro: hostDistroUbuntu2604,
			want:   DefaultUbuntu2604OCIImage,
		},
		{
			name:      "ubuntu 2604 nvidia",
			distro:    hostDistroUbuntu2604,
			nvidiaGPU: true,
			want:      DefaultUbuntu2604NvidiaOCIImage,
		},
		{
			name:   "azure linux 3",
			distro: hostDistroAzureLinux3,
			want:   DefaultAzureLinux3OCIImage,
		},
		{
			name:      "azure linux 3 nvidia",
			distro:    hostDistroAzureLinux3,
			nvidiaGPU: true,
			want:      DefaultAzureLinux3NvidiaOCIImage,
		},
		{
			// Azure Container Linux runs the Azure Linux 3 kernel, and the rootfs
			// runs on the host kernel, so it shares the Azure Linux 3 rootfs.
			name:   "azure container linux",
			distro: hostDistroAzureContainerLinux,
			want:   DefaultAzureLinux3OCIImage,
		},
		{
			name:      "azure container linux nvidia",
			distro:    hostDistroAzureContainerLinux,
			nvidiaGPU: true,
			want:      DefaultAzureLinux3NvidiaOCIImage,
		},
		{
			name:   "unknown falls back to ubuntu 2404",
			distro: "",
			want:   DefaultOCIImage,
		},
		{
			name:      "unknown with nvidia falls back to ubuntu 2404 nvidia",
			distro:    "",
			nvidiaGPU: true,
			want:      DefaultNvidiaOCIImage,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Setenv("AGENT_DISABLE_OCI_IMAGE", "")
			t.Setenv("AGENT_OCI_IMAGE", "")

			got := resolveOCIImage(discardLogger(), "", tt.nvidiaGPU, tt.distro)
			assert.Equal(t, tt.want, got)
		})
	}
}

func TestHostMachineIDMountsBindTheMachineIDOnAzureContainerLinux(t *testing.T) {
	t.Parallel()

	assert.Equal(t, []config.AdditionalHostMount{{
		Source: "/etc/machine-id", Target: "/run/unbounded/host/machine-id", ReadOnly: true,
	}}, hostMachineIDMounts(true))
	assert.Empty(t, hostMachineIDMounts(false))
}

func TestHostDistroFromOSReleaseData(t *testing.T) {
	tests := []struct {
		name      string
		osRelease string
		want      string
	}{
		{
			name: "ubuntu 2404",
			osRelease: `ID=ubuntu
VERSION_ID="24.04"`,
			want: hostDistroUbuntu2404,
		},
		{
			name: "ubuntu 2604",
			osRelease: `ID=ubuntu
VERSION_ID="26.04"`,
			want: hostDistroUbuntu2604,
		},
		{
			name: "azure linux 3",
			osRelease: `ID="azurelinux"
VERSION_ID="3.0"`,
			want: hostDistroAzureLinux3,
		},
		{
			// Verbatim /etc/os-release from MicrosoftCBLMariner:azure-linux-3:
			// azure-linux-3-acl:latest. Note ID=azurelinux and a 3.x VERSION_ID,
			// which previously made this indistinguishable from Azure Linux 3.
			name: "azure container linux",
			osRelease: `NAME="Microsoft Azure Container Linux"
ID=azurelinux
ID_LIKE="flatcar"
VARIANT="Azure Container Linux"
VARIANT_ID=azurecontainerlinux
VERSION=3.0.20260809
VERSION_ID=3.0.20260809
BUILD_ID=1179296
SYSEXT_LEVEL=1.0
PRETTY_NAME="Microsoft Azure Container Linux 3.0.20260809"`,
			want: hostDistroAzureContainerLinux,
		},
		{
			name: "azure container linux detected by variant id alone",
			osRelease: `ID=azurelinux
VARIANT_ID=azurecontainerlinux
VERSION_ID=3.0.20260809`,
			want: hostDistroAzureContainerLinux,
		},
		{
			// Second signal, so an image that drops VARIANT_ID does not silently
			// regress into being treated as mutable Azure Linux 3.
			name: "azure container linux detected by flatcar id_like alone",
			osRelease: `ID=azurelinux
ID_LIKE="flatcar"
VERSION_ID=3.0.20260809`,
			want: hostDistroAzureContainerLinux,
		},
		{
			name: "azure container linux quoted variant id",
			osRelease: `ID="azurelinux"
VARIANT_ID="azurecontainerlinux"
VERSION_ID="3.0.20260809"`,
			want: hostDistroAzureContainerLinux,
		},
		{
			// A non-azurelinux flatcar derivative must not be claimed as ACL.
			name: "plain flatcar is not azure container linux",
			osRelease: `ID=flatcar
ID_LIKE="coreos"
VERSION_ID="4230.2.0"`,
		},
		{
			name: "fedora falls back to azure linux 3",
			osRelease: `ID=fedora
VERSION_ID="44"
ID_LIKE="rhel fedora"`,
			want: hostDistroAzureLinux3,
		},
		{
			name: "rhel-like falls back to azure linux 3",
			osRelease: `ID="my-enterprise-linux"
VERSION_ID="9"
ID_LIKE="rhel fedora"`,
			want: hostDistroAzureLinux3,
		},
		{
			name: "unknown distro",
			osRelease: `ID=debian
VERSION_ID="13"`,
		},
		{
			name: "malformed lines ignored",
			osRelease: `# comment
ID = ubuntu
ID=ubuntu
VERSION_ID=24.04`,
			want: hostDistroUbuntu2404,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := hostDistroFromOSReleaseData([]byte(tt.osRelease))
			assert.Equal(t, tt.want, got)
		})
	}
}

// TestResolveKubelet_EmptyAuthAllowed verifies that resolveKubelet does
// not reject a config with an empty Kubelet.Auth. In the metalman
// PXE/attestation flow the bootstrap token is fetched from the metalman
// attest server by a later phase, so the agent must accept an empty Auth
// at config-load/resolution time.
func TestResolveKubelet_EmptyAuthAllowed(t *testing.T) {
	cfg := &config.AgentConfig{
		Cluster: config.AgentClusterConfig{
			// base64("ca-bytes") so the decode step succeeds.
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
		},
	}

	k, err := resolveKubelet(cfg)
	assert.NoError(t, err)
	assert.Empty(t, k.BootstrapToken)
	assert.Nil(t, k.ExecCredential)
}

// TestResolveKubelet_BootstrapTokenAccepted verifies that a populated
// BootstrapToken passes resolution.
func TestResolveKubelet_BootstrapTokenAccepted(t *testing.T) {
	cfg := &config.AgentConfig{
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
			Auth: config.KubeletAuthInfo{
				BootstrapToken: "abc123.secret456",
			},
		},
	}

	k, err := resolveKubelet(cfg)
	assert.NoError(t, err)
	assert.Equal(t, "abc123.secret456", k.BootstrapToken)
}

// TestResolveKubelet_BothAuthMethodsRejected verifies that genuine
// misconfigurations (both auth methods set) are still caught.
func TestResolveKubelet_BothAuthMethodsRejected(t *testing.T) {
	cfg := &config.AgentConfig{
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
			Auth: config.KubeletAuthInfo{
				BootstrapToken: "abc123.secret456",
				ExecCredential: &clientcmdapi.ExecConfig{
					Command: "/usr/local/bin/auth-plugin",
				},
			},
		},
	}

	_, err := resolveKubelet(cfg)
	assert.ErrorContains(t, err, "mutually exclusive")
}

func TestResolveKubelet_NodeIP(t *testing.T) {
	cfg := &config.AgentConfig{
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
			NodeIP:    "10.0.0.15,fd00::15",
		},
	}

	k, err := resolveKubelet(cfg)
	assert.NoError(t, err)
	assert.Equal(t, "10.0.0.15,fd00::15", k.NodeIP)
}

func TestResolveKubelet_ConfigurationAndImageCredentialProvider(t *testing.T) {
	cfg := &config.AgentConfig{
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
			ConfigDir: "/etc/kubernetes/kubelet.conf.d",
			Configuration: map[string]any{
				"logging":              map[string]any{"verbosity": 4},
				"featureGates":         map[string]bool{"Example": true},
				"allowedUnsafeSysctls": []string{"net.ipv4.ip_local_port_range"},
			},
			ImageCredentialProvider: &config.ImageCredentialProvider{
				ConfigPath: "/etc/kubernetes/credential-provider.yaml",
				BinDir:     "/usr/local/lib/kubelet-credential-providers",
			},
		},
	}

	k, err := resolveKubelet(cfg)
	require.NoError(t, err)
	require.Equal(t, cfg.Kubelet.Configuration, k.Configuration)
	require.Equal(t, "/etc/kubernetes/kubelet.conf.d", k.ConfigDir)
	require.Equal(t, "/etc/kubernetes/credential-provider.yaml", k.ImageCredentialProvider.ConfigPath)
	require.Equal(t, "/usr/local/lib/kubelet-credential-providers", k.ImageCredentialProvider.BinDir)
}

func TestResolveKubelet_InvalidConfigurationRejected(t *testing.T) {
	cfg := &config.AgentConfig{
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer:     "https://api.example.com",
			Configuration: map[string]any{"clusterDNS": []any{"10.0.0.11"}},
		},
	}

	_, err := resolveKubelet(cfg)
	require.ErrorContains(t, err, "clusterDNS is not supported")
}

func TestResolveKubelet_InvalidImageCredentialProviderRejected(t *testing.T) {
	cfg := &config.AgentConfig{
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
			ImageCredentialProvider: &config.ImageCredentialProvider{
				ConfigPath: "relative.yaml",
				BinDir:     "/usr/bin",
			},
		},
	}

	_, err := resolveKubelet(cfg)
	require.ErrorContains(t, err, "ConfigPath")
}

func TestResolveKubelet_InvalidNodeIPRejected(t *testing.T) {
	cfg := &config.AgentConfig{
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
			NodeIP:    "not-an-ip",
		},
	}

	_, err := resolveKubelet(cfg)
	assert.ErrorContains(t, err, "invalid Kubelet.NodeIP")
}

func TestResolveMachine_UsesConfigNodeName(t *testing.T) {
	cfg := &config.AgentConfig{
		MachineName: "machine-1",
		NodeName:    "configured-node",
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
		},
	}

	got, err := ResolveMachine(discardLogger(), cfg, "kube1", nil)
	require.NoError(t, err)
	hostname, err := os.Hostname()
	require.NoError(t, err)

	assert.Equal(t, "configured-node", cfg.NodeName)
	assert.Equal(t, hostname, got.RootFS.Hostname)
	assert.Equal(t, "configured-node", got.NodeStart.NodeName)
	assert.Equal(t, "kube1", got.NodeStart.MachineName)
	assert.Equal(t, "machine-1", got.NodeStart.KubeMachineName)
}

func TestResolveMachine_GantryDisabled(t *testing.T) {
	cfg := &config.AgentConfig{
		MachineName: "machine-1",
		NodeName:    "configured-node",
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
		},
		Gantry: &config.GantryConfig{Disabled: true},
	}

	got, err := ResolveMachine(discardLogger(), cfg, "kube1", nil)
	require.NoError(t, err)

	assert.True(t, got.NodeStart.Gantry.Disabled)
}

func TestResolveGantry_StartupNoFallback(t *testing.T) {
	t.Parallel()

	// Default off: registries are ignored until StartupNoFallbackEnabled is true.
	off := ResolveGantry(&config.GantryConfig{
		StartupNoFallbackRegistries: []string{"myacr.azurecr.io"},
	})
	require.Empty(t, off.StartupNoFallbackRegistries)

	got := ResolveGantry(&config.GantryConfig{
		StartupNoFallbackEnabled:    true,
		StartupNoFallbackRegistries: []string{"MyACR.azurecr.io", "myacr.azurecr.io", "other.azurecr.io"},
	})
	require.False(t, got.Disabled)
	require.Equal(t, []string{"myacr.azurecr.io", "other.azurecr.io"}, got.StartupNoFallbackRegistries)
	require.Equal(t, config.DefaultGantryStartupNoFallbackTimeout, got.StartupNoFallbackTimeout)

	custom := ResolveGantry(&config.GantryConfig{
		StartupNoFallbackEnabled:    true,
		StartupNoFallbackRegistries: []string{"myacr.azurecr.io"},
		StartupNoFallbackTimeout:    "2m",
	})
	require.Equal(t, "2m0s", custom.StartupNoFallbackTimeout.String())

	disabled := ResolveGantry(&config.GantryConfig{
		Disabled:                    true,
		StartupNoFallbackEnabled:    true,
		StartupNoFallbackRegistries: []string{"myacr.azurecr.io"},
	})
	require.True(t, disabled.Disabled)
	require.Empty(t, disabled.StartupNoFallbackRegistries)
}

func TestResolveMachine_AdditionalHostDevices(t *testing.T) {
	cfg := &config.AgentConfig{
		MachineName:           "machine-1",
		NodeName:              "configured-node",
		AdditionalHostDevices: []string{"char-input", "/dev/uinput"},
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
		},
	}

	got, err := ResolveMachine(discardLogger(), cfg, "kube1", nil)
	require.NoError(t, err)

	require.Equal(t, []string{"char-input", "/dev/uinput"}, got.RootFS.HostDevices.Additional)
	require.Contains(t, got.RootFS.HostDevices.Paths(), "/dev/uinput")
	require.NotContains(t, got.RootFS.HostDevices.Paths(), "char-input")
	require.Equal(t, []string{"char-input"}, got.RootFS.HostDevices.DeviceGroupSpecifiers())
}

func TestResolveMachine_InvalidAdditionalHostDevice(t *testing.T) {
	cfg := &config.AgentConfig{
		MachineName:           "machine-1",
		NodeName:              "configured-node",
		AdditionalHostDevices: []string{"/etc/passwd"},
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
		},
	}

	_, err := ResolveMachine(discardLogger(), cfg, "kube1", nil)
	require.ErrorContains(t, err, "AdditionalHostDevices")
}

func TestResolveMachine_AdditionalHostMounts(t *testing.T) {
	cfg := &config.AgentConfig{
		MachineName: "machine-1",
		NodeName:    "configured-node",
		AdditionalHostMounts: []config.AdditionalHostMount{
			{Source: "/opt/config", ReadOnly: true},
			{Source: "/var/lib/data", Target: "/data"},
		},
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
		},
	}

	got, err := ResolveMachine(discardLogger(), cfg, "kube1", nil)
	require.NoError(t, err)

	require.Equal(t, []config.AdditionalHostMount{
		{Source: "/opt/config", Target: "/opt/config", ReadOnly: true},
		{Source: "/var/lib/data", Target: "/data"},
	}, got.RootFS.AdditionalHostMounts)
	require.Empty(t, cfg.AdditionalHostMounts[0].Target)
}

func TestResolveMachine_InvalidAdditionalHostMount(t *testing.T) {
	cfg := &config.AgentConfig{
		MachineName: "machine-1",
		NodeName:    "configured-node",
		AdditionalHostMounts: []config.AdditionalHostMount{{
			Source: "../config",
		}},
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
		},
	}

	_, err := ResolveMachine(discardLogger(), cfg, "kube1", nil)
	require.ErrorContains(t, err, "AdditionalHostMounts")
}

func TestResolveMachine_NSpawnLifecycle(t *testing.T) {
	lifecycle := &config.NSpawnLifecycleConfig{
		PreStartCommand:  "/usr/bin/systemctl start app-pre-start@%i.service",
		PostStartCommand: "/usr/bin/systemctl start app-post-start@%i.service",
	}
	cfg := &config.AgentConfig{
		MachineName:     "machine-1",
		NodeName:        "configured-node",
		NSpawnLifecycle: lifecycle,
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
		},
	}

	got, err := ResolveMachine(discardLogger(), cfg, "kube1", nil)
	require.NoError(t, err)
	require.Equal(t, lifecycle, got.RootFS.NSpawnLifecycle)
	require.NotSame(t, lifecycle, got.RootFS.NSpawnLifecycle)
	require.False(t, got.RootFS.UsesLifecycleHelper())

	cfg.NSpawnLifecycle = nil
	got, err = ResolveMachine(discardLogger(), cfg, "kube1", nil)
	require.NoError(t, err)
	require.True(t, got.RootFS.UsesLifecycleHelper())
}

func TestResolveMachine_InvalidNSpawnLifecycle(t *testing.T) {
	cfg := &config.AgentConfig{
		MachineName:     "machine-1",
		NodeName:        "configured-node",
		NSpawnLifecycle: &config.NSpawnLifecycleConfig{PreStartCommand: "/usr/bin/true"},
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
		},
	}

	_, err := ResolveMachine(discardLogger(), cfg, "kube1", nil)
	require.ErrorContains(t, err, "NSpawnLifecycle.PostStartCommand")
}

// TestHostDistroIsImageManaged pins which hosts are treated as delivering their
// OS content as an image. On such a host the agent validates that required
// tools are present instead of trying to install them, so a host wrongly
// classified here would either attempt package installation into a read-only
// /usr or refuse to remediate a host that could have been remediated.
func TestHostDistroIsImageManaged(t *testing.T) {
	t.Parallel()

	assert.True(t, HostDistroIsImageManaged(hostDistroAzureContainerLinux))

	for _, distro := range []string{
		hostDistroAzureLinux3,
		hostDistroUbuntu2404,
		hostDistroUbuntu2604,
		"",
	} {
		assert.False(t, HostDistroIsImageManaged(distro), "distro %q", distro)
	}
}
