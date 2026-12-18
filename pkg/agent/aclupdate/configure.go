// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package aclupdate configures trident-acl-agent on an Azure Container Linux
// host to watch the Kubernetes Node of its active nspawn worker.
package aclupdate

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"time"

	"k8s.io/apimachinery/pkg/util/validation"
	"k8s.io/client-go/tools/clientcmd"
	clientcmdapi "k8s.io/client-go/tools/clientcmd/api"

	"github.com/Azure/unbounded/internal/executil"
	"github.com/Azure/unbounded/internal/fsutil"
	"github.com/Azure/unbounded/pkg/agent/goalstates"
)

const (
	// VersionKey identifies the installed image build in the host's os-release.
	VersionKey = "IMAGE_VERSION"
	// StageTimeout and FinalizeTimeout bound the agent's Trident calls. The
	// orchestrator must allow for these when waiting for a status.
	StageTimeout    = 20 * time.Minute
	FinalizeTimeout = 10 * time.Minute

	// unit performs Azure Container Linux's A/B updates.
	unit          = "trident-acl-agent.service"
	managedHeader = "# Managed by the host agent for annotation-driven ACL updates."
	// dropInName sorts after the drop-ins ACL images ship, such as
	// override.conf, which sets the same variables. systemd applies a
	// unit's drop-ins from every directory in filename order, and the last
	// setting of a variable wins.
	dropInName = "zz-unbounded-centerpivot.conf"
	// configDir holds the kubeconfig written for trident-acl-agent, and the
	// marker that the host agent enabled it.
	configDir = "/etc/unbounded/trident-acl-agent"
	// kubeletPKIDir holds kubelet's client certificate and key after TLS
	// bootstrap, inside the node's root. The certificate's subject is
	// system:node:<Node name>.
	kubeletPKIDir = "/var/lib/kubelet/pki"
	// kubeletClientCertPath is a symlink kubelet's certificate store writes
	// with an absolute target in kubeletPKIDir, and moves when it rotates the
	// certificate.
	kubeletClientCertPath = kubeletPKIDir + "/kubelet-client-current.pem"
)

// tridentACLAgentHost is trident-acl-agent's configuration on an Azure
// Container Linux host: a systemd drop-in and the kubeconfig it names.
type tridentACLAgentHost struct {
	log   *slog.Logger
	isACL func() bool
	// dir holds the kubeconfig, and the marker that the agent enabled the
	// unit; dropIn is the drop-in's path.
	dir    string
	dropIn string
	// systemctl runs systemctl and returns its output.
	systemctl func(ctx context.Context, args ...string) (string, error)
}

func realTridentACLAgentHost(log *slog.Logger) tridentACLAgentHost {
	return tridentACLAgentHost{
		log:    log,
		isACL:  goalstates.HostIsAzureContainerLinux,
		dir:    configDir,
		dropIn: filepath.Join(goalstates.SystemdSystemDir, unit+".d", dropInName),
		systemctl: func(ctx context.Context, args ...string) (string, error) {
			return executil.OutputCmd(ctx, log, "systemctl", args...)
		},
	}
}

func (h tridentACLAgentHost) kubeconfig() string { return filepath.Join(h.dir, "kubeconfig") }

func (h tridentACLAgentHost) enabledMarker() string {
	return filepath.Join(h.dir, "enabled-by-unbounded")
}

// Matching files alone don't mean the running service picked up the new
// worker or prefix. Configuration and removal share a marker: after a failure
// the next pass applies the current goal, even if it changed in the meantime.
func (h tridentACLAgentHost) pending() string { return filepath.Join(h.dir, "reload-pending") }

// Config selects whether the worker participates and which Node annotation
// prefix its orchestrator uses for requests and statuses.
type Config struct {
	Enabled          bool
	AnnotationPrefix string
	// ConfigDir is a dedicated, absolute directory for the agent's kubeconfig
	// and service markers. DropInName is a basename in the unit's drop-in
	// directory. Leave either empty for its default. Keep them stable from
	// first reconciliation through reset, including when disabling updates.
	ConfigDir  string
	DropInName string
}

var (
	safeDir    = regexp.MustCompile(`^/[A-Za-z0-9_./-]+$`)
	safeDropIn = regexp.MustCompile(`^[A-Za-z0-9_-][A-Za-z0-9_.-]*\.conf$`)
)

func (h tridentACLAgentHost) withPaths(cfg Config) (tridentACLAgentHost, error) {
	if dir := cfg.ConfigDir; dir != "" {
		if !safeDir.MatchString(dir) || filepath.Clean(dir) != dir {
			return h, fmt.Errorf("invalid Trident configuration directory %q", dir)
		}

		h.dir = dir
	}

	if name := cfg.DropInName; name != "" {
		if !safeDropIn.MatchString(name) {
			return h, fmt.Errorf("invalid Trident drop-in name %q", name)
		}

		h.dropIn = filepath.Join(filepath.Dir(h.dropIn), name)
	}

	return h, nil
}

// An existing drop-in must identify our kubeconfig. For a custom location
// refuse to take over an existing kubeconfig unless a previous pass left
// the matching drop-in or a pending write for this exact location.
func (h tridentACLAgentHost) checkPaths() error {
	for _, path := range []string{h.dir, h.kubeconfig(), h.dropIn, h.enabledMarker(), h.pending()} {
		info, err := os.Lstat(path)
		if errors.Is(err, os.ErrNotExist) {
			continue
		}

		if err != nil {
			return err
		}

		if (path == h.dir && !info.IsDir()) || (path != h.dir && !info.Mode().IsRegular()) {
			return fmt.Errorf("unexpected file type at %s", path)
		}
	}

	pending, err := os.ReadFile(h.pending())
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}

	if err == nil && string(pending) != h.dropIn && (len(pending) != 0 || !h.defaultPaths()) {
		return fmt.Errorf("another Trident drop-in has pending changes in %s", h.dir)
	}

	reloading := err == nil

	data, err := os.ReadFile(h.dropIn)
	if errors.Is(err, os.ErrNotExist) {
		// A previous release could stop after writing the default kubeconfig
		// but before writing its drop-in or a pending marker.
		if !reloading && !h.defaultPaths() {
			for _, path := range []string{h.kubeconfig(), h.enabledMarker()} {
				if _, err := os.Stat(path); !errors.Is(err, os.ErrNotExist) {
					return fmt.Errorf("refusing to adopt existing file %s", path)
				}
			}
		}

		return nil
	}

	if err != nil {
		return err
	}

	if (!strings.Contains(string(data), managedHeader+"\n") && !strings.HasPrefix(string(data), "# Written by the Unbounded agent: centerpivot ")) ||
		!strings.Contains(string(data), "\nEnvironment=TRIDENT_ACL_AGENT_KUBERNETES_KUBECONFIG="+h.kubeconfig()+"\n") {
		return fmt.Errorf("refusing to replace unrelated Trident drop-in %s", h.dropIn)
	}

	return nil
}

func (h tridentACLAgentHost) defaultPaths() bool {
	return h.dir == configDir && filepath.Base(h.dropIn) == dropInName
}

// Reconcile configures the installed agent with the active worker's kubelet
// identity. Disabling updates or leaving TLS bootstrap removes our configuration.
// Callers serialize this with worker changes and Remove.
func Reconcile(ctx context.Context, log *slog.Logger, gs *goalstates.NodeStart, cfg Config) error {
	return realTridentACLAgentHost(log).reconcile(ctx, gs, cfg)
}

func (h tridentACLAgentHost) reconcile(ctx context.Context, gs *goalstates.NodeStart, cfg Config) error {
	if !h.isACL() {
		return nil
	}

	h, err := h.withPaths(cfg)
	if err != nil {
		return err
	}

	if err := h.checkPaths(); err != nil {
		return err
	}

	if !cfg.Enabled {
		return h.remove(ctx)
	}

	if problems := validation.IsDNS1123Subdomain(cfg.AnnotationPrefix); len(problems) > 0 {
		return fmt.Errorf("invalid Trident annotation prefix: %s", strings.Join(problems, "; "))
	}

	// Only TLS bootstrap leaves kubelet a client certificate the agent can use.
	kubelet := gs.Kubelet
	if kubelet.BootstrapToken == "" || len(kubelet.KubeconfigData) > 0 || kubelet.ExecCredential != nil {
		h.log.Warn("Not configuring trident-acl-agent: kubelet must join with a bootstrap token")

		return h.remove(ctx)
	}

	return h.configure(ctx, gs, cfg.AnnotationPrefix)
}

// configure writes the drop-in and kubeconfig, and enables the agent. It
// restarts the agent only when they changed, as when the node moves to another
// slot.
func (h tridentACLAgentHost) configure(ctx context.Context, gs *goalstates.NodeStart, prefix string) error {
	if out, err := h.systemctl(ctx, "list-unit-files", "--no-legend", unit); err != nil || !strings.Contains(out, unit) {
		h.log.Warn("trident-acl-agent isn't installed", "unit", unit)

		return nil
	}

	// Record whether the agent turns the unit on, so removing the
	// configuration turns it off only then.
	if err := os.MkdirAll(h.dir, 0o700); err != nil {
		return fmt.Errorf("create %s: %w", h.dir, err)
	}

	if _, err := os.Stat(h.enabledMarker()); errors.Is(err, os.ErrNotExist) {
		if state, _ := h.systemctl(ctx, "is-enabled", unit); strings.TrimSpace(state) != "enabled" { //nolint:errcheck // is-enabled exits non-zero for a disabled unit.
			if err := os.WriteFile(h.enabledMarker(), nil, 0o600); err != nil {
				return fmt.Errorf("record that the agent enabled trident-acl-agent: %w", err)
			}
		}
	}

	kubeconfig, err := clientcmd.Write(clientcmdapi.Config{
		Clusters: map[string]*clientcmdapi.Cluster{
			"cluster": {Server: gs.Kubelet.APIServer, CertificateAuthorityData: gs.Kubelet.CACertData},
		},
		AuthInfos: map[string]*clientcmdapi.AuthInfo{
			"kubelet": {ClientCertificate: kubeletClientCertPath, ClientKey: kubeletClientCertPath},
		},
		Contexts:       map[string]*clientcmdapi.Context{"default": {Cluster: "cluster", AuthInfo: "kubelet"}},
		CurrentContext: "default",
	})
	if err != nil {
		return fmt.Errorf("serialize trident-acl-agent kubeconfig: %w", err)
	}

	dropIn := strings.Join([]string{
		managedHeader,
		"[Service]",
		"Environment=TRIDENT_ACL_AGENT_ORCHESTRATION_MODE=annotations",
		"Environment=TRIDENT_ACL_AGENT_KUBERNETES_ANNOTATION_PREFIX=" + prefix,
		"Environment=TRIDENT_ACL_AGENT_KUBERNETES_KUBECONFIG=" + h.kubeconfig(),
		"Environment=TRIDENT_ACL_AGENT_KUBERNETES_NODE_NAME_SOURCE=kubelet-cert",
		"Environment=TRIDENT_ACL_AGENT_KUBERNETES_KUBELET_CERT_PATH=" + kubeletClientCertPath,
		"Environment=TRIDENT_ACL_AGENT_CURRENT_VERSION_KEY=" + VersionKey,
		// Without a version, the agent would report 0.0.0, which Nebraska
		// always offers an update to.
		"Environment=TRIDENT_ACL_AGENT_CURRENT_VERSION_FALLBACK=error",
		"Environment=TRIDENT_ACL_AGENT_ORCHESTRATION_STAGE_TIMEOUT=" + minutes(StageTimeout),
		"Environment=TRIDENT_ACL_AGENT_ORCHESTRATION_FINALIZE_TIMEOUT=" + minutes(FinalizeTimeout),
		// Where a load balancer in front of Nebraska offers an affinity
		// cookie, the agent's progress, finalize, and completion requests go
		// to the server its own update check reached. Where none does, the
		// agent sends no cookie, as with it off.
		"Environment=TRIDENT_ACL_AGENT_ORCHESTRATION_COOKIE_ENABLED=true",
		// kubelet's certificate is a symlink to an absolute path in the
		// machine, so the agent sees the machine's directory where kubelet
		// does, and follows the link as kubelet rotates the certificate.
		"BindReadOnlyPaths=" + gs.Root().Path(kubeletPKIDir) + ":" + kubeletPKIDir,
		"",
	}, "\n")

	current, err := os.ReadFile(h.kubeconfig())
	sameKubeconfig := err == nil && bytes.Equal(current, kubeconfig)

	current, err = os.ReadFile(h.dropIn)

	sameDropIn := err == nil && bytes.Equal(serviceSettings(current), serviceSettings([]byte(dropIn)))
	if _, err := os.Stat(h.pending()); errors.Is(err, os.ErrNotExist) && sameKubeconfig && sameDropIn {
		return h.run(ctx, "enable", "--now", unit)
	}

	if err := fsutil.WriteFileAtomic(h.pending(), []byte(h.dropIn), 0o600); err != nil {
		return fmt.Errorf("record pending Trident reload: %w", err)
	}

	if !sameKubeconfig {
		if err := fsutil.WriteFileAtomic(h.kubeconfig(), kubeconfig, 0o600); err != nil {
			return fmt.Errorf("write trident-acl-agent kubeconfig: %w", err)
		}
	}

	if !sameDropIn {
		if err := fsutil.WriteFileAtomic(h.dropIn, []byte(dropIn), 0o644); err != nil {
			return fmt.Errorf("write trident-acl-agent drop-in: %w", err)
		}
	}

	for _, args := range [][]string{{"daemon-reload"}, {"enable", unit}, {"restart", unit}} {
		if err := h.run(ctx, args...); err != nil {
			return err
		}
	}

	h.log.Info("Configured trident-acl-agent", "annotationPrefix", prefix, "kubeletPKI", gs.Root().Path(kubeletPKIDir))

	return os.Remove(h.pending())
}

// remove undoes configure, if it ran. It turns the agent off if the Unbounded
// agent turned it on, and otherwise restarts it without the configuration.
func (h tridentACLAgentHost) remove(ctx context.Context) error {
	if _, err := os.Stat(h.dropIn); errors.Is(err, os.ErrNotExist) {
		if _, err := os.Stat(h.pending()); errors.Is(err, os.ErrNotExist) {
			if _, err := os.Stat(h.kubeconfig()); !h.defaultPaths() || errors.Is(err, os.ErrNotExist) {
				return nil
			}

			if err := fsutil.WriteFileAtomic(h.pending(), []byte(h.dropIn), 0o600); err != nil {
				return err
			}
		}
	} else if err != nil {
		return err
	} else if err := fsutil.WriteFileAtomic(h.pending(), []byte(h.dropIn), 0o600); err != nil {
		return err
	}

	_, err := os.Stat(h.enabledMarker())
	enabledByAgent := err == nil

	for _, path := range []string{h.dropIn, h.kubeconfig()} {
		if err := os.Remove(path); err != nil && !errors.Is(err, os.ErrNotExist) {
			return fmt.Errorf("remove %s: %w", path, err)
		}
	}

	next := []string{"try-restart", unit}
	if enabledByAgent {
		next = []string{"disable", "--now", unit}
	}

	for _, args := range [][]string{{"daemon-reload"}, next} {
		if err := h.run(ctx, args...); err != nil {
			return err
		}
	}

	if enabledByAgent {
		if err := os.Remove(h.enabledMarker()); err != nil {
			return err
		}
	}

	h.log.Info("Removed trident-acl-agent's configuration", "disabled", enabledByAgent)

	return os.Remove(h.pending())
}

// minutes writes a whole number of minutes as the agent's humantime
// durations read them, such as 20m.
func minutes(d time.Duration) string {
	return strconv.Itoa(int(d/time.Minute)) + "m"
}

// serviceSettings ignores the generated comment header so an upgrade that
// changes only the header does not restart a running update.
func serviceSettings(data []byte) []byte {
	for len(data) > 0 && data[0] == '#' {
		_, data, _ = bytes.Cut(data, []byte("\n"))
	}

	return data
}

func (h tridentACLAgentHost) run(ctx context.Context, args ...string) error {
	if _, err := h.systemctl(ctx, args...); err != nil {
		return fmt.Errorf("systemctl %s: %w", strings.Join(args, " "), err)
	}

	return nil
}

// Remove undoes Reconcile at the default locations.
func Remove(ctx context.Context, log *slog.Logger) error {
	return Config{}.Remove(ctx, log)
}

// Remove undoes Reconcile at the configured locations on host reset. It
// disables the service only if Reconcile enabled it.
func (cfg Config) Remove(ctx context.Context, log *slog.Logger) error {
	h, err := realTridentACLAgentHost(log).withPaths(cfg)
	if err != nil {
		return err
	}

	if err := h.checkPaths(); err != nil {
		return err
	}

	return h.remove(ctx)
}
