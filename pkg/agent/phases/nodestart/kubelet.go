// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package nodestart

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"log/slog"
	"maps"
	"os"
	"path/filepath"
	"sort"
	"strings"

	"k8s.io/client-go/tools/clientcmd"
	clientcmdapi "k8s.io/client-go/tools/clientcmd/api"
	"sigs.k8s.io/yaml"

	"github.com/Azure/unbounded/pkg/agent/goalstates"
	"github.com/Azure/unbounded/pkg/agent/phases"
)

type configureKubelet struct {
	goalState *goalstates.NodeStart

	// hostUnit, when set, names the host-native kubelet unit. The service unit
	// itself is then left to the backend and the drop-ins are written beside
	// that unit instead of beside the nspawn machine's kubelet.service.
	hostUnit string

	changeTracker
}

// ConfigureKubelet returns a task that writes the kubelet configuration into the machine rootfs.
// It runs before the nspawn machine is started, so all paths are relative to
// the machine directory on the host filesystem.
//
// The agent reaches this work through StartNode, which builds the task directly
// so it can tell whether the configuration it wrote differed. This entry point
// remains for callers outside the agent that compose phases themselves.
func ConfigureKubelet(goalState *goalstates.NodeStart) phases.Task {
	return &configureKubelet{goalState: goalState}
}

func (c *configureKubelet) Name() string { return "configure-kubelet" }

func (c *configureKubelet) Do(_ context.Context) error {
	if err := c.ensureRuntimeFolders(); err != nil {
		return fmt.Errorf("ensure runtime folders: %w", err)
	}

	if err := c.ensureKubeletCACert(); err != nil {
		return fmt.Errorf("ensure kubelet CA cert: %w", err)
	}

	if err := c.ensureKubeletConfiguration(); err != nil {
		return fmt.Errorf("ensure kubelet configuration: %w", err)
	}

	if c.hostUnit == "" {
		if err := c.ensureKubeletServiceUnit(); err != nil {
			return fmt.Errorf("ensure kubelet service unit: %w", err)
		}
	}

	if err := c.ensureKubeletDropIns(); err != nil {
		return fmt.Errorf("ensure kubelet drop-ins: %w", err)
	}

	return nil
}

// ensureRuntimeFolders creates directories that must exist inside the machine
// rootfs before the kubelet starts, but that are not implicitly created by
// writing a file. For example, the static-pod manifests directory must be
// present even when no static pods have been configured yet.
func (c *configureKubelet) ensureRuntimeFolders() error {
	dir := c.goalState.Root().Path(goalstates.KubeletStaticPodManifestsDir)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return fmt.Errorf("create %s: %w", dir, err)
	}

	return nil
}

// ConfigureKubeletTracked returns the task ConfigureKubelet runs with change
// tracking, for a node stack in its own root that restarts the kubelet only
// when this changed.
func ConfigureKubeletTracked(goalState *goalstates.NodeStart) HostConfigTask {
	return &configureKubelet{goalState: goalState}
}

// ConfigureKubeletOnHost returns a task that writes the kubelet configuration,
// CA, kubeconfig and the environment drop-ins for the host-native unit named
// unit. The unit file itself belongs to the backend.
func ConfigureKubeletOnHost(goalState *goalstates.NodeStart, unit string) HostConfigTask {
	return &configureKubelet{goalState: goalState, hostUnit: unit}
}

// dropInDir is where the kubelet unit's drop-ins live.
func (c *configureKubelet) dropInDir() string {
	if c.hostUnit == "" {
		return goalstates.KubeletServiceDropInDir
	}

	return filepath.Join(goalstates.SystemdSystemDir, c.hostUnit+".d")
}

type startKubelet struct {
	log       *slog.Logger
	goalState *goalstates.NodeStart
}

// StartKubelet returns a task that enables and starts the kubelet systemd service inside
// the running nspawn machine.
func StartKubelet(log *slog.Logger, goalState *goalstates.NodeStart) phases.Task {
	return &startKubelet{log: log, goalState: goalState}
}

func (s *startKubelet) Name() string { return "start-kubelet" }

func (s *startKubelet) Do(ctx context.Context) error {
	if _, err := s.goalState.Exec(ctx, s.log, "systemctl", "enable", "--now", goalstates.SystemdUnitKubelet); err != nil {
		return fmt.Errorf("systemctl enable --now %s in %s: %w",
			goalstates.SystemdUnitKubelet, s.goalState.MachineName, err)
	}

	return nil
}

// ensureKubeletCACert writes the API server CA certificate into the machine
// rootfs PKI directory.
func (c *configureKubelet) ensureKubeletCACert() error {
	dest := c.goalState.Root().Path(goalstates.KubeletAPIServerCACertPath)

	return c.write(dest, c.goalState.Kubelet.CACertData, 0o644)
}

// ensureKubeletConfiguration writes a KubeletConfiguration assembled from the
// agent baseline and the user-provided overlay. Agent-owned connectivity and
// authentication fields are applied after the overlay.
func (c *configureKubelet) ensureKubeletConfiguration() error {
	spec := c.goalState.Kubelet
	configuration := defaultKubeletConfiguration()
	maps.Copy(configuration, spec.Configuration)

	configuration["apiVersion"] = "kubelet.config.k8s.io/v1beta1"
	configuration["kind"] = "KubeletConfiguration"
	configuration["clusterDNS"] = []string{spec.ClusterDNS}
	configuration["rotateCertificates"] = len(spec.KubeconfigData) == 0

	configuration["containerRuntimeEndpoint"] = "unix:///run/containerd/containerd.sock"
	if spec.ResolvConf != "" {
		configuration["resolvConf"] = spec.ResolvConf
	}

	authentication := ensureConfigurationMap(configuration, "authentication")
	x509 := ensureConfigurationMap(authentication, "x509")
	x509["clientCAFile"] = goalstates.KubeletAPIServerCACertPath

	authorization := ensureConfigurationMap(configuration, "authorization")
	authorization["mode"] = "Webhook"

	data, err := yaml.Marshal(configuration)
	if err != nil {
		return fmt.Errorf("marshal KubeletConfiguration: %w", err)
	}

	dest := c.goalState.Root().Path(goalstates.KubeletConfigurationPath)

	return c.write(dest, data, 0o644)
}

func defaultKubeletConfiguration() map[string]any {
	return map[string]any{
		"address": "0.0.0.0",
		"authentication": map[string]any{
			"anonymous": map[string]any{"enabled": false},
			"webhook":   map[string]any{"enabled": true},
		},
		"authorization": map[string]any{
			"mode": "Webhook",
		},
		"cgroupDriver":                   "systemd",
		"cgroupsPerQOS":                  true,
		"clusterDomain":                  "cluster.local",
		"enableServer":                   true,
		"enforceNodeAllocatable":         []string{"pods"},
		"eventRecordQPS":                 0,
		"nodeStatusReportFrequency":      "5m",
		"nodeStatusUpdateFrequency":      "10s",
		"podPidsLimit":                   -1,
		"protectKernelDefaults":          true,
		"readOnlyPort":                   0,
		"resolvConf":                     "/etc/resolv.conf",
		"rotateCertificates":             true,
		"runtimeRequestTimeout":          "15m",
		"staticPodPath":                  goalstates.KubeletStaticPodManifestsDir,
		"streamingConnectionIdleTimeout": "4h",
		"tlsCipherSuites": []string{
			"TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
			"TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
			"TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305",
			"TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
			"TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305",
			"TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
			"TLS_RSA_WITH_AES_256_GCM_SHA384",
			"TLS_RSA_WITH_AES_128_GCM_SHA256",
		},
		"volumePluginDir": "/etc/kubernetes/volumeplugins",
	}
}

func ensureConfigurationMap(parent map[string]any, key string) map[string]any {
	value, ok := parent[key].(map[string]any)
	if !ok {
		value = map[string]any{}
	} else {
		value = maps.Clone(value)
	}

	parent[key] = value

	return value
}

// ensureKubeletServiceUnit renders and writes the kubelet systemd unit file
// into the machine rootfs.
func (c *configureKubelet) ensureKubeletServiceUnit() error {
	spec := c.goalState.Kubelet

	buf := &bytes.Buffer{}
	if err := assetsTemplate.ExecuteTemplate(buf, "kubelet.service", map[string]any{
		"KubeletBinPath":           spec.KubeletBinPath,
		"KubeletConfigurationPath": goalstates.KubeletConfigurationPath,
	}); err != nil {
		return err
	}

	dest := c.goalState.Root().Path(filepath.Join(goalstates.SystemdSystemDir, goalstates.SystemdUnitKubelet))

	return c.write(dest, buf.Bytes(), 0o644)
}

// RenderNodeConfigDropIn renders the 20-node-config.conf drop-in from the
// template and returns the rendered bytes. It is the single source of truth
// for the drop-in content, used by both the nodestart phase (at provisioning)
// and the registry-auth reconciler (at steady-state toggle). The caller is
// responsible for writing the bytes to the correct path through the node-stack
// root and for tracking whether the content changed.
func RenderNodeConfigDropIn(spec *goalstates.Kubelet, nodeName, nodeIP string) ([]byte, error) {
	buf := &bytes.Buffer{}

	err := assetsTemplate.ExecuteTemplate(buf, "20-node-config.conf", map[string]any{
		"NodeName":                nodeName,
		"NodeIP":                  nodeIP,
		"NodeLabels":              formatNodeLabels(spec.NodeLabels),
		"RegisterWithTaints":      formatRegisterWithTaints(spec.RegisterWithTaints),
		"ImageCredentialProvider": spec.ImageCredentialProvider,
	})
	if err != nil {
		return nil, fmt.Errorf("render 20-node-config.conf: %w", err)
	}

	return buf.Bytes(), nil
}

// ensureKubeletDropIns renders and writes all kubelet systemd drop-in files
// into the machine rootfs.
func (c *configureKubelet) ensureKubeletDropIns() error {
	spec := c.goalState.Kubelet
	if err := c.ensureKubeconfig(); err != nil {
		return err
	}

	// Format node labels as a comma-separated "key=value" string, sorted for
	// deterministic output.
	nodeLabels := formatNodeLabels(spec.NodeLabels)

	// Format taints as a comma-separated "key=value:effect" string, sorted
	// for deterministic output.
	registerWithTaints := formatRegisterWithTaints(spec.RegisterWithTaints)

	dropIns := []struct {
		name string
		data any
	}{
		{
			name: "10-kubeconfig.conf",
			data: map[string]any{
				"KubeconfigPath":          goalstates.KubeletKubeconfigPath,
				"BootstrapKubeconfigPath": goalstates.KubeletBootstrapKubeconfigPath,
				"UseDirectKubeconfig":     len(spec.KubeconfigData) > 0 || spec.ExecCredential != nil,
			},
		},
		{
			name: "20-node-config.conf",
			data: map[string]any{
				"NodeName":                c.goalState.NodeName,
				"NodeIP":                  spec.NodeIP,
				"ConfigDir":               spec.ConfigDir,
				"NodeLabels":              nodeLabels,
				"RegisterWithTaints":      registerWithTaints,
				"ImageCredentialProvider": spec.ImageCredentialProvider,
			},
		},
		{
			name: "50-env-file.conf",
			data: nil,
		},
	}

	for _, d := range dropIns {
		buf := &bytes.Buffer{}
		if err := assetsTemplate.ExecuteTemplate(buf, d.name, d.data); err != nil {
			return fmt.Errorf("render %s: %w", d.name, err)
		}

		dest := c.goalState.Root().Path(filepath.Join(c.dropInDir(), d.name))
		if err := c.write(dest, buf.Bytes(), 0o644); err != nil {
			return fmt.Errorf("write %s: %w", dest, err)
		}
	}

	return nil
}

// ensureKubeconfig writes the appropriate kubeconfig into the machine rootfs
// based on the configured authentication method.
func (c *configureKubelet) ensureKubeconfig() error {
	spec := c.goalState.Kubelet
	switch {
	case len(spec.KubeconfigData) > 0:
		dest := c.goalState.Root().Path(goalstates.KubeletKubeconfigPath)
		if err := c.write(dest, spec.KubeconfigData, 0o600); err != nil {
			return err
		}

		return os.Chmod(dest, 0o600)
	case spec.ExecCredential != nil:
		return c.ensureExecKubeconfig()
	case spec.BootstrapToken != "":
		if err := c.ensureBootstrapKubeconfig(); err != nil {
			return err
		}

		dropInPath := c.goalState.Root().Path(filepath.Join(c.dropInDir(), "10-kubeconfig.conf"))

		previousDropIn, err := os.ReadFile(dropInPath)
		if err != nil && !errors.Is(err, os.ErrNotExist) {
			return fmt.Errorf("read previous kubelet authentication mode: %w", err)
		}

		if bytes.Contains(previousDropIn, []byte("KUBELET_KUBECONFIG_ARGS=--kubeconfig=")) {
			dest := c.goalState.Root().Path(goalstates.KubeletKubeconfigPath)
			if err := os.Remove(dest); err != nil && !errors.Is(err, os.ErrNotExist) {
				return fmt.Errorf("remove direct kubelet kubeconfig: %w", err)
			}

			c.changed = true
		}

		return nil
	default:
		return fmt.Errorf("no kubelet auth method configured")
	}
}

// buildKubeconfig creates a kubeconfig with the given auth info and the
// cluster CA and server from the kubelet goal state.
func (c *configureKubelet) buildKubeconfig(authInfo *clientcmdapi.AuthInfo) clientcmdapi.Config {
	spec := c.goalState.Kubelet

	return clientcmdapi.Config{
		Clusters: map[string]*clientcmdapi.Cluster{
			"cluster": {
				CertificateAuthority: goalstates.KubeletAPIServerCACertPath,
				Server:               spec.APIServer,
			},
		},
		AuthInfos: map[string]*clientcmdapi.AuthInfo{
			"kubelet": authInfo,
		},
		Contexts: map[string]*clientcmdapi.Context{
			"default": {
				Cluster:  "cluster",
				AuthInfo: "kubelet",
			},
		},
		CurrentContext: "default",
	}
}

// ensureBootstrapKubeconfig writes a bootstrap kubeconfig that uses a bearer
// token for TLS bootstrapping.
func (c *configureKubelet) ensureBootstrapKubeconfig() error {
	cfg := c.buildKubeconfig(&clientcmdapi.AuthInfo{
		Token: c.goalState.Kubelet.BootstrapToken,
	})

	data, err := clientcmd.Write(cfg)
	if err != nil {
		return fmt.Errorf("serialize bootstrap kubeconfig: %w", err)
	}

	dest := c.goalState.Root().Path(goalstates.KubeletBootstrapKubeconfigPath)

	return c.write(dest, data, 0o600)
}

// ensureExecKubeconfig writes a kubeconfig that uses an exec credential
// plugin for authentication.
func (c *configureKubelet) ensureExecKubeconfig() error {
	cfg := c.buildKubeconfig(&clientcmdapi.AuthInfo{
		Exec: c.goalState.Kubelet.ExecCredential,
	})

	data, err := clientcmd.Write(cfg)
	if err != nil {
		return fmt.Errorf("serialize exec kubeconfig: %w", err)
	}
	// Exec credential plugins provide renewable tokens, so write directly
	// to the kubelet kubeconfig path (no TLS bootstrap needed).
	dest := c.goalState.Root().Path(goalstates.KubeletKubeconfigPath)

	return c.write(dest, data, 0o600)
}

// formatNodeLabels formats a map of node labels as a sorted, comma-separated
// "key=value" string suitable for the kubelet --node-labels flag.
func formatNodeLabels(labels map[string]string) string {
	if len(labels) == 0 {
		return ""
	}

	keys := make([]string, 0, len(labels))
	for k := range labels {
		keys = append(keys, k)
	}

	sort.Strings(keys)

	pairs := make([]string, 0, len(keys))
	for _, k := range keys {
		pairs = append(pairs, k+"="+labels[k])
	}

	return strings.Join(pairs, ",")
}

// formatRegisterWithTaints formats a slice of taints as a sorted,
// comma-separated string suitable for the kubelet --register-with-taints flag.
// Each entry is expected to already be in "key=value:effect" format.
func formatRegisterWithTaints(taints []string) string {
	if len(taints) == 0 {
		return ""
	}

	sorted := make([]string, len(taints))
	copy(sorted, taints)
	sort.Strings(sorted)

	return strings.Join(sorted, ",")
}
