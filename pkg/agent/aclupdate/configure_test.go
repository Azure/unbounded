// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package aclupdate

import (
	"context"
	"errors"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"k8s.io/client-go/tools/clientcmd"

	"github.com/Azure/unbounded/pkg/agent/goalstates"
)

// fakeSystemctl records calls, and answers list-unit-files and is-enabled.
type fakeSystemctl struct {
	installed, enabled bool
	calls              []string
	fail               string
}

func (f *fakeSystemctl) run(_ context.Context, args ...string) (string, error) {
	f.calls = append(f.calls, strings.Join(args, " "))
	if args[0] == f.fail {
		return "", errors.New("systemd unavailable")
	}

	switch args[0] {
	case "list-unit-files":
		if f.installed {
			return unit + " disabled enabled\n", nil
		}

		return "", errors.New("exit status 1")
	case "is-enabled":
		if f.enabled {
			return "enabled\n", nil
		}

		return "disabled\n", errors.New("exit status 1")
	default:
		return "", nil
	}
}

// managedNode is a worker whose kubelet joins with a bootstrap token.
func managedNode(slot string) *goalstates.NodeStart {
	return &goalstates.NodeStart{
		MachineName: slot,
		MachineDir:  "/var/lib/machines/" + slot,
		Kubelet: goalstates.Kubelet{
			APIServer:      "https://api.example.com:6443",
			CACertData:     []byte("-----BEGIN CERTIFICATE-----\n"),
			BootstrapToken: "abcdef.0123456789abcdef",
		},
	}
}

// aclHost returns a configure task for gs on a fake ACL host under a
// temporary directory.
func aclHost(t *testing.T, systemctl *fakeSystemctl) (func(*goalstates.NodeStart) error, tridentACLAgentHost) {
	t.Helper()

	root := t.TempDir()
	host := tridentACLAgentHost{
		log:       slog.New(slog.DiscardHandler),
		isACL:     func() bool { return true },
		dir:       filepath.Join(root, "etc/unbounded/trident-acl-agent"),
		dropIn:    filepath.Join(root, "etc/systemd/system/trident-acl-agent.service.d", dropInName),
		systemctl: systemctl.run,
	}

	configure := func(gs *goalstates.NodeStart) error {
		return host.reconcile(t.Context(), gs, Config{Enabled: true, AnnotationPrefix: "updates.example.com"})
	}

	return configure, host
}

func TestConfigureTridentACLAgent(t *testing.T) {
	t.Parallel()

	systemctl := &fakeSystemctl{installed: true}
	configure, host := aclHost(t, systemctl)

	require.NoError(t, configure(managedNode("kube1")))

	cert := "/var/lib/kubelet/pki/kubelet-client-current.pem"

	dropIn, err := os.ReadFile(host.dropIn)
	require.NoError(t, err)

	for _, line := range []string{
		"Environment=TRIDENT_ACL_AGENT_ORCHESTRATION_MODE=annotations",
		"Environment=TRIDENT_ACL_AGENT_KUBERNETES_ANNOTATION_PREFIX=updates.example.com",
		"Environment=TRIDENT_ACL_AGENT_KUBERNETES_KUBECONFIG=" + host.kubeconfig(),
		"Environment=TRIDENT_ACL_AGENT_KUBERNETES_NODE_NAME_SOURCE=kubelet-cert",
		"Environment=TRIDENT_ACL_AGENT_KUBERNETES_KUBELET_CERT_PATH=" + cert,
		"Environment=TRIDENT_ACL_AGENT_CURRENT_VERSION_KEY=IMAGE_VERSION",
		"Environment=TRIDENT_ACL_AGENT_CURRENT_VERSION_FALLBACK=error",
		"Environment=TRIDENT_ACL_AGENT_ORCHESTRATION_STAGE_TIMEOUT=20m",
		"Environment=TRIDENT_ACL_AGENT_ORCHESTRATION_FINALIZE_TIMEOUT=10m",
		"Environment=TRIDENT_ACL_AGENT_ORCHESTRATION_COOKIE_ENABLED=true",
		// kubelet's certificate is an absolute symlink inside the machine.
		"BindReadOnlyPaths=/var/lib/machines/kube1/var/lib/kubelet/pki:/var/lib/kubelet/pki",
	} {
		assert.Contains(t, string(dropIn), line+"\n")
	}

	kubeconfig, err := clientcmd.LoadFromFile(host.kubeconfig())
	require.NoError(t, err)

	cluster, user := kubeconfig.Clusters[kubeconfig.Contexts[kubeconfig.CurrentContext].Cluster], kubeconfig.AuthInfos[kubeconfig.Contexts[kubeconfig.CurrentContext].AuthInfo]
	assert.Equal(t, "https://api.example.com:6443", cluster.Server)
	assert.Equal(t, []byte("-----BEGIN CERTIFICATE-----\n"), cluster.CertificateAuthorityData)
	assert.Equal(t, cert, user.ClientCertificate, "kubelet's own credentials, from the machine's directory the drop-in binds")
	assert.Equal(t, cert, user.ClientKey)

	info, err := os.Stat(host.kubeconfig())
	require.NoError(t, err)
	assert.Equal(t, os.FileMode(0o600), info.Mode().Perm())

	assert.Equal(t, []string{
		"list-unit-files --no-legend trident-acl-agent.service",
		"is-enabled trident-acl-agent.service",
		"daemon-reload",
		"enable trident-acl-agent.service",
		"restart trident-acl-agent.service",
	}, systemctl.calls)

	// Starting again changes nothing, so nothing restarts.
	systemctl.calls = nil

	require.NoError(t, configure(managedNode("kube1")))
	assert.Equal(t, []string{
		"list-unit-files --no-legend trident-acl-agent.service",
		"enable --now trident-acl-agent.service",
	}, systemctl.calls)

	// A new slot moves kubelet's certificate, so the agent restarts once.
	systemctl.calls = nil

	require.NoError(t, configure(managedNode("kube2")))
	assert.Contains(t, systemctl.calls, "restart trident-acl-agent.service")

	dropIn, err = os.ReadFile(host.dropIn)
	require.NoError(t, err)
	assert.Contains(t, string(dropIn), "BindReadOnlyPaths=/var/lib/machines/kube2/var/lib/kubelet/pki:/var/lib/kubelet/pki\n")
}

func TestTheDropInOverridesTheImages(t *testing.T) {
	t.Parallel()

	// systemd applies a unit's drop-ins from every directory in filename
	// order, and the last setting of a variable wins.
	dropIn := filepath.Base(realTridentACLAgentHost(slog.New(slog.DiscardHandler)).dropIn)

	for _, image := range []string{
		// ACL images set the service defaults here, including the
		// kubeconfig, annotation prefix, and version key. systemctl edit
		// writes this name too.
		"override.conf",
		// Numbered drop-ins, as systemd's packages and images name them.
		"10-timeout-abort.conf", "50-defaults.conf", "99-image.conf",
	} {
		assert.Greater(t, dropIn, image, "the image's %s would override the host agent's settings", image)
	}
}

func TestConfigureTridentACLAgentLeavesOtherNodesAlone(t *testing.T) {
	t.Parallel()

	directKubeconfig := managedNode("kube1")
	directKubeconfig.Kubelet.BootstrapToken = ""
	directKubeconfig.Kubelet.KubeconfigData = []byte("apiVersion: v1\n")

	for name, tt := range map[string]struct {
		gs        *goalstates.NodeStart
		installed bool
		notACL    bool
		disabled  bool
	}{
		"not Azure Container Linux":         {gs: managedNode("kube1"), installed: true, notACL: true},
		"not managed":                       {gs: managedNode("kube1"), installed: true, disabled: true},
		"a kubelet without TLS bootstrap":   {gs: directKubeconfig, installed: true},
		"trident-acl-agent isn't installed": {gs: managedNode("kube1")},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			systemctl := &fakeSystemctl{installed: tt.installed}
			_, host := aclHost(t, systemctl)
			host.isACL = func() bool { return !tt.notACL }
			cfg := Config{Enabled: !tt.disabled, AnnotationPrefix: "updates.example.com"}

			require.NoError(t, host.reconcile(t.Context(), tt.gs, cfg))
			assert.NoFileExists(t, host.dropIn)
			assert.NoFileExists(t, host.kubeconfig())
			assert.NotContains(t, systemctl.calls, "daemon-reload")
		})
	}
}

func TestUnmanagingANodeUndoesTheConfiguration(t *testing.T) {
	t.Parallel()

	for name, tt := range map[string]struct {
		enabledByImage bool
		want           string
	}{
		"the agent turned it on, so it turns it off":  {want: "disable --now trident-acl-agent.service"},
		"the image turned it on, so it keeps running": {enabledByImage: true, want: "try-restart trident-acl-agent.service"},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			systemctl := &fakeSystemctl{installed: true, enabled: tt.enabledByImage}
			configure, host := aclHost(t, systemctl)
			require.NoError(t, configure(managedNode("kube1")))

			unmanaged := managedNode("kube1")

			systemctl.calls = nil

			require.NoError(t, host.reconcile(t.Context(), unmanaged, Config{}))

			assert.NoFileExists(t, host.dropIn)
			assert.NoFileExists(t, host.kubeconfig())
			assert.NoFileExists(t, host.enabledMarker())
			assert.Equal(t, []string{"daemon-reload", tt.want}, systemctl.calls)

			systemctl.calls = nil

			require.NoError(t, host.reconcile(t.Context(), unmanaged, Config{}))
			assert.Empty(t, systemctl.calls, "nothing left to undo")
		})
	}
}

func TestCustomPaths(t *testing.T) {
	t.Parallel()

	systemctl := &fakeSystemctl{installed: true}
	_, host := aclHost(t, systemctl)
	cfg := Config{Enabled: true, AnnotationPrefix: "updates.example.com", ConfigDir: filepath.Join(t.TempDir(), "worker"), DropInName: "zz-worker.conf"}
	custom, err := host.withPaths(cfg)
	require.NoError(t, err)
	require.NoError(t, host.reconcile(t.Context(), managedNode("kube1"), cfg))

	data, err := os.ReadFile(custom.dropIn)
	require.NoError(t, err)
	assert.Contains(t, string(data), "KUBERNETES_KUBECONFIG="+filepath.Join(cfg.ConfigDir, "kubeconfig"))
	assert.FileExists(t, custom.kubeconfig())
	assert.NoFileExists(t, host.dropIn)
	assert.NoDirExists(t, host.dir)

	cfg.Enabled = false
	require.NoError(t, host.reconcile(t.Context(), managedNode("kube1"), cfg))
	assert.NoFileExists(t, custom.kubeconfig())
	assert.NoFileExists(t, custom.dropIn)

	require.NoError(t, os.WriteFile(custom.dropIn, []byte("[Service]\n"), 0o644))

	systemctl.calls = nil

	for _, enabled := range []bool{true, false} {
		cfg.Enabled = enabled
		require.ErrorContains(t, host.reconcile(t.Context(), managedNode("kube1"), cfg), "unrelated")
	}

	assert.Empty(t, systemctl.calls)
	assert.FileExists(t, custom.dropIn)
}

func TestUnsafePaths(t *testing.T) {
	t.Parallel()

	for _, cfg := range []Config{{ConfigDir: "relative"}, {ConfigDir: "/"}, {ConfigDir: "/etc/../var"}, {ConfigDir: "/etc/%n"}, {ConfigDir: "/etc/d\nExecStart="}, {DropInName: "../escape.conf"}, {DropInName: ".conf"}, {DropInName: "not-a-conf"}} {
		_, err := (tridentACLAgentHost{}).withPaths(cfg)
		require.Error(t, err, "%+v", cfg)
	}
}

func TestInvalidPrefixLeavesRunningAgentAlone(t *testing.T) {
	t.Parallel()

	systemctl := &fakeSystemctl{installed: true}
	configure, host := aclHost(t, systemctl)
	require.NoError(t, configure(managedNode("kube1")))

	before, err := os.ReadFile(host.dropIn)
	require.NoError(t, err)

	systemctl.calls = nil

	for _, prefix := range []string{"", "a/b", "invalid\nvalue", "updates..example.com"} {
		err = host.reconcile(t.Context(), managedNode("kube2"), Config{Enabled: true, AnnotationPrefix: prefix})
		require.Error(t, err)
	}

	after, err := os.ReadFile(host.dropIn)
	require.NoError(t, err)
	assert.Equal(t, before, after)
	assert.Empty(t, systemctl.calls)
}

func TestRetryAfterSystemdFailure(t *testing.T) {
	t.Parallel()

	systemctl := &fakeSystemctl{installed: true}
	configure, host := aclHost(t, systemctl)
	worker := managedNode("kube1")
	require.NoError(t, configure(worker))

	// A comment change on upgrade must not interrupt an update.
	settings, err := os.ReadFile(host.dropIn)
	require.NoError(t, err)
	require.NoError(t, os.WriteFile(host.dropIn, append([]byte("# Old header\n"), settings...), 0o644))

	systemctl.calls = nil

	require.NoError(t, configure(worker))
	assert.NotContains(t, systemctl.calls, "restart "+unit)

	// Files on disk already match after a failed reload. The running agent
	// is still watching the old prefix until the retry restarts it.
	cfg := Config{Enabled: true, AnnotationPrefix: "next.example.com"}
	systemctl.fail = "daemon-reload"

	require.ErrorContains(t, host.reconcile(t.Context(), worker, cfg), "systemd unavailable")

	systemctl.calls, systemctl.fail = nil, ""

	require.NoError(t, host.reconcile(t.Context(), worker, cfg))
	assert.Contains(t, systemctl.calls, "restart "+unit)
	assert.NoFileExists(t, host.pending())

	systemctl.fail = "disable"

	require.ErrorContains(t, host.remove(t.Context()), "systemd unavailable")

	systemctl.calls, systemctl.fail = nil, ""

	require.NoError(t, host.remove(t.Context()))
	assert.Equal(t, []string{"daemon-reload", "disable --now " + unit}, systemctl.calls)
	assert.NoFileExists(t, host.pending())
	assert.NoFileExists(t, host.enabledMarker())
}
