// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package config defines the intermediate representation (IR) for agent
// configuration. These types are the shared contract between the agent
// library and its consumers.
//
// Consumers should define their own public-facing configuration
// representation and translate to/from these IR types. For example, AKS
// Flex Node maintains its own JSON config schema and maps it to these
// structs before calling agent library functions.
//
// TODO: the versioning and stability guarantees for this package are not
// yet finalized and will be revisited in a future iteration.
package config

import (
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"net"
	"net/url"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode"

	"k8s.io/apimachinery/pkg/util/validation"
	"k8s.io/client-go/tools/clientcmd"
	clientcmdapi "k8s.io/client-go/tools/clientcmd/api"

	"github.com/Azure/unbounded/pkg/agent/isolation"
)

// AgentConfig is the core configuration needed to bootstrap a Kubernetes
// node. It contains only the cloud-agnostic fields required by the shared
// agent library. Platform-specific extensions (e.g. attestation, cloud
// provider identity) should be defined in the consuming application.
type AgentConfig struct {
	MachineName string `json:"MachineName"`
	// NodeName is the Kubernetes Node name used by kubelet and host-side
	// daemon watches. During goal-state resolution this field is backfilled
	// once. Resolution prefers an explicitly configured value, then a valid
	// host hostname, then MachineName. Explicit and resolved values must be
	// valid Kubernetes DNS subdomains.
	NodeName string               `json:"NodeName,omitempty"`
	Cluster  AgentClusterConfig   `json:"Cluster"`
	Kubelet  AgentKubeletConfig   `json:"Kubelet"`
	CRI      CRIConfig            `json:"CRI"`
	CNI      CNIConfig            `json:"CNI"`
	Gantry   *GantryConfig        `json:"Gantry,omitempty"`
	LocalDNS *AgentLocalDNSConfig `json:"LocalDNS,omitempty"`

	// OCIImage is an OCI registry reference, local OCI layout, or HTTPS URL
	// to a tarred OCI image layout used to bootstrap the machine rootfs. HTTPS
	// archives must contain exactly one tagged image reference, which the agent
	// selects automatically. HTTPS URLs may contain signed query parameters.
	// When empty the agent uses the built-in default image.
	OCIImage string `json:"OCIImage,omitempty"`

	// RegistryMirror is the registry endpoint (host or host:port, optionally with
	// an http:// prefix) that every OCI image and OCI artifact pull is redirected
	// to. The mirror must expose the standard distribution API for the same
	// repository path, so github.com/org/image:v1 is pulled from
	// <mirror>/github.com/org/image:v1. Empty leaves pulls unchanged.
	RegistryMirror string `json:"RegistryMirror,omitempty"`

	// Isolation selects where the node stack runs: nspawn, none or container.
	// Empty means nspawn, which is also what every config written before this
	// field existed means. Only the modes this agent can operate are accepted,
	// and container only with Experimental.ContainerIsolation.
	Isolation string `json:"Isolation,omitempty"`

	// Experimental opts the host in to experimental agent features. Nil
	// enables none of them.
	Experimental *ExperimentalConfig `json:"Experimental,omitempty"`

	// NvidiaToolkit overrides where the NVIDIA Container Toolkit tools are on
	// the host. It applies to Isolation none only, the one mode that runs them
	// from the host; nspawn uses the copies in the rootfs image. Nil means the
	// default paths.
	NvidiaToolkit *NvidiaToolkitConfig `json:"NvidiaToolkit,omitempty"`

	// AdditionalHostDevices lists extra host device nodes under /dev or systemd
	// device group specifiers that should be exposed to the nspawn machine in
	// addition to automatically discovered devices.
	AdditionalHostDevices []string `json:"AdditionalHostDevices,omitempty"`

	// AdditionalHostMounts lists extra host paths that should be bind-mounted
	// into the nspawn machine. ReadOnly should be used unless write access is
	// required.
	AdditionalHostMounts []AdditionalHostMount `json:"AdditionalHostMounts,omitempty"`

	// NSpawnLifecycle supplies the commands the machine's systemd hooks run
	// before and after it starts, in place of the lifecycle helper, which the
	// agent then does not install on the host. Nil runs the helper.
	NSpawnLifecycle *NSpawnLifecycleConfig `json:"NSpawnLifecycle,omitempty"`

	// OfflineArtifacts points to a complete offline binary artifact source.
	// When set, it takes precedence over download overrides. Source is rendered
	// as a strict Go template using the cluster Kubernetes version, then
	// resolved as an absolute filesystem path, file:// URL, HTTPS archive, or
	// oci:// artifact reference. HTTPS URLs may contain signed query parameters.
	OfflineArtifacts *AgentOfflineArtifacts `json:"OfflineArtifacts,omitempty"`

	// ProvisioningFormat explicitly records the installation's first-boot format.
	// Empty remains unobserved for legacy installations; it is not inferred from
	// the host distribution. The daemon reports explicit values in Machine status.
	ProvisioningFormat string `json:"ProvisioningFormat,omitempty"`
}

const (
	ProvisioningFormatCloudInit = "cloud-init"
	ProvisioningFormatIgnition  = "ignition"
)

// ValidateProvisioningFormat accepts an explicit format or a legacy omission.
func ValidateProvisioningFormat(format string) error {
	switch strings.TrimSpace(format) {
	case "", ProvisioningFormatCloudInit, ProvisioningFormatIgnition:
		return nil
	default:
		return fmt.Errorf("ProvisioningFormat must be %q or %q", ProvisioningFormatCloudInit, ProvisioningFormatIgnition)
	}
}

// NSpawnLifecycleConfig supplies the nspawn lifecycle hooks' commands, for an
// application that runs the agent's nspawn-lifecycle phases another way than
// through the lifecycle helper, such as in a container. Each is a single systemd
// command, as in ExecStart=, starting with the command's absolute path, in a
// unit instance named after the machine, so %i expands to the machine's name.
// Each must run its phase for that machine with the host's view of the
// filesystem, and fail if the phase fails, as nspawn-lifecycle does.
type NSpawnLifecycleConfig struct {
	// PreStartCommand runs the pre-start phase, which regenerates the
	// machine's host-side config before it starts.
	PreStartCommand string `json:"PreStartCommand"`
	// PostStartCommand runs the post-start phase once the machine has started.
	PostStartCommand string `json:"PostStartCommand"`
}

// DeepCopy returns a copy of the lifecycle hook commands.
func (l *NSpawnLifecycleConfig) DeepCopy() *NSpawnLifecycleConfig {
	if l == nil {
		return nil
	}

	out := *l

	return &out
}

// ValidateNSpawnLifecycle checks that configured lifecycle hook commands are
// present and safe to render into systemd units. Nil is valid.
func ValidateNSpawnLifecycle(lifecycle *NSpawnLifecycleConfig) error {
	if lifecycle == nil {
		return nil
	}

	var errs []error

	for _, hook := range []struct{ name, command string }{
		{"PreStartCommand", lifecycle.PreStartCommand},
		{"PostStartCommand", lifecycle.PostStartCommand},
	} {
		switch {
		case strings.TrimSpace(hook.command) == "":
			errs = append(errs, fmt.Errorf("NSpawnLifecycle.%s is required", hook.name))
		case strings.IndexFunc(hook.command, unicode.IsControl) >= 0:
			errs = append(errs, fmt.Errorf("NSpawnLifecycle.%s must not contain control characters", hook.name))
		case !strings.HasPrefix(hook.command, "/"):
			// This also rules out systemd's prefixes, such as "-", which ignores the
			// command's failure.
			errs = append(errs, fmt.Errorf("NSpawnLifecycle.%s must start with the command's absolute path", hook.name))
		case slices.Contains(strings.Fields(hook.command), ";"):
			// systemd starts another command, which may have a prefix, after a lone ";".
			errs = append(errs, fmt.Errorf("NSpawnLifecycle.%s must be a single command, without a lone \";\"", hook.name))
		case strings.HasSuffix(strings.TrimRightFunc(hook.command, unicode.IsSpace), `\`):
			errs = append(errs, fmt.Errorf("NSpawnLifecycle.%s must not end in a backslash, which joins the unit's next line to it", hook.name))
		}
	}

	return errors.Join(errs...)
}

// AgentOfflineArtifacts configures a complete offline source for binaries the
// agent installs into the nspawn rootfs.
type AgentOfflineArtifacts struct {
	Source string `json:"Source,omitempty"`
}

// DefaultGantryStartupNoFallbackTimeout is how long upstream registry fallback
// stays disabled on a new node while waiting for the local Gantry mirror to
// serve pulls.
const DefaultGantryStartupNoFallbackTimeout = 5 * time.Minute

// GantryConfig holds optional Gantry integration settings.
type GantryConfig struct {
	// Disabled skips writing the default containerd hosts.toml that points at
	// Gantry. This is a breakglass setting for environments that need to own
	// containerd registry routing independently.
	Disabled bool `json:"Disabled,omitempty"`

	// StartupNoFallbackEnabled turns on per-registry startup fallback control
	// for StartupNoFallbackRegistries. Off by default.
	StartupNoFallbackEnabled bool `json:"StartupNoFallbackEnabled,omitempty"`

	// StartupNoFallbackRegistries lists registry hostnames (for example
	// myacr.azurecr.io) whose upstream fallback is disabled in containerd until
	// the local Gantry mirror serves pulls or StartupNoFallbackTimeout elapses.
	// Only takes effect when StartupNoFallbackEnabled is true. Do not include
	// the registry hosting Gantry's own image or CNI images.
	StartupNoFallbackRegistries []string `json:"StartupNoFallbackRegistries,omitempty"`

	// StartupNoFallbackTimeout bounds how long upstream fallback stays disabled
	// on a new node while waiting for Gantry to serve. Accepts a positive Go
	// duration string (for example "5m"). Empty defaults to
	// DefaultGantryStartupNoFallbackTimeout.
	StartupNoFallbackTimeout string `json:"StartupNoFallbackTimeout,omitempty"`
}

// DeepCopy returns a copy of GantryConfig.
func (g *GantryConfig) DeepCopy() *GantryConfig {
	if g == nil {
		return nil
	}

	out := *g
	out.StartupNoFallbackRegistries = slices.Clone(g.StartupNoFallbackRegistries)

	return &out
}

// Validate checks GantryConfig settings.
func (g *GantryConfig) Validate() error {
	if g == nil {
		return nil
	}

	var errs []error

	if g.Disabled && (g.StartupNoFallbackEnabled || len(g.StartupNoFallbackRegistries) > 0) {
		errs = append(errs, fmt.Errorf("Gantry.StartupNoFallback* cannot be set when Gantry.Disabled is true"))
	}

	if g.StartupNoFallbackEnabled && len(g.StartupNoFallbackRegistries) == 0 {
		errs = append(errs, fmt.Errorf("Gantry.StartupNoFallbackEnabled requires at least one entry in Gantry.StartupNoFallbackRegistries"))
	}

	for _, raw := range g.StartupNoFallbackRegistries {
		if err := validateRegistryHost(raw); err != nil {
			errs = append(errs, fmt.Errorf("Gantry.StartupNoFallbackRegistries %q: %w", raw, err))
		}
	}

	if timeout := strings.TrimSpace(g.StartupNoFallbackTimeout); timeout != "" {
		d, err := time.ParseDuration(timeout)
		if err != nil {
			errs = append(errs, fmt.Errorf("Gantry.StartupNoFallbackTimeout %q: %w", g.StartupNoFallbackTimeout, err))
		} else if d <= 0 {
			errs = append(errs, fmt.Errorf("Gantry.StartupNoFallbackTimeout must be positive"))
		}
	}

	return errors.Join(errs...)
}

func validateRegistryHost(raw string) error {
	host := strings.TrimSpace(raw)
	if host == "" {
		return fmt.Errorf("registry host must not be empty")
	}

	if host != raw {
		return fmt.Errorf("registry host must not have leading or trailing whitespace")
	}

	if strings.Contains(host, "://") || strings.ContainsAny(host, "/\\?# ") || host == "." || host == ".." || host == "_default" {
		return fmt.Errorf("must be a bare registry hostname (with optional :port), not a URL or path")
	}

	hostname := host
	if strings.Contains(host, ":") {
		h, portStr, err := net.SplitHostPort(host)
		if err != nil {
			return fmt.Errorf("invalid host:port: %w", err)
		}

		port, err := strconv.Atoi(portStr)
		if err != nil || port < 1 || port > 65535 {
			return fmt.Errorf("invalid port %q", portStr)
		}

		hostname = h
	}

	if net.ParseIP(hostname) != nil {
		return nil
	}

	if msgs := validation.IsDNS1123Subdomain(strings.ToLower(hostname)); len(msgs) > 0 {
		return fmt.Errorf("invalid hostname %q: %s", hostname, strings.Join(msgs, "; "))
	}

	return nil
}

// AdditionalHostMount configures a host path bind mount for the nspawn
// machine. Target defaults to Source when omitted.
//
// Mounting a directory that holds device nodes does not by itself make the
// nodes usable: the cgroup device controller must also allow them. DeviceAllow
// lists the device paths or systemd device group specifiers (for example
// char-infiniband_verbs) granted rwm to the machine, so that device nodes
// created in the mounted directory after the machine starts are usable
// without regenerating configuration.
type AdditionalHostMount struct {
	Source      string   `json:"Source"`
	Target      string   `json:"Target,omitempty"`
	ReadOnly    bool     `json:"ReadOnly,omitempty"`
	DeviceAllow []string `json:"DeviceAllow,omitempty"`
}

// DeepCopy returns a copy of AgentOfflineArtifacts.
func (a *AgentOfflineArtifacts) DeepCopy() *AgentOfflineArtifacts {
	if a == nil {
		return nil
	}

	out := *a

	return &out
}

// OfflineArtifactsConfigured reports whether an offline artifact source is configured.
func (a *AgentConfig) OfflineArtifactsConfigured() bool {
	return a != nil && a.OfflineArtifacts != nil && strings.TrimSpace(a.OfflineArtifacts.Source) != ""
}

// MirrorReference rewrites an OCI image reference or an oci:// artifact source
// to pull through RegistryMirror. It returns the reference unchanged when no
// mirror is configured or when the reference is not an OCI reference.
func (c *AgentConfig) MirrorReference(ref string) string {
	if ref == "" || c == nil {
		return ref
	}

	mirror := normalizeRegistryMirror(c.RegistryMirror)
	if mirror == "" {
		return ref
	}

	if strings.HasPrefix(ref, "oci://") {
		return "oci://" + mirror + "/" + encodeMirrorHost(strings.TrimPrefix(ref, "oci://"))
	}

	// A reference that already names a scheme, such as an https archive or an
	// oci-layout directory, is not a registry pull and is left alone.
	if strings.Contains(ref, "://") {
		return ref
	}

	return mirror + "/" + encodeMirrorHost(ref)
}

// encodeMirrorHost makes the registry host of ref safe to use as the leading
// path segment under the mirror. A host with a port contains a colon, which an
// OCI repository path cannot, so the colon becomes an underscore. Metalman
// reverses this when it looks the reference up in its cache.
func encodeMirrorHost(ref string) string {
	host, rest, found := strings.Cut(ref, "/")
	if !found || !strings.Contains(host, ":") {
		return ref
	}

	return strings.ReplaceAll(host, ":", "_") + "/" + rest
}

// normalizeRegistryMirror strips an optional scheme prefix and trailing slashes
// from a configured registry mirror.
func normalizeRegistryMirror(mirror string) string {
	mirror = strings.TrimPrefix(mirror, "http://")
	mirror = strings.TrimPrefix(mirror, "https://")

	return strings.TrimRight(mirror, "/")
}

// BackfillNodeName resolves and stores the Kubernetes Node name once. An
// explicit NodeName wins when set. Otherwise, a valid host hostname wins, then
// MachineName is used as the final fallback.
func (a *AgentConfig) BackfillNodeName() error {
	if nodeName := strings.TrimSpace(a.NodeName); nodeName != "" {
		if isValidNodeName(nodeName) {
			a.NodeName = nodeName
			return nil
		}

		return fmt.Errorf("node name override %q is not a valid Kubernetes node name", nodeName)
	}

	hostname, hostnameErr := os.Hostname()

	hostNodeName := ""
	if hostnameErr == nil {
		hostNodeName = strings.TrimSpace(hostname)
		if isValidNodeName(hostNodeName) {
			a.NodeName = hostNodeName
			return nil
		}

		hostnameErr = fmt.Errorf("hostname %q is not a valiad Kubenetes node name", hostNodeName)
	}

	nodeName := strings.TrimSpace(a.MachineName)
	if isValidNodeName(nodeName) {
		a.NodeName = nodeName
		return nil
	}

	machineNameErr := fmt.Errorf("machine name %q is not a valid Kubernetse node name", a.MachineName)

	return errors.Join(hostnameErr, machineNameErr)
}

func isValidNodeName(name string) bool {
	if name == "" {
		return false
	}

	return len(validation.IsDNS1123Subdomain(name)) == 0
}

// DeepCopy returns a copy of AgentConfig with mutable nested values cloned.
func (a *AgentConfig) DeepCopy() *AgentConfig {
	if a == nil {
		return nil
	}

	out := *a
	if a.Kubelet.Labels != nil {
		out.Kubelet.Labels = make(map[string]string, len(a.Kubelet.Labels))
		maps.Copy(out.Kubelet.Labels, a.Kubelet.Labels)
	}

	out.Kubelet.RegisterWithTaints = slices.Clone(a.Kubelet.RegisterWithTaints)
	out.Kubelet.Configuration = deepCopyKubeletConfiguration(a.Kubelet.Configuration)
	out.Kubelet.ImageCredentialProvider = a.Kubelet.ImageCredentialProvider.DeepCopy()
	out.Kubelet.KubeconfigData = slices.Clone(a.Kubelet.KubeconfigData)
	out.AdditionalHostDevices = slices.Clone(a.AdditionalHostDevices)

	out.AdditionalHostMounts = slices.Clone(a.AdditionalHostMounts)
	for i := range out.AdditionalHostMounts {
		out.AdditionalHostMounts[i].DeviceAllow = slices.Clone(out.AdditionalHostMounts[i].DeviceAllow)
	}

	if a.Gantry != nil {
		out.Gantry = a.Gantry.DeepCopy()
	}

	out.NSpawnLifecycle = a.NSpawnLifecycle.DeepCopy()

	out.LocalDNS = a.LocalDNS.DeepCopy()

	out.OfflineArtifacts = a.OfflineArtifacts.DeepCopy()

	if a.NvidiaToolkit != nil {
		toolkit := *a.NvidiaToolkit
		out.NvidiaToolkit = &toolkit
	}

	if a.Experimental != nil {
		experimental := *a.Experimental
		out.Experimental = &experimental
	}

	return &out
}

// Validate checks that required agent configuration fields are present and
// internally consistent. Kubelet auth is validated when present; callers that
// require a bootstrap credential should enforce that separately because some
// flows fill the credential later through attestation.
func (a *AgentConfig) Validate() error {
	if a == nil {
		return fmt.Errorf("agent config is nil")
	}

	var errs []error
	if strings.TrimSpace(a.MachineName) == "" {
		errs = append(errs, fmt.Errorf("MachineName is required"))
	}

	if nodeName := strings.TrimSpace(a.NodeName); nodeName == "" {
		errs = append(errs, fmt.Errorf("NodeName is required"))
	} else if !isValidNodeName(nodeName) {
		errs = append(errs, fmt.Errorf("NodeName is not a valid Kubernetes node name"))
	}

	if strings.TrimSpace(a.Cluster.ClusterDNS) == "" {
		errs = append(errs, fmt.Errorf("Cluster.ClusterDNS is required"))
	}

	if err := ValidateAdditionalHostDevices(a.AdditionalHostDevices); err != nil {
		errs = append(errs, err)
	}

	if err := ValidateAdditionalHostMounts(a.AdditionalHostMounts); err != nil {
		errs = append(errs, err)
	}

	if err := ValidateNSpawnLifecycle(a.NSpawnLifecycle); err != nil {
		errs = append(errs, err)
	}

	if _, err := isolation.ParseMode(a.Isolation); err != nil {
		errs = append(errs, fmt.Errorf("invalid Isolation: %w", err))
	}

	if err := a.validateExperimental(); err != nil {
		errs = append(errs, err)
	}

	if err := a.validateNvidiaToolkit(); err != nil {
		errs = append(errs, err)
	}

	if err := a.Kubelet.Validate(); err != nil {
		errs = append(errs, err)
	}

	if err := a.validateLocalDNS(); err != nil {
		errs = append(errs, err)
	}

	if err := a.Gantry.Validate(); err != nil {
		errs = append(errs, err)
	}

	if err := ValidateProvisioningFormat(a.ProvisioningFormat); err != nil {
		errs = append(errs, err)
	}

	if len(a.Kubelet.KubeconfigData) == 0 {
		apiServer := strings.TrimSpace(a.Kubelet.ApiServer)
		if apiServer == "" {
			errs = append(errs, fmt.Errorf("Kubelet.ApiServer is required"))
		} else if u, err := url.Parse(apiServer); err != nil || u.Scheme == "" || u.Host == "" {
			errs = append(errs, fmt.Errorf("Kubelet.ApiServer is invalid"))
		}
	}

	// Kubelet auth is intentionally not validated here. Some consumers provide
	// credentials later through product-specific flows such as attestation, and
	// that context is outside the shared AgentConfig. Callers that require a
	// static bootstrap credential should validate Kubelet.Auth separately.

	return errors.Join(errs...)
}

// ValidateAdditionalHostDevices checks that configured host device paths and
// systemd device group specifiers are safe to render into nspawn directives.
func ValidateAdditionalHostDevices(paths []string) error {
	var errs []error

	for _, path := range paths {
		if err := validateAdditionalHostDevice(path); err != nil {
			errs = append(errs, err)
		}
	}

	return errors.Join(errs...)
}

func validateAdditionalHostDevice(path string) error {
	if path != strings.TrimSpace(path) || strings.ContainsAny(path, " \t\r\n:") {
		return fmt.Errorf("AdditionalHostDevices entry %q must not contain whitespace or ':'", path)
	}

	if IsSystemdDeviceGroupSpecifier(path) {
		return nil
	}

	if path == "" || !strings.HasPrefix(path, "/dev/") {
		return fmt.Errorf("AdditionalHostDevices entry %q must be an absolute path under /dev or a systemd device group specifier", path)
	}

	if cleaned := filepath.Clean(path); cleaned != path || !strings.HasPrefix(cleaned, "/dev/") {
		return fmt.Errorf("AdditionalHostDevices entry %q must be a clean absolute path under /dev", path)
	}

	return nil
}

// ValidateAdditionalHostMounts checks that configured host bind-mount paths
// are safe to render into nspawn directives.
func ValidateAdditionalHostMounts(mounts []AdditionalHostMount) error {
	var errs []error

	for i, mount := range mounts {
		if err := validateAdditionalHostMountPath(mount.Source); err != nil {
			errs = append(errs, fmt.Errorf("AdditionalHostMounts[%d].Source: %w", i, err))
		}

		if mount.Target != "" {
			if err := validateAdditionalHostMountPath(mount.Target); err != nil {
				errs = append(errs, fmt.Errorf("AdditionalHostMounts[%d].Target: %w", i, err))
			}
		}

		for j, entry := range mount.DeviceAllow {
			if err := validateAdditionalHostDevice(entry); err != nil {
				errs = append(errs, fmt.Errorf("AdditionalHostMounts[%d].DeviceAllow[%d]: %w", i, j, err))
			}
		}
	}

	return errors.Join(errs...)
}

func validateAdditionalHostMountPath(path string) error {
	if path == "" || !filepath.IsAbs(path) {
		return fmt.Errorf("%q must be an absolute path", path)
	}

	if strings.IndexFunc(path, func(r rune) bool {
		return r == ':' || unicode.IsSpace(r) || unicode.IsControl(r)
	}) >= 0 {
		return fmt.Errorf("%q must not contain whitespace, control characters, or ':'", path)
	}

	if cleaned := filepath.Clean(path); cleaned != path {
		return fmt.Errorf("%q must be a clean absolute path", path)
	}

	return nil
}

// IsSystemdDeviceGroupSpecifier reports whether value is a systemd DeviceAllow
// device group specifier, such as char-input or block-*. Group names accept
// ASCII letters, digits, underscores, hyphens, and the '*' wildcard only.
func IsSystemdDeviceGroupSpecifier(value string) bool {
	for _, prefix := range []string{"char-", "block-"} {
		if !strings.HasPrefix(value, prefix) {
			continue
		}

		group := strings.TrimPrefix(value, prefix)

		return group != "" && strings.IndexFunc(group, func(r rune) bool {
			return (r < 'a' || r > 'z') &&
				(r < 'A' || r > 'Z') &&
				(r < '0' || r > '9') &&
				r != '_' && r != '-' && r != '*'
		}) == -1
	}

	return false
}

// AgentClusterConfig holds the cluster-level values the agent needs to
// join the Kubernetes control plane.
type AgentClusterConfig struct {
	CaCertBase64 string `json:"CaCertBase64"`
	ClusterDNS   string `json:"ClusterDNS"`
	Version      string `json:"Version"`
}

// AgentKubeletConfig holds kubelet-specific overrides.
type AgentKubeletConfig struct {
	ApiServer string `json:"ApiServer"`
	// ConfigDir sets kubelet's --config-dir option to load additional
	// KubeletConfiguration files from a directory.
	ConfigDir string `json:"ConfigDir,omitempty"`
	// KubeconfigData is a complete kubeconfig written verbatim for direct
	// kubelet authentication. It is mutually exclusive with Auth.
	KubeconfigData []byte `json:"KubeconfigData,omitempty"`
	// NodeIP overrides kubelet --node-ip. Supports a single IP or a
	// comma-separated dual-stack pair.
	NodeIP             string            `json:"NodeIP,omitempty"`
	Auth               KubeletAuthInfo   `json:"Auth"`
	Labels             map[string]string `json:"Labels"`
	RegisterWithTaints []string          `json:"RegisterWithTaints"`

	// Configuration is merged over the agent's baseline kubelet configuration
	// and rendered as a kubelet.config.k8s.io/v1beta1
	// KubeletConfiguration. apiVersion, kind, authentication,
	// authorization.mode, clusterDNS, containerRuntimeEndpoint,
	// registerWithTaints, and rotateCertificates are agent-owned and must not be
	// supplied here.
	Configuration map[string]any `json:"Configuration,omitempty"`

	// ImageCredentialProvider configures kubelet's exec image credential
	// provider paths inside the nspawn machine.
	ImageCredentialProvider *ImageCredentialProvider `json:"ImageCredentialProvider,omitempty"`
}

// ImageCredentialProvider holds paths inside the nspawn machine for kubelet's
// exec image credential provider configuration and binaries. ConfigPath may
// identify a single configuration file or a directory supported by the
// installed kubelet version.
type ImageCredentialProvider struct {
	ConfigPath string `json:"ConfigPath"`
	BinDir     string `json:"BinDir"`
}

// DeepCopy returns a copy of ImageCredentialProvider.
func (i *ImageCredentialProvider) DeepCopy() *ImageCredentialProvider {
	if i == nil {
		return nil
	}

	out := *i

	return &out
}

// Validate checks the kubelet configuration overlay and optional image
// credential provider paths. Kubelet authentication is validated separately
// because some consumers populate it after initial configuration resolution.
func (a *AgentKubeletConfig) Validate() error {
	return errors.Join(
		validateKubeletConfiguration(a.Configuration),
		a.validateConfigDir(),
		a.ImageCredentialProvider.Validate(),
		a.validateKubeconfigData(),
	)
}

func (a *AgentKubeletConfig) validateConfigDir() error {
	if a.ConfigDir == "" {
		return nil
	}

	if err := validateMachinePath(a.ConfigDir); err != nil {
		return fmt.Errorf("Kubelet.ConfigDir: %w", err)
	}

	return nil
}

func (a *AgentKubeletConfig) validateKubeconfigData() error {
	if len(a.KubeconfigData) == 0 {
		return nil
	}

	if a.Auth.BootstrapToken != "" || a.Auth.ExecCredential != nil {
		return fmt.Errorf("KubeconfigData, BootstrapToken, and ExecCredential are mutually exclusive")
	}

	kubeconfig, err := clientcmd.Load(a.KubeconfigData)
	if err != nil {
		return fmt.Errorf("Kubelet.KubeconfigData is not a valid kubeconfig")
	}

	currentContext := kubeconfig.CurrentContext
	if currentContext == "" {
		return fmt.Errorf("Kubelet.KubeconfigData current context is required")
	}

	contextConfig, ok := kubeconfig.Contexts[currentContext]
	if !ok || contextConfig == nil {
		return fmt.Errorf("Kubelet.KubeconfigData current context is invalid")
	}

	cluster, ok := kubeconfig.Clusters[contextConfig.Cluster]
	if contextConfig.Cluster == "" || !ok || cluster == nil {
		return fmt.Errorf("Kubelet.KubeconfigData current context must reference a valid cluster")
	}

	for _, configuredCluster := range kubeconfig.Clusters {
		if configuredCluster == nil {
			continue
		}

		server, err := url.Parse(configuredCluster.Server)
		if err != nil || server.Scheme != "https" || server.Host == "" {
			return fmt.Errorf("Kubelet.KubeconfigData cluster server must be a valid HTTPS URL")
		}

		if configuredCluster.CertificateAuthority != "" {
			return fmt.Errorf("Kubelet.KubeconfigData cluster certificate-authority paths are not supported")
		}
	}

	authInfo, ok := kubeconfig.AuthInfos[contextConfig.AuthInfo]
	if contextConfig.AuthInfo == "" || !ok || authInfo == nil {
		return fmt.Errorf("Kubelet.KubeconfigData current context must reference valid auth info")
	}

	for _, authInfo := range kubeconfig.AuthInfos {
		if authInfo == nil {
			continue
		}

		switch {
		case authInfo.ClientCertificate != "":
			return fmt.Errorf("Kubelet.KubeconfigData client-certificate paths are not supported")
		case authInfo.ClientKey != "":
			return fmt.Errorf("Kubelet.KubeconfigData client-key paths are not supported")
		case authInfo.TokenFile != "":
			return fmt.Errorf("Kubelet.KubeconfigData token-file paths are not supported")
		case authInfo.Exec != nil && !filepath.IsAbs(authInfo.Exec.Command):
			return fmt.Errorf("Kubelet.KubeconfigData exec command must be an absolute path")
		}
	}

	if authInfo.Token == "" &&
		(len(authInfo.ClientCertificateData) == 0 || len(authInfo.ClientKeyData) == 0) &&
		(authInfo.Username == "" || authInfo.Password == "") &&
		authInfo.Exec == nil &&
		authInfo.AuthProvider == nil {
		return fmt.Errorf("Kubelet.KubeconfigData current context must provide authentication credentials")
	}

	restConfig, err := clientcmd.NewDefaultClientConfig(
		*kubeconfig,
		&clientcmd.ConfigOverrides{CurrentContext: currentContext},
	).ClientConfig()
	if err != nil {
		return fmt.Errorf("Kubelet.KubeconfigData cannot construct a client configuration")
	}

	if _, err := restConfig.TransportConfig(); err != nil {
		return fmt.Errorf("Kubelet.KubeconfigData cannot construct a client transport")
	}

	return nil
}

// validateKubeletConfiguration validates the JSON-shaped kubelet
// configuration overlay and rejects unsupported agent-handled fields.
func validateKubeletConfiguration(configuration map[string]any) error {
	if configuration == nil {
		return nil
	}

	normalized, err := normalizeKubeletConfiguration(configuration)
	if err != nil {
		return err
	}

	var errs []error

	if authorizationValue, exists := normalized["authorization"]; exists {
		authorization, ok := authorizationValue.(map[string]any)
		if !ok {
			errs = append(errs, fmt.Errorf("Kubelet.Configuration.authorization must be an object"))
		} else if _, exists := authorization["mode"]; exists {
			errs = append(errs, fmt.Errorf(
				"setting Kubelet.Configuration.authorization.mode is not supported; it is configured by the agent",
			))
		}
	}

	for _, field := range []string{
		"apiVersion",
		"kind",
		"authentication",
		"clusterDNS",
		"containerRuntimeEndpoint",
		"registerWithTaints",
		"rotateCertificates",
	} {
		if _, ok := normalized[field]; ok {
			errs = append(errs, fmt.Errorf(
				"setting Kubelet.Configuration.%s is not supported; it is configured by the agent",
				field,
			))
		}
	}

	return errors.Join(errs...)
}

// Validate validates paths that kubelet consumes inside the nspawn machine.
// The paths are not required to exist in the unpacked rootfs because they may
// be supplied by nspawn bind mounts at start time.
func (provider *ImageCredentialProvider) Validate() error {
	if provider == nil {
		return nil
	}

	var errs []error
	if err := validateMachinePath(provider.ConfigPath); err != nil {
		errs = append(errs, fmt.Errorf("Kubelet.ImageCredentialProvider.ConfigPath: %w", err))
	}

	if err := validateMachinePath(provider.BinDir); err != nil {
		errs = append(errs, fmt.Errorf("Kubelet.ImageCredentialProvider.BinDir: %w", err))
	}

	return errors.Join(errs...)
}

func validateMachinePath(path string) error {
	if path == "" || !filepath.IsAbs(path) {
		return fmt.Errorf("%q must be an absolute path", path)
	}

	if strings.IndexFunc(path, func(r rune) bool {
		return unicode.IsSpace(r) || unicode.IsControl(r)
	}) >= 0 || strings.ContainsAny(path, "\"'\\%$") {
		return fmt.Errorf("%q contains characters that are unsafe in a systemd argument", path)
	}

	if cleaned := filepath.Clean(path); cleaned != path {
		return fmt.Errorf("%q must be a clean absolute path", path)
	}

	return nil
}

// normalizeKubeletConfiguration converts JSON-compatible typed maps and slices
// into the map[string]any and []any representation produced by encoding/json.
func normalizeKubeletConfiguration(value map[string]any) (map[string]any, error) {
	if value == nil {
		return nil, nil
	}

	data, err := json.Marshal(value)
	if err != nil {
		return nil, fmt.Errorf("Kubelet.Configuration must contain only JSON-compatible values: %w", err)
	}

	var normalized map[string]any
	if err := json.Unmarshal(data, &normalized); err != nil {
		return nil, fmt.Errorf("normalize Kubelet.Configuration: %w", err)
	}

	return normalized, nil
}

func deepCopyKubeletConfiguration(value map[string]any) map[string]any {
	copied, err := normalizeKubeletConfiguration(value)
	if err != nil {
		// Invalid values are reported by AgentKubeletConfig.Validate. Preserve
		// the top-level map here so DeepCopy remains total for invalid configs.
		return maps.Clone(value)
	}

	return copied
}

// KubeletAuthInfo holds the kubelet authentication configuration.
// Exactly one of BootstrapToken or ExecCredential must be set.
type KubeletAuthInfo struct {
	// BootstrapToken is a Kubernetes bootstrap token in
	// "<token-id>.<token-secret>" format used for TLS bootstrapping.
	BootstrapToken string `json:"BootstrapToken,omitempty"`

	// ExecCredential configures kubelet to authenticate via a
	// client.authentication.k8s.io exec credential plugin.
	ExecCredential *clientcmdapi.ExecConfig `json:"ExecCredential,omitempty"`
}

// Validate checks that exactly one auth method is configured.
func (a *KubeletAuthInfo) Validate() error {
	hasToken := a.BootstrapToken != ""

	hasExec := a.ExecCredential != nil
	switch {
	case hasToken && hasExec:
		return fmt.Errorf("BootstrapToken and ExecCredential are mutually exclusive")
	case !hasToken && !hasExec:
		return fmt.Errorf("one of BootstrapToken or ExecCredential must be set")
	}

	if hasExec && a.ExecCredential.Command == "" {
		return fmt.Errorf("ExecCredential.Command is required")
	}

	return nil
}

// CRIConfig holds container runtime version overrides. Zero values fall
// back to the library defaults in goalstates/constants.go.
type CRIConfig struct {
	Containerd ContainerdConfig `json:"Containerd"`
	Runc       RuncConfig       `json:"Runc"`
}

// ContainerdConfig holds containerd-specific overrides.
type ContainerdConfig struct {
	// Version overrides the default containerd version (e.g. "2.3.7").
	Version string `json:"Version,omitempty"`

	// SandboxImage overrides the CRI sandbox image used by containerd
	// (e.g. "mcr.microsoft.com/oss/v2/kubernetes/pause:3.9").
	SandboxImage string `json:"SandboxImage,omitempty"`
}

// RuncConfig holds runc-specific overrides.
type RuncConfig struct {
	// Version overrides the default runc version (e.g. "1.5.0").
	Version string `json:"Version,omitempty"`
}

// CNIConfig holds CNI plugin version overrides. Zero values fall back to
// the library defaults in goalstates/constants.go.
type CNIConfig struct {
	// PluginVersion overrides the default CNI plugin version (e.g. "1.5.1").
	PluginVersion string `json:"PluginVersion,omitempty"`
}

// IsolationMode returns the configured isolation mode. An empty value is the
// default mode; a value this agent cannot operate is an error.
func (a *AgentConfig) IsolationMode() (isolation.Mode, error) {
	return isolation.ParseMode(a.Isolation)
}
