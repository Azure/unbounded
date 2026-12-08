// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package registryauth

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"os"
	"path"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"

	corev1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/util/version"
	"sigs.k8s.io/yaml"

	"github.com/Azure/unbounded/internal/agentartifacts"
	authpolicy "github.com/Azure/unbounded/internal/registryauth"
	"github.com/Azure/unbounded/pkg/agent/goalstates"
	"github.com/Azure/unbounded/pkg/agent/isolation"
	"github.com/Azure/unbounded/pkg/agent/isolation/container"
	"github.com/Azure/unbounded/pkg/agent/isolation/none"
	"github.com/Azure/unbounded/pkg/agent/phases/nodestart"
	"github.com/Azure/unbounded/pkg/agent/phases/rootfs"
)

// registryAuthNodeStart re-resolves the node-stack goal state for the active
// machine's slot, applying the mode-aware root the running node uses. It is the
// same root the repave/machine-op path places files through, so placement and
// teardown target the correct filesystem in every isolation mode:
//   - none: the host (identity root, bin/libexec/cni redirected into the
//
// version directory),
//   - container: the container's rootfs,
//   - nspawn: the machine directory (the default goal-state root).
//
// The offline-artifact bundle is intentionally NOT resolved here: resolution
// fetches and verifies the entire bundle, which would force a bootstrap source
// to remain available for every reconcile pass. The provider download
// (ensureACRProviderBinary) resolves the bundle lazily, only when a download is
// actually needed.
func registryAuthNodeStart(log *slog.Logger, active *Active) (*goalstates.MachineGoalState, error) {
	gs, err := goalstates.ResolveMachineForPreflight(log, active.Config, active.Name, nil)
	if err != nil {
		return nil, fmt.Errorf("resolve node stack root for %s: %w", active.Name, err)
	}

	switch modeOf(active) {
	case isolation.ModeNone:
		gs.NodeStart.RootOverride = none.Root{}
	case isolation.ModeContainer:
		root, err := container.NewDefault(log).NodeRoot(active.Name)
		if err != nil {
			return nil, fmt.Errorf("resolve container root for %s: %w", active.Name, err)
		}

		gs.NodeStart.RootOverride = root
	}

	return gs, nil
}

// ensureACRProviderBinary places the stock ACR credential provider in the node
// stack unless a binary with the pinned hash is already there. It downloads
// through the rootfs task, which drives the node's configured source, including
// an offline mirror, into a host staging directory, and then copies the
// verified binary into the node stack without following links there.
//
// The offline bundle is resolved only when a download is actually needed. A node
// that already carries the provider binary (the common steady state) does not
// need the bootstrap source to remain available.
func ensureACRProviderBinary(ctx context.Context, log *slog.Logger, active *Active, gs *goalstates.MachineGoalState) error {
	expected, err := agentartifacts.ACRProviderSHA256For(gs.RootFS.HostArch)
	if err != nil {
		return fmt.Errorf("resolve ACR provider hash: %w", err)
	}

	target := confine(gs.NodeStart.Root(), path.Join(goalstates.RegistryAuthProviderBinDir, goalstates.RegistryAuthProviderName), false)

	if current, err := readNodeFile(target); err == nil && sha256Hex(current) == expected {
		return nil
	} else if err != nil && !os.IsNotExist(err) {
		return fmt.Errorf("read %s: %w", target.inNode, err)
	}

	downloads, _, err := goalstates.ResolveDownloadOverridesWithOfflineArtifacts(ctx, active.Config, nil)
	if err != nil {
		return fmt.Errorf("resolve download overrides for %s: %w", active.Name, err)
	}

	staging, err := os.MkdirTemp("", "registry-auth-provider-")
	if err != nil {
		return err
	}
	defer os.RemoveAll(staging) //nolint:errcheck // best-effort cleanup

	stagingRoot, err := isolation.NewDirRoot(active.Name, staging)
	if err != nil {
		return err
	}

	rootFS := *gs.RootFS
	rootFS.RootOverride = stagingRoot

	if downloads != nil {
		rootFS.Downloads = downloads
	}

	if err := rootfs.DownloadACRProvider(log, &rootFS).Do(ctx); err != nil {
		return err
	}

	binary, err := os.ReadFile(stagingRoot.Path(target.inNode))
	if err != nil {
		return err
	}

	if sha256Hex(binary) != expected {
		return fmt.Errorf("staged ACR provider does not match the pinned SHA256 %s", expected)
	}

	_, err = writeNodeFile(target, binary, 0o755)

	return err
}

func sha256Hex(data []byte) string {
	sum := sha256.Sum256(data)

	return hex.EncodeToString(sum[:])
}

// registryAuthKubeletUnitName is the kubelet systemd unit name for the mode.
func registryAuthKubeletUnitName(mode isolation.Mode) string {
	switch mode {
	case isolation.ModeNone:
		return "unbounded-kubelet.service"
	default:
		return goalstates.SystemdUnitKubelet
	}
}

// registryAuthNodeConfigDropInPath is the in-node path of the kubelet
// node-config drop-in for the mode.
func registryAuthNodeConfigDropInPath(mode isolation.Mode) string {
	return path.Join(goalstates.SystemdSystemDir, registryAuthKubeletUnitName(mode)+".d", "20-node-config.conf")
}

// registryAuthNodeConfigDropIn is where the agent sees the kubelet node-config
// drop-in of the node stack.
func registryAuthNodeConfigDropIn(root isolation.NodeRoot, mode isolation.Mode) string {
	return root.Path(registryAuthNodeConfigDropInPath(mode))
}

// registryAuthProviderFlags are the kubelet image credential provider flags the
// agent toggles in the node-config drop-in.
func registryAuthProviderFlags() []string {
	return []string{
		"--image-credential-provider-config=" + goalstates.RegistryAuthCredentialConfigPath,
		"--image-credential-provider-bin-dir=" + goalstates.RegistryAuthProviderBinDir,
	}
}

// applyProviderToNodeConfig writes the kubelet node-config drop-in that
// nodeConfigDropIn renders, and reports whether the file changed.
func applyProviderToNodeConfig(root isolation.NodeRoot, mode isolation.Mode, _ *Active, gs *goalstates.MachineGoalState, policy *authpolicy.Config) (bool, error) {
	content, change, err := nodeConfigDropIn(root, mode, gs, policy)
	if err != nil || !change {
		return false, err
	}

	return writeNodeFile(confine(root, registryAuthNodeConfigDropInPath(mode), false), content, 0o644)
}

// nodeConfigDropIn renders the kubelet node-config drop-in with the managed
// provider flags on (policy non-nil) or off (policy nil), and reports whether
// it differs from the file on disk. It renders from the same template and node
// values provisioning uses, so only the provider flags change.
//
// The drop-in is rendered only when its provider flags must change. Rendering
// an otherwise current drop-in would carry a newer node-config template to the
// kubelet, and restart it, on an agent-only upgrade; the agent's own
// reprovisioning owns that change.
//
// A provider the customer declared in the agent config is never replaced: a
// managed policy is refused while one is declared, and the external policy
// keeps it.
func nodeConfigDropIn(root isolation.NodeRoot, mode isolation.Mode, gs *goalstates.MachineGoalState, policy *authpolicy.Config) ([]byte, bool, error) {
	kubelet := gs.NodeStart.Kubelet

	if policy != nil {
		switch customer := kubelet.ImageCredentialProvider; {
		case customer == nil:
			kubelet.ImageCredentialProvider = managedRegistryAuthProvider()
		case customer.ConfigPath != goalstates.RegistryAuthCredentialConfigPath || customer.BinDir != goalstates.RegistryAuthProviderBinDir:
			return nil, false, fmt.Errorf(
				"registry-auth: node config already declares image-credential-provider "+
					"(config=%s bin-dir=%s); cannot attach the managed provider without first removing the customer provider "+
					"from the agent config; refusing to overwrite customer registry auth",
				customer.ConfigPath, customer.BinDir)
		}
	}

	existing, err := readNodeFile(confine(root, registryAuthNodeConfigDropInPath(mode), false))
	if err != nil && !os.IsNotExist(err) {
		return nil, false, err
	}

	if err == nil && hasManagedProviderFlags(existing) == (policy != nil) {
		return nil, false, nil
	}

	rendered, err := nodestart.RenderNodeConfigDropIn(&kubelet, gs.NodeStart.NodeName)
	if err != nil {
		return nil, false, fmt.Errorf("render node-config drop-in: %w", err)
	}

	return rendered, !bytes.Equal(existing, rendered), nil
}

// managedRegistryAuthProvider returns the managed provider pair (the credential
// config path and bin dir the agent writes for registry-auth).
func managedRegistryAuthProvider() *goalstates.ImageCredentialProvider {
	return &goalstates.ImageCredentialProvider{
		ConfigPath: goalstates.RegistryAuthCredentialConfigPath,
		BinDir:     goalstates.RegistryAuthProviderBinDir,
	}
}

// hasManagedProviderFlags reports whether a rendered drop-in carries both
// managed provider flags.
func hasManagedProviderFlags(dropIn []byte) bool {
	for _, flag := range registryAuthProviderFlags() {
		if !strings.Contains(string(dropIn), flag) {
			return false
		}
	}

	return true
}

// installProxyCA places the policy's token proxy CA where the stock provider
// reads it. The provider reads the file on every exec, so placing it needs no
// kubelet restart. The path is shared with other node tooling: the agent never
// replaces a different certificate it did not write, and a matching file it did
// not write stays unowned, so the external policy never removes it. Links on
// the CA path are refused.
func installProxyCA(root isolation.NodeRoot, ca []byte) error {
	caPath := confine(root, goalstates.RegistryAuthProxyCAPath, true)
	ownedPath := confine(root, goalstates.RegistryAuthOwnedProxyCAPath, false)

	existing, err := readNodeFile(caPath)
	if err != nil && !os.IsNotExist(err) {
		return err
	}

	created := os.IsNotExist(err)

	owned, ownedErr := readNodeFile(ownedPath)
	if ownedErr != nil && !os.IsNotExist(ownedErr) {
		return ownedErr
	}

	if !created && !bytes.Equal(existing, ca) && (ownedErr != nil || !bytes.Equal(existing, owned)) {
		return fmt.Errorf("%s already holds a different certificate the agent did not write; refusing to overwrite it", goalstates.RegistryAuthProxyCAPath)
	}

	if created {
		// Record ownership first, so a crash before the file is written still
		// leaves the next pass owning the file it creates.
		if _, err := writeNodeFile(ownedPath, ca, 0o644); err != nil {
			return err
		}
	}

	if _, err := writeNodeFile(caPath, ca, 0o644); err != nil {
		return err
	}

	if !created && ownedErr == nil {
		// Rotating its own certificate: update the record after the file, so a
		// crash in between still matches the file on the next pass.
		if _, err := writeNodeFile(ownedPath, ca, 0o644); err != nil {
			return err
		}
	}

	return nil
}

// releaseProxyCA removes the token proxy CA the agent wrote. A file another
// tool has since replaced is left in place; only the agent's record is dropped.
func releaseProxyCA(root isolation.NodeRoot) error {
	ownedPath := confine(root, goalstates.RegistryAuthOwnedProxyCAPath, false)

	owned, err := readNodeFile(ownedPath)
	if os.IsNotExist(err) {
		return nil
	}

	if err != nil {
		return err
	}

	caPath := confine(root, goalstates.RegistryAuthProxyCAPath, true)

	existing, err := readNodeFile(caPath)
	if err != nil && !os.IsNotExist(err) {
		return err
	}

	if err == nil && bytes.Equal(existing, owned) {
		if err := removeNodeFile(caPath); err != nil && !os.IsNotExist(err) {
			return err
		}
	}

	if err := removeNodeFile(ownedPath); err != nil && !os.IsNotExist(err) {
		return err
	}

	return nil
}

// The per-node installer that the gantry-acr-auth DaemonSet ran before node
// agents applied the policy, which shipped from v0.22.0, forced the provider
// flags with its own kubelet drop-in. It recorded its ownership in the same
// directory the agent uses, and its CA record is the agent's, so only its
// drop-in and markers need removing.
const (
	legacyInstallerDropInPath  = "/etc/systemd/system/kubelet.service.d/90-unbounded-registry-auth.conf"
	legacyInstallerOwnerPath   = goalstates.RegistryAuthProviderDir + "/.owner"
	legacyInstallerRestartPath = goalstates.RegistryAuthProviderDir + "/.restart-required"
	legacyInstallerMarker      = "# Managed by unbounded-operator registry authentication.\n"
)

// legacyInstallerDropIn reports whether the retired installer's kubelet
// drop-in is in place: its owner record and the drop-in both carry its marker.
func legacyInstallerDropIn(root isolation.NodeRoot) (bool, error) {
	owned, err := legacyInstallerOwned(root)
	if err != nil || !owned {
		return false, err
	}

	dropIn, err := readNodeFile(confine(root, legacyInstallerDropInPath, false))
	if os.IsNotExist(err) {
		return false, nil
	}

	if err != nil {
		return false, err
	}

	return bytes.HasPrefix(dropIn, []byte(legacyInstallerMarker)), nil
}

func legacyInstallerOwned(root isolation.NodeRoot) (bool, error) {
	owner, err := readNodeFile(confine(root, legacyInstallerOwnerPath, false))
	if os.IsNotExist(err) {
		return false, nil
	}

	if err != nil {
		return false, err
	}

	return string(owner) == legacyInstallerMarker, nil
}

// removeLegacyInstaller removes the retired installer's kubelet drop-in and its
// markers, when its owner record shows it wrote them.
func removeLegacyInstaller(root isolation.NodeRoot) error {
	if owned, err := legacyInstallerOwned(root); err != nil || !owned {
		return err
	}

	if legacy, err := legacyInstallerDropIn(root); err != nil {
		return err
	} else if legacy {
		if err := removeNodeFile(confine(root, legacyInstallerDropInPath, false)); err != nil && !os.IsNotExist(err) {
			return err
		}
	}

	for _, marker := range []string{legacyInstallerRestartPath, legacyInstallerOwnerPath} {
		if err := removeNodeFile(confine(root, marker, false)); err != nil && !os.IsNotExist(err) {
			return err
		}
	}

	return nil
}

// fsyncFile syncs the contents of an open file to durable storage.
func fsyncFile(f *os.File) error {
	return f.Sync()
}

// fsyncDir syncs the directory entry for path, so a rename is durable across a
// power loss.
func fsyncDir(path string) error {
	d, err := os.Open(filepath.Dir(path))
	if err != nil {
		return err
	}

	defer d.Close() //nolint:errcheck

	return d.Sync()
}

// writeJSONFile atomically writes a JSON value to path.
func writeJSONFile(path string, value any) error {
	data, err := json.Marshal(value)
	if err != nil {
		return err
	}

	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return err
	}

	tmp, err := os.CreateTemp(filepath.Dir(path), ".registry-auth-*")
	if err != nil {
		return err
	}

	name := tmp.Name()
	defer os.Remove(name) //nolint:errcheck // best-effort cleanup

	if _, err := tmp.Write(append(data, '\n')); err != nil {
		tmp.Close() //nolint:errcheck // best-effort cleanup

		return err
	}

	if err := tmp.Chmod(0o644); err != nil {
		tmp.Close() //nolint:errcheck // best-effort cleanup

		return err
	}

	if err := fsyncFile(tmp); err != nil {
		tmp.Close() //nolint:errcheck // best-effort cleanup

		return err
	}

	if err := tmp.Close(); err != nil {
		return err
	}

	if err := os.Rename(name, path); err != nil {
		return err
	}

	return fsyncDir(path)
}

// registryAuthBackoff returns the delay to wait before the next restart attempt
// given the number of attempts already charged.
func registryAuthBackoff(attempts int) time.Duration {
	backoff := registryAuthBaseBackoff

	for i := 0; i < attempts; i++ {
		backoff *= registryAuthBackoffFactor
		if backoff > registryAuthMaxBackoff {
			backoff = registryAuthMaxBackoff
		}
	}

	return backoff
}

// registryAuthPolicyHash is a stable digest of the active policy.
func registryAuthPolicyHash(policy authpolicy.Config) string {
	data, err := json.Marshal(policy)
	if err != nil {
		return ""
	}

	return fmt.Sprintf("%x", sha256.Sum256(data))
}

// registryAuthBudgetExhausted is returned when the bounded-restart budget is
// spent.
type registryAuthBudgetExhausted struct {
	budget *registryAuthBudget
}

func (e *registryAuthBudgetExhausted) Error() string {
	return fmt.Sprintf("registry-auth restart budget exhausted after %d attempts", e.budget.Attempts)
}

// registryAuthBackoffPending is returned when the backoff since the last
// attempt has not elapsed.
type registryAuthBackoffPending struct {
	wait time.Duration
}

func (b *registryAuthBackoffPending) Error() string {
	return fmt.Sprintf("registry-auth restart backoff pending for %s", b.wait)
}

// registryAuthRestartSpread is returned while the node waits for its turn in the
// fleet's restart window before its first kubelet restart for a policy.
type registryAuthRestartSpread struct {
	wait time.Duration
}

func (s *registryAuthRestartSpread) Error() string {
	return fmt.Sprintf("waiting %s for this node's turn to restart its kubelet", s.wait)
}

// restartSpreadWait reports how long the node still waits for its restart turn.
func restartSpreadWait(err error) (time.Duration, bool) {
	var spread *registryAuthRestartSpread
	if !errors.As(err, &spread) {
		return 0, false
	}

	return spread.wait, true
}

// registryAuthKubeletUnhealthy is returned when the kubelet did not keep
// running after a restart.
type registryAuthKubeletUnhealthy struct {
	err         error
	rolledBack  bool
	rollbackErr error
}

func (u *registryAuthKubeletUnhealthy) Error() string {
	switch {
	case u.rolledBack:
		return u.err.Error() + "; removed the managed provider and restarted the kubelet without it"
	case u.rollbackErr != nil:
		return u.err.Error() + "; removing the managed provider failed: " + u.rollbackErr.Error()
	default:
		return u.err.Error()
	}
}

func (u *registryAuthKubeletUnhealthy) Unwrap() error { return u.err }

// registryAuthFailureOutcome maps a bounded-restart error to the node state,
// the reason, the message, and the requeue delay. Only an exhausted budget is
// terminal.
func registryAuthFailureOutcome(err error) (state authpolicy.State, reason, message string, after time.Duration) {
	var unhealthy *registryAuthKubeletUnhealthy

	switch {
	case isBackoffPending(err):
		return authpolicy.StatePending, "RestartBackoff", "waiting out the bounded-restart backoff after a failed kubelet restart", backoffWait(err)
	case isBudgetExhausted(err):
		return authpolicy.StateFailed, "RestartBudgetExhausted", err.Error() + "; the kubelet runs without the managed provider until the policy changes", 0
	case errors.As(err, &unhealthy):
		return authpolicy.StatePending, "KubeletUnhealthy", err.Error(), registryAuthRequeue
	default:
		return authpolicy.StatePending, "RestartFailed", err.Error(), registryAuthRequeue
	}
}

func isBackoffPending(err error) bool {
	_, ok := err.(*registryAuthBackoffPending)

	return ok
}

func isBudgetExhausted(err error) bool {
	_, ok := err.(*registryAuthBudgetExhausted)

	return ok
}

func backoffWait(err error) time.Duration {
	if b, ok := err.(*registryAuthBackoffPending); ok {
		return b.wait
	}

	return 0
}

// loadRegistryAuthBudget reads the persisted budget for a slot.
func loadRegistryAuthBudget(dir, slot string) (*registryAuthBudget, error) {
	path := registryAuthBudgetPath(dir, slot)

	data, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return &registryAuthBudget{}, nil
		}

		return nil, fmt.Errorf("read registry-auth budget for %s: %w", slot, err)
	}

	var budget registryAuthBudget
	if err := json.Unmarshal(data, &budget); err != nil {
		return nil, fmt.Errorf("corrupt registry-auth budget for %s: %w", slot, err)
	}

	return &budget, nil
}

// loadBudget reads a slot's budget for the desired policy. A new policy starts
// a fresh budget, recording when this node first saw it. A last attempt dated
// in the future, after the host clock moved back, counts from now.
func (r *registryAuthReconciler) loadBudget(slot string, desired registryAuthActivePolicy) (*registryAuthBudget, error) {
	budget, err := loadRegistryAuthBudget(r.stateDir, slot)
	if err != nil {
		return nil, err
	}

	now := time.Now()

	switch {
	case budget.PolicyHash != desired.policyHash || budget.FirstSeen.IsZero():
		budget = &registryAuthBudget{PolicyHash: desired.policyHash, FirstSeen: now}
	case budget.LastAttempt.After(now):
		budget.LastAttempt = now
	default:
		return budget, nil
	}

	return budget, saveRegistryAuthBudget(r.stateDir, slot, budget)
}

// resetBudget clears a slot's spent restarts once the kubelet runs the policy.
func (r *registryAuthReconciler) resetBudget(slot, policyHash string) error {
	budget, err := loadRegistryAuthBudget(r.stateDir, slot)
	if err == nil && budget.PolicyHash == policyHash && budget.Attempts == 0 {
		return nil
	}

	reset := &registryAuthBudget{PolicyHash: policyHash}
	if err == nil && budget.PolicyHash == policyHash {
		reset.FirstSeen = budget.FirstSeen
	}

	return saveRegistryAuthBudget(r.stateDir, slot, reset)
}

// forgetInactiveSlots removes the restart records of every slot but active.
func forgetInactiveSlots(dir, active string) error {
	entries, err := os.ReadDir(dir)
	if os.IsNotExist(err) {
		return nil
	}

	if err != nil {
		return err
	}

	var errs []error

	for _, entry := range entries {
		for _, prefix := range []string{"registry-auth-restart-", "registry-auth-pending-"} {
			slot, ok := strings.CutPrefix(entry.Name(), prefix)
			if !ok || !strings.HasSuffix(slot, ".json") || strings.TrimSuffix(slot, ".json") == active {
				continue
			}

			if err := os.Remove(filepath.Join(dir, entry.Name())); err != nil && !os.IsNotExist(err) {
				errs = append(errs, err)
			}
		}
	}

	return errors.Join(errs...)
}

// saveRegistryAuthBudget persists the budget for a slot atomically.
func saveRegistryAuthBudget(dir, slot string, budget *registryAuthBudget) error {
	path := registryAuthBudgetPath(dir, slot)
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return err
	}

	data, err := json.Marshal(budget)
	if err != nil {
		return err
	}

	tmp, err := os.CreateTemp(filepath.Dir(path), ".registry-auth-budget-*")
	if err != nil {
		return fmt.Errorf("create temp budget for %s: %w", slot, err)
	}

	name := tmp.Name()
	defer os.Remove(name) //nolint:errcheck // best-effort cleanup

	if _, err := tmp.Write(data); err != nil {
		tmp.Close() //nolint:errcheck // best-effort cleanup

		return fmt.Errorf("write registry-auth budget for %s: %w", slot, err)
	}

	if err := tmp.Chmod(0o644); err != nil {
		tmp.Close() //nolint:errcheck // best-effort cleanup

		return fmt.Errorf("chmod registry-auth budget for %s: %w", slot, err)
	}

	if err := fsyncFile(tmp); err != nil {
		tmp.Close() //nolint:errcheck // best-effort cleanup

		return fmt.Errorf("fsync registry-auth budget for %s: %w", slot, err)
	}

	if err := tmp.Close(); err != nil {
		return fmt.Errorf("close registry-auth budget for %s: %w", slot, err)
	}

	if err := os.Rename(name, path); err != nil {
		return fmt.Errorf("persist registry-auth budget for %s: %w", slot, err)
	}

	return fsyncDir(path)
}

// registryAuthArgvHasManagedFlags reports whether the argv carries the managed
// provider in effect. It recognizes BOTH the inline form (--flag=value) and the
// split form (--flag value), because kubelet's argv may be assembled from
// KUBELET_EXTRA_ARGS or other sources that split the flag and its value into
// separate tokens. A bare exact-token match would miss the split form and
// falsely conclude the managed provider was removed.
//
// The managed provider is "in effect" when at least one managed flag name is
// present and its effective (last-occurrence) value equals the managed value, so
// a single remaining managed flag (config or bin-dir) is detected even when the
// other was already cleared, and repeated-flag semantics are honored.
func registryAuthArgvHasManagedFlags(argv []string) bool {
	for _, managed := range registryAuthProviderFlags() {
		name := providerFlagName(managed)
		if name == "" {
			continue
		}

		wantValue := providerFlagValue(managed)
		got, found := providerFlagEffectiveValue(argv, name)

		if found && got == wantValue {
			return true
		}
	}

	return false
}

// registryAuthEffectiveManagedFlags reports whether the argv's effective image
// credential provider configuration is the managed one: for each managed flag,
// the flag name is present and its last occurrence equals the managed value.
func registryAuthEffectiveManagedFlags(argv []string) bool {
	for _, managed := range registryAuthProviderFlags() {
		name := providerFlagName(managed)
		if name == "" {
			return false
		}

		wantValue := providerFlagValue(managed)
		got, found := providerFlagEffectiveValue(argv, name)

		if !found || got != wantValue {
			return false
		}
	}

	return true
}

// providerFlagName is the flag-name part of a provider flag token, or "" when
// the token is not a provider flag.
func providerFlagName(token string) string {
	if strings.HasPrefix(token, "--image-credential-provider-") {
		if !strings.Contains(token, "=") {
			return token
		}

		return token[:strings.IndexByte(token, '=')]
	}

	return ""
}

// providerFlagValue is the value part of a provider flag token.
func providerFlagValue(token string) string {
	name := providerFlagName(token)
	if name == "" || !strings.Contains(token, "=") {
		return ""
	}

	return token[strings.IndexByte(token, '=')+1:]
}

// providerFlagEffectiveValue scans a token list and returns the effective (last
// occurrence) value of the named provider flag.
func providerFlagEffectiveValue(tokens []string, name string) (string, bool) {
	last, found := "", false

	for i, tok := range tokens {
		if providerFlagName(tok) != name {
			continue
		}

		found = true

		if strings.Contains(tok, "=") {
			last = providerFlagValue(tok)
		} else if i+1 < len(tokens) {
			last = tokens[i+1]
		}
	}

	return last, found
}

// registryAuthProcessArgv reads /proc/<pid>/cmdline in the node's namespace.
func registryAuthProcessArgv(ctx context.Context, backend Executor, active *Active, pid int) ([]string, error) {
	res, err := backend.Exec(ctx, isolation.SlotName(active.Name), isolation.ExecSpec{
		Args: []string{"cat", fmt.Sprintf("/proc/%d/cmdline", pid)},
	})
	if err != nil {
		return nil, err
	}

	raw := res.Stdout

	if raw == "" {
		return nil, fmt.Errorf("no argv for kubelet pid %d", pid)
	}

	fields := strings.Split(strings.TrimRight(raw, "\x00"), "\x00")

	return fields, nil
}

// registryAuthMainPID reads the unit's MainPID through the node's systemd
// manager.
func registryAuthMainPID(ctx context.Context, backend Executor, active *Active, unit string) (int, error) {
	res, err := backend.Exec(ctx, isolation.SlotName(active.Name), isolation.ExecSpec{
		Args: []string{"systemctl", "show", "-p", "MainPID", "--value", unit},
	})
	if err != nil {
		return 0, err
	}

	pid, err := strconv.Atoi(strings.TrimSpace(res.Stdout))
	if err != nil {
		return 0, fmt.Errorf("parse MainPID %q: %w", strings.TrimSpace(res.Stdout), err)
	}

	return pid, nil
}

// kubeletUnitState is the systemd state of the kubelet unit.
type kubeletUnitState struct {
	active, sub string
	mainPID     int
	restarts    string
}

func (s kubeletUnitState) running() bool {
	return s.active == "active" && s.sub == "running" && s.mainPID > 0
}

func (s kubeletUnitState) String() string {
	return fmt.Sprintf("%s/%s, pid %d, %s restarts", s.active, s.sub, s.mainPID, s.restarts)
}

// registryAuthUnitState reads the unit's state through the node's systemd
// manager.
func registryAuthUnitState(ctx context.Context, backend Executor, active *Active, unit string) (kubeletUnitState, error) {
	res, err := backend.Exec(ctx, isolation.SlotName(active.Name), isolation.ExecSpec{
		Args: []string{"systemctl", "show", "-p", "ActiveState", "-p", "SubState", "-p", "MainPID", "-p", "NRestarts", unit},
	})
	if err != nil {
		return kubeletUnitState{}, err
	}

	var state kubeletUnitState

	for _, line := range strings.Split(res.Stdout, "\n") {
		key, value, _ := strings.Cut(strings.TrimSpace(line), "=")

		switch key {
		case "ActiveState":
			state.active = value
		case "SubState":
			state.sub = value
		case "NRestarts":
			state.restarts = value
		case "MainPID":
			if state.mainPID, err = strconv.Atoi(value); err != nil {
				return kubeletUnitState{}, fmt.Errorf("parse MainPID %q: %w", value, err)
			}
		}
	}

	return state, nil
}

// kubeletUnsupportedError reports a kubelet that cannot run the managed
// provider.
type kubeletUnsupportedError struct {
	reason string
}

func (e *kubeletUnsupportedError) Error() string { return e.reason }

// podTokenFeature is the kubelet feature the managed provider config needs: it
// asks the kubelet for ServiceAccount tokens to exchange.
const podTokenFeature = "KubeletServiceAccountTokenForCredentialProviders"

// checkKubeletSupport fails when the node's kubelet cannot run the managed
// provider: one older than authpolicy.MinKubeletVersion, or one that disables
// podTokenFeature. A kubelet given a provider config it cannot run exits at
// startup, so this runs before the flags are written.
func (r *registryAuthReconciler) checkKubeletSupport(ctx context.Context, active *Active, root isolation.NodeRoot, node *corev1.Node) error {
	reported := node.Status.NodeInfo.KubeletVersion
	if reported == "" {
		return fmt.Errorf("node %s does not report its kubelet version yet", node.Name)
	}

	v, err := version.ParseGeneric(reported)
	if err != nil {
		return fmt.Errorf("parse kubelet version %q: %w", reported, err)
	}

	if !v.AtLeast(version.MustParseGeneric(authpolicy.MinKubeletVersion)) {
		return &kubeletUnsupportedError{reason: fmt.Sprintf("kubelet %s is older than %s, the oldest that runs the managed ACR credential provider", reported, authpolicy.MinKubeletVersion)}
	}

	backend, err := r.backendFor(active)
	if err != nil {
		return err
	}

	argv, err := registryAuthKubeletArgv(ctx, backend, active)
	if err != nil {
		return err
	}

	enabled, err := podTokenFeatureEnabled(root, argv)
	if err != nil {
		return fmt.Errorf("read kubelet feature gates: %w", err)
	}

	if !enabled {
		return &kubeletUnsupportedError{reason: "the kubelet disables " + podTokenFeature + ", which the managed ACR credential provider needs"}
	}

	return nil
}

// podTokenFeatureEnabled reports whether a kubelet started with argv enables
// podTokenFeature, which is on by default in every supported kubelet. The
// kubelet applies its --config file, then the drop-ins in --config-dir in
// lexical order, then --feature-gates.
func podTokenFeatureEnabled(root isolation.NodeRoot, argv []string) (bool, error) {
	enabled := true

	apply := func(name string, data []byte) error {
		var config struct {
			FeatureGates map[string]bool `json:"featureGates"`
		}

		if err := yaml.Unmarshal(data, &config); err != nil {
			return fmt.Errorf("parse %s: %w", name, err)
		}

		if value, ok := config.FeatureGates[podTokenFeature]; ok {
			enabled = value
		}

		return nil
	}

	if configs := kubeletFlagValues(argv, "--config"); len(configs) > 0 {
		config := configs[len(configs)-1]
		if !path.IsAbs(config) {
			return false, fmt.Errorf("cannot read the kubelet configuration from the relative path %s", config)
		}

		data, err := readNodeFile(confine(root, config, false))
		if err != nil {
			return false, err
		}

		if err := apply(config, data); err != nil {
			return false, err
		}
	}

	if dirs := kubeletFlagValues(argv, "--config-dir"); len(dirs) > 0 {
		dir := dirs[len(dirs)-1]
		if !path.IsAbs(dir) {
			return false, fmt.Errorf("cannot read kubelet configuration drop-ins from the relative path %s", dir)
		}

		entries, err := readNodeDir(confine(root, dir, false))
		if err != nil && !os.IsNotExist(err) {
			return false, err
		}

		names := make([]string, 0, len(entries))
		for _, entry := range entries {
			if !entry.IsDir() && strings.HasSuffix(entry.Name(), ".conf") {
				names = append(names, entry.Name())
			}
		}

		sort.Strings(names)

		for _, name := range names {
			data, err := readNodeFile(confine(root, path.Join(dir, name), false))
			if err != nil {
				return false, err
			}

			if err := apply(path.Join(dir, name), data); err != nil {
				return false, err
			}
		}
	}

	for _, gates := range kubeletFlagValues(argv, "--feature-gates") {
		for _, entry := range strings.Split(gates, ",") {
			key, value, _ := strings.Cut(strings.TrimSpace(entry), "=")
			if key != podTokenFeature {
				continue
			}

			parsed, err := strconv.ParseBool(value)
			if err != nil {
				return false, fmt.Errorf("parse --feature-gates %s: %w", entry, err)
			}

			enabled = parsed
		}
	}

	return enabled, nil
}

// kubeletFlagValues returns every value given to flag in argv, in order, in
// both the --flag=value and the --flag value forms.
func kubeletFlagValues(argv []string, flag string) []string {
	var values []string

	for i, arg := range argv {
		if value, ok := strings.CutPrefix(arg, flag+"="); ok {
			values = append(values, value)
		} else if arg == flag && i+1 < len(argv) {
			values = append(values, argv[i+1])
		}
	}

	return values
}

// registryAuthKubeletArgv reads the running kubelet's arguments from
// /proc/<pid>/cmdline in the node's namespace.
func registryAuthKubeletArgv(ctx context.Context, backend Executor, active *Active) ([]string, error) {
	unit := registryAuthKubeletUnitName(modeOf(active))

	mainPID, err := registryAuthMainPID(ctx, backend, active, unit)
	if err != nil {
		return nil, fmt.Errorf("read kubelet MainPID: %w", err)
	}

	if mainPID <= 0 {
		return nil, fmt.Errorf("kubelet %s has no MainPID; it is not running", unit)
	}

	argv, err := registryAuthProcessArgv(ctx, backend, active, mainPID)
	if err != nil {
		return nil, fmt.Errorf("read kubelet argv: %w", err)
	}

	return argv, nil
}
