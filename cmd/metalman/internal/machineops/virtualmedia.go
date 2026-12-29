// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package machineops

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"slices"
	"time"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/util/retry"
	"sigs.k8s.io/controller-runtime/pkg/client"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/metalman/internal/bootmedia"
	"github.com/Azure/unbounded/cmd/metalman/internal/netboot"
	"github.com/Azure/unbounded/cmd/metalman/internal/redfish"
)

const mediaFinalizer = "metalman.unbounded-cloud.io/boot-media"

// Match the Redfish AC recovery grace without extending it on each poll.
const mediaReadinessGrace = 10 * time.Minute

// mediaMaxBootAttempts bounds power cycles used to get the host to boot the
// virtual media.
const mediaMaxBootAttempts = 3

const mediaNoLoaderTimeoutMessage = "host did not boot the virtual media"

func (r *Reconciler) reader() client.Reader {
	if r.APIReader != nil {
		return r.APIReader
	}

	return r.Client
}

func outstandingMedia(target v1alpha3.MachineOperationTargetStatus) bool {
	return target.HasOutstandingBootMedia()
}

func mediaBootUnconfirmed(target v1alpha3.MachineOperationTargetStatus) bool {
	return target.BootMediaBootUnconfirmed()
}

func cloudInitReported(target v1alpha3.MachineOperationTargetStatus) bool {
	return target.CloudInitReported()
}

func hasMediaFinalizer(op *v1alpha3.MachineOperation) bool {
	return slices.Contains(op.Finalizers, mediaFinalizer)
}

// The kind can change after HostReplace mounts media. On another kind, only
// our finalizer establishes that we took responsibility for cleanup.
func canCleanupMedia(op *v1alpha3.MachineOperation) bool {
	return op.Spec.OperationKind == v1alpha3.OperationHostReplace || (!op.Spec.OperationKind.IsAllocationOperation() && hasMediaFinalizer(op))
}

func hasOutstandingMedia(op *v1alpha3.MachineOperation) bool {
	target := operationTarget(op)
	return target != nil && canCleanupMedia(op) && outstandingMedia(*target)
}

func mediaMachine(target v1alpha3.MachineOperationTargetStatus) *v1alpha3.Machine {
	m := &v1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: target.MachineRef}}
	b := target.BootMedia
	m.UID = b.MachineUID

	m.Generation = target.ObservedGeneration
	if b.Site != "" {
		m.Labels = map[string]string{siteLabel: b.Site}
	}

	m.Spec.Host = &v1alpha3.HostSpec{Netboot: b.Netboot.DeepCopy()}
	m.Status.Redfish = &v1alpha3.RedfishStatus{CertFingerprint: b.CertFingerprint}

	// Operations written by older metalman versions stored the pin outside
	// the netboot snapshot.
	if netboot := m.Spec.Netboot(); netboot != nil && netboot.Redfish != nil && netboot.Redfish.CertFingerprint == "" {
		netboot.Redfish.CertFingerprint = b.CertFingerprint
	}

	return m
}

func (r *Reconciler) mediaFinalizer(ctx context.Context, expected *v1alpha3.MachineOperation, add bool) (bool, error) {
	changed := false
	err := retry.RetryOnConflict(retry.DefaultRetry, func() error {
		var op v1alpha3.MachineOperation
		if err := r.reader().Get(ctx, client.ObjectKeyFromObject(expected), &op); err != nil {
			if add {
				return err
			}

			return client.IgnoreNotFound(err)
		}

		if op.UID != expected.UID {
			return fmt.Errorf("MachineOperation %s was replaced", expected.Name)
		}

		if add {
			if op.Spec.OperationKind != v1alpha3.OperationHostReplace {
				return fmt.Errorf("boot media requires HostReplace")
			}

			if !op.DeletionTimestamp.IsZero() || op.Status.IsTerminal() {
				return fmt.Errorf("operation is being deleted or is terminal")
			}

			if !hasMediaFinalizer(&op) {
				op.Finalizers = append(op.Finalizers, mediaFinalizer)
			}
		} else {
			if !hasMediaFinalizer(&op) || hasOutstandingMedia(&op) {
				return nil
			}

			owned, err := r.canReleaseMediaFinalizer(ctx, &op)
			if err != nil || !owned {
				return err
			}

			op.Finalizers = slices.DeleteFunc(op.Finalizers, func(s string) bool { return s == mediaFinalizer })
		}

		// Even an existing finalizer needs a version-checked write before effects.
		if err := r.Update(ctx, &op); err != nil {
			return err
		}

		if add && !hasMediaFinalizer(&op) {
			return fmt.Errorf("operation media finalizer was not persisted")
		}

		changed = true

		return nil
	})

	return changed, err
}

func (r *Reconciler) canReleaseMediaFinalizer(ctx context.Context, op *v1alpha3.MachineOperation) (bool, error) {
	active := !op.Status.IsTerminal() && op.DeletionTimestamp.IsZero()

	for _, target := range op.Status.Targets {
		// Keep the finalizer for unresolved media, even when the target is
		// unrelated and we cannot clean it up. An active target may still be
		// between acquiring the finalizer and saving ownership.
		if outstandingMedia(target) || (active && target.BootMedia == nil && !isTerminalTarget(target)) {
			return false, nil
		}
	}

	if target := operationTarget(op); target != nil && target.BootMedia != nil {
		return target.BootMedia.Site == r.Site, nil
	}

	if active {
		return false, nil
	}

	// Before BootMedia is saved, targets have no site. Use fresh Machine
	// labels. Missing Machines do not prove ownership.
	names := []string{op.Spec.MachineRef}
	if op.Spec.MachineRef == "" {
		for _, target := range op.Status.Targets {
			names = append(names, target.MachineRef)
		}
	}

	for _, name := range names {
		if name == "" {
			continue
		}

		var machine v1alpha3.Machine
		if err := r.reader().Get(ctx, client.ObjectKey{Name: name}, &machine); err != nil {
			if apierrors.IsNotFound(err) {
				continue
			}

			return false, err
		}

		if r.ownsMachine(&machine) {
			return true, nil
		}
	}

	return false, nil
}

// An agent-handled kind has no host execution left for metalman to advance
// or fail. Keep polling for cleanup without waiting for the agent to finish.
func mediaCleanupOnly(op *v1alpha3.MachineOperation) bool {
	return op.Status.IsTerminal() || !op.DeletionTimestamp.IsZero() || !isHostOperation(op.Spec.OperationKind)
}

// Cleanup runs before conflict waits and terminal TTL handling.
func (r *Reconciler) reconcileMediaCleanup(ctx context.Context, op *v1alpha3.MachineOperation) (bool, error) {
	if !canCleanupMedia(op) {
		return false, nil
	}

	target := operationTarget(op)
	if target == nil || !outstandingMedia(*target) {
		if hasMediaFinalizer(op) {
			return r.mediaFinalizer(ctx, op, false)
		}

		return false, nil
	}

	if target.BootMedia.Site == r.Site {
		updated, err := r.cleanupMediaTarget(ctx, op, target)
		if err != nil {
			return true, fmt.Errorf("cleanup virtual media for Machine %s: %w", op.Spec.MachineRef, err)
		}

		if updated {
			return true, r.saveMediaCleanup(ctx, op, *target)
		}
	}

	return mediaCleanupOnly(op), nil
}

func (r *Reconciler) cleanupMediaTarget(ctx context.Context, op *v1alpha3.MachineOperation, target *v1alpha3.MachineOperationTargetStatus) (bool, error) {
	b := target.BootMedia
	if b.Released {
		if !r.mediaRetentionExpired(op, *target) {
			return false, nil
		}

		b.Abandoned = true

		return true, nil
	}

	if !mediaCleanupOnly(op) && !isTerminalTarget(*target) && !b.ImageWritten && !b.Cleaned {
		return false, nil
	}

	switch {
	case !b.Cleaned:
		if err := r.cleanupMedia(ctx, *target, false); err != nil {
			return false, err
		}

		b.Cleaned = true
		now := r.now()

		b.CleanedAt = &now
		if b.Phase == "Preparing" {
			b.StagedDeleted = true
		}
	case !b.StagedDeleted:
		if err := r.cleanupMedia(ctx, *target, true); err != nil {
			return false, err
		}

		b.StagedDeleted = true
	case mediaHandoffPending(b):
		if !r.mediaRetentionExpired(op, *target) {
			// Keep ownership while the installer may still be writing or polling.
			return false, nil
		}

		b.Abandoned = true
	default:
		if r.BootMedia == nil {
			return false, fmt.Errorf("virtual media provider is not configured")
		}

		if err := r.BootMedia.Release(ctx, b.ID); err != nil {
			return false, err
		}

		b.Released = true
	}

	return true, nil
}

func (r *Reconciler) saveMediaCleanup(ctx context.Context, op *v1alpha3.MachineOperation, target v1alpha3.MachineOperationTargetStatus) error {
	return r.updateOperationStatus(ctx, op, func(latest *v1alpha3.MachineOperation) {
		current := operationTarget(latest)
		if current != nil && current.MachineRef == target.MachineRef && current.BootMedia != nil && current.BootMedia.ID == target.BootMedia.ID {
			current.BootMedia.Cleaned = target.BootMedia.Cleaned
			current.BootMedia.CleanedAt = target.BootMedia.CleanedAt
			current.BootMedia.StagedDeleted = target.BootMedia.StagedDeleted
			current.BootMedia.Released = target.BootMedia.Released
			current.BootMedia.Abandoned = current.BootMedia.Abandoned || target.BootMedia.Abandoned
		}
	})
}

// mediaRetentionExpired reports whether a finished target has kept media
// ownership for a full install timeout after cleanup or reboot handoff
// without the installer finishing. Such an installer is treated as dead so
// the Machine does not stay locked forever.
func (r *Reconciler) mediaRetentionExpired(op *v1alpha3.MachineOperation, target v1alpha3.MachineOperationTargetStatus) bool {
	b := target.BootMedia
	if b == nil || b.CleanedAt == nil {
		return false
	}

	if !mediaCleanupOnly(op) && !isTerminalTarget(target) {
		return false
	}

	since := b.CleanedAt.Time
	if b.RebootRequestedAt != nil && b.RebootRequestedAt.After(since) {
		since = b.RebootRequestedAt.Time
	}

	return r.now().Sub(since) >= r.mediaInstallTimeout()
}

func (r *Reconciler) cleanupMedia(ctx context.Context, target v1alpha3.MachineOperationTargetStatus, deleteStaged bool) error {
	if target.BootMedia.Phase == "Preparing" {
		// No BMC effect can precede the persisted Staging phase.
		return nil
	}

	if r.PowerClients == nil || r.BootMedia == nil {
		return fmt.Errorf("virtual media cleanup providers are not configured")
	}

	pc, err := r.PowerClients.ForMachine(ctx, mediaMachine(target))
	if err != nil {
		return err
	}

	vm, ok := pc.(bootmedia.Client)
	if !ok || !vm.SupportsVirtualMedia() {
		return fmt.Errorf("virtual media cleanup is unsupported")
	}

	if !deleteStaged && (target.BootMedia.Phase == "Staging" || target.BootMedia.Phase == "PoweringOff") {
		// Mounting is persisted before any mount or boot override can change.
		// Only skip boot/media cleanup when staging also had no BMC effects.
		if staging, ok := vm.(bootmedia.ReadOnlyStagingClient); ok && staging.VirtualMediaStagingReadOnly() {
			return nil
		}
	}

	source, err := r.mediaSource(target.BootMedia)
	if err != nil {
		return err
	}

	if deleteStaged {
		return vm.DeleteVirtualMedia(ctx, source)
	}

	return vm.CleanupVirtualMedia(ctx, source)
}

func (r *Reconciler) mediaSource(b *v1alpha3.MachineOperationBootMediaStatus) (bootmedia.Source, error) {
	u, err := r.BootMedia.SourceURL(b.ID)
	if err != nil {
		return bootmedia.Source{}, err
	}

	return bootmedia.Source{Name: b.SourceName, Server: b.SourceServer, URL: u}, nil
}

func (r *Reconciler) advanceVirtualMedia(ctx context.Context, op *v1alpha3.MachineOperation, machine *v1alpha3.Machine, target v1alpha3.MachineOperationTargetStatus, now metav1.Time) targetChange {
	if target.BootMedia != nil {
		b := *target.BootMedia

		target.BootMedia = &b
		if b.Cleaned {
			return r.advanceMediaInstalled(ctx, target, now)
		}

		if r.mediaProgressExpired(&b, now) {
			return failTarget(target, reasonTimedOut, "virtual media progress timed out in "+b.Phase, now)
		}

		var current v1alpha3.Machine
		if err := r.reader().Get(ctx, client.ObjectKey{Name: op.Spec.MachineRef}, &current); err != nil {
			if apierrors.IsNotFound(err) {
				return failTarget(target, reasonMachineNotFound, "Machine deleted during virtual media operation", now)
			}

			return targetChange{target: target, err: err}
		}

		if current.UID != b.MachineUID || !r.ownsMachine(&current) {
			return failTarget(target, reasonTargetNoLongerOwned, "Machine identity or ownership changed", now)
		}

		if b.Phase == "Installing" {
			target.Stage = v1alpha3.OperationStageWaitingRepave

			if b.LoaderStartedAt == nil && b.PhaseStartedAt != nil && now.Sub(b.PhaseStartedAt.Time) >= r.mediaBootTimeout() {
				// The BMC sometimes powers on without a usable virtual drive.
				// No installer can run before the loader fetches its config,
				// so a fresh power cycle is safe.
				if b.BootAttempts+1 >= mediaMaxBootAttempts {
					return failTarget(target, reasonTimedOut, mediaNoLoaderTimeoutMessage, now)
				}

				// Some firmware can keep a broken virtual drive for an image
				// name, and mounting the same name again does not fix it. Replace
				// the staged image with a new name before the next boot.
				b.BootAttempts++
				b.Phase = "Replacing"
				b.PhaseStartedAt = &now
				b.ReadinessStartedAt = nil
				target.Message = fmt.Sprintf("host did not boot the virtual media; retrying (attempt %d)", b.BootAttempts+1)

				return targetChange{target: target}
			}

			target.Message = "waiting for virtual media installer to write the boot image"
			if b.LoaderStartedAt == nil {
				target.Message = "waiting for host to boot the virtual media"
			}

			return targetChange{target: target}
		}
	}

	if r.PowerClients == nil || r.BootMedia == nil {
		return failTarget(target, reasonUnsupportedTarget, "virtual media providers are not configured", now)
	}

	pc, err := r.PowerClients.ForMachine(ctx, machine)
	if err != nil {
		return r.retryMediaTarget(target, err, now)
	}

	vm, ok := pc.(bootmedia.Client)
	if !ok || !vm.SupportsVirtualMedia() {
		return failTarget(target, reasonUnsupportedTarget, "BMC does not support virtual media", now)
	}

	if _, err := r.mediaFinalizer(ctx, op, true); err != nil {
		return targetChange{target: target, err: err}
	}

	if target.BootMedia == nil {
		id, err := newMediaID()
		if err != nil {
			return targetChange{target: target, err: err}
		}

		target.BootMedia = &v1alpha3.MachineOperationBootMediaStatus{
			ID: id, Phase: "Preparing", MachineUID: machine.UID, Netboot: machine.Spec.Netboot().DeepCopy(),
			Site: r.Site, NodeName: machine.NodeName(), PhaseStartedAt: &now,
		}
		// Keep the deprecated field populated from the frozen netboot snapshot
		// so an in-progress operation survives a metalman downgrade.
		fingerprint := ""
		if netboot := target.BootMedia.Netboot; netboot != nil && netboot.Redfish != nil {
			fingerprint = netboot.Redfish.CertFingerprint
		}

		target.BootMedia.CertFingerprint = fingerprint

		return targetChange{target: target}
	}

	b := target.BootMedia

	source, err := r.mediaSource(b)
	if err != nil {
		return r.retryMediaTarget(target, err, now)
	}

	next := b.Phase
	switch b.Phase {
	case "Preparing":
		source, err = r.BootMedia.Prepare(ctx, machine, op, b.ID)
		if err == nil {
			if source.Name == "" || source.URL == "" {
				err = fmt.Errorf("virtual media provider returned an empty source")
			} else {
				b.SourceName, b.SourceServer = source.Name, source.Server
				next = "Staging"
			}
		}
	case "Replacing":
		// The persisted Replacing phase stops the loader config for this ID,
		// so no installer can start while the old image is removed.
		err = vm.CleanupVirtualMedia(ctx, source)
		if err == nil {
			err = vm.DeleteVirtualMedia(ctx, source)
		}

		if err == nil {
			err = r.BootMedia.Release(ctx, b.ID)
		}

		if err == nil {
			var id string

			id, err = newMediaID()
			if err == nil {
				b.ID, b.SourceName, b.SourceServer = id, "", ""
				next = "Preparing"
			}
		}
	case "Staging":
		err = vm.StageVirtualMedia(ctx, source)
		next = "PoweringOff"
	case "PoweringOff":
		var state redfish.PowerState

		state, err = pc.PowerState(ctx)
		if err == nil {
			switch state {
			case redfish.PowerOff:
				next = "Mounting"
			case redfish.PowerOn:
				err = pc.Reset(ctx, redfish.ResetForceOff)
			}
		}
	case "Mounting":
		err = vm.MountVirtualMedia(ctx, source)
		next = "SettingBoot"
	case "SettingBoot":
		err = vm.SetVirtualMediaBoot(ctx)
		next = "PoweringOn"
	case "PoweringOn":
		var state redfish.PowerState

		state, err = pc.PowerState(ctx)
		if err == nil {
			switch state {
			case redfish.PowerOn:
				next = "Installing"
			case redfish.PowerOff:
				err = pc.Reset(ctx, redfish.ResetOn)
			}
		}
	default:
		return failTarget(target, reasonExecutionFailed, "unknown virtual media phase "+b.Phase, now)
	}

	if err != nil {
		if errors.Is(err, netboot.ErrNotYetDownloaded) {
			target.Message = err.Error()
			return targetChange{target: target}
		}

		if errors.Is(err, redfish.ErrUnsupported) {
			return failTarget(target, reasonUnsupportedTarget, err.Error(), now)
		}

		return r.retryMediaTarget(target, err, now)
	}

	if next != b.Phase {
		b.Phase = next
		b.PhaseStartedAt = &now
		b.ReadinessStartedAt = nil
	}

	target.Message = "virtual media: " + b.Phase

	return targetChange{target: target}
}

// newMediaID returns 128 random bits as an unguessable capability. The
// ub-<32 lowercase hex>.iso name stays below the 40-character limit of tested rack manager firmware.
func newMediaID() (string, error) {
	var capability [16]byte
	if _, err := rand.Read(capability[:]); err != nil {
		return "", fmt.Errorf("generate media capability: %w", err)
	}

	return hex.EncodeToString(capability[:]), nil
}

func (r *Reconciler) mediaProgressExpired(b *v1alpha3.MachineOperationBootMediaStatus, now metav1.Time) bool {
	if b.PhaseStartedAt == nil {
		return false
	}

	deadline := b.PhaseStartedAt.Add(r.powerActionTimeout())
	if b.Phase == "Installing" {
		deadline = b.PhaseStartedAt.Add(r.mediaInstallTimeout())
	}

	if b.ReadinessStartedAt != nil {
		if recoveryDeadline := b.ReadinessStartedAt.Add(mediaReadinessGrace); recoveryDeadline.After(deadline) {
			deadline = recoveryDeadline
		}
	}

	return !now.Time.Before(deadline)
}

func (r *Reconciler) retryMediaTarget(target v1alpha3.MachineOperationTargetStatus, err error, now metav1.Time) targetChange {
	if errors.Is(err, redfish.ErrNotReady) {
		if target.BootMedia != nil {
			if target.BootMedia.ReadinessStartedAt == nil {
				target.BootMedia.ReadinessStartedAt = &now
			}
		} else if target.StartedAt != nil && now.Sub(target.StartedAt.Time) >= mediaReadinessGrace {
			return failTarget(target, reasonTimedOut, "virtual media readiness timed out", now)
		}
	}

	return retryTarget(target, err, now, r.maxAttempts())
}

func (r *Reconciler) advanceMediaInstalled(ctx context.Context, target v1alpha3.MachineOperationTargetStatus, now metav1.Time) targetChange {
	if target.BootMedia.RebootRequestedAt == nil {
		if target.BootMedia.CleanedAt != nil && now.Sub(target.BootMedia.CleanedAt.Time) >= r.mediaInstallTimeout() {
			return failTarget(target, reasonTimedOut, "installer reboot handoff timed out; retaining media ownership", now)
		}

		target.Message = "waiting for installer reboot handoff"

		return targetChange{target: target}
	}

	if target.BootMedia.Phase != "Installed" {
		target.BootMedia.Phase = "Installed"
		target.BootMedia.PhaseStartedAt = target.BootMedia.RebootRequestedAt
	}

	// Virtual media callbacks are per target, never operation-wide.
	timeout := target.BootMedia.Netboot.TargetCloudInitTimeout()
	if change, done := cloudInitReplaceStatus(target.Conditions, target, timeout, now); done {
		if target.BootMedia.PhaseStartedAt != nil && now.Sub(target.BootMedia.PhaseStartedAt.Time) >= timeout {
			return failTarget(target, reasonTimedOut, "waiting for cloud-init timed out", now)
		}

		return change
	}

	var node corev1.Node
	if err := r.Get(ctx, client.ObjectKey{Name: target.BootMedia.NodeName}, &node); err != nil {
		if !apierrors.IsNotFound(err) {
			return targetChange{target: target, err: err}
		}

		if target.BootMedia.PhaseStartedAt != nil && now.Sub(target.BootMedia.PhaseStartedAt.Time) >= timeout {
			return failTarget(target, reasonTimedOut, "waiting for Node timed out", now)
		}

		target.Stage = v1alpha3.OperationStageWaitingNode
		target.Message = "waiting for Node " + target.BootMedia.NodeName

		return targetChange{target: target}
	}

	return completeTarget(target, "HostReplace completed", now)
}

func mergeMediaCallbacks(updated *v1alpha3.MachineOperationTargetStatus, latest v1alpha3.MachineOperationTargetStatus) {
	if latest.BootMedia == nil || updated.BootMedia == nil || latest.BootMedia.ID != updated.BootMedia.ID {
		return
	}

	updated.BootMedia.ImageWritten = updated.BootMedia.ImageWritten || latest.BootMedia.ImageWritten
	updated.BootMedia.Cleaned = updated.BootMedia.Cleaned || latest.BootMedia.Cleaned

	updated.BootMedia.StagedDeleted = updated.BootMedia.StagedDeleted || latest.BootMedia.StagedDeleted
	if latest.BootMedia.RebootRequestedAt != nil {
		updated.BootMedia.RebootRequestedAt = latest.BootMedia.RebootRequestedAt.DeepCopy()
	}

	updated.BootMedia.Released = updated.BootMedia.Released || latest.BootMedia.Released
	updated.BootMedia.Abandoned = updated.BootMedia.Abandoned || latest.BootMedia.Abandoned

	if latest.BootMedia.LoaderStartedAt != nil && updated.BootMedia.LoaderStartedAt == nil {
		updated.BootMedia.LoaderStartedAt = latest.BootMedia.LoaderStartedAt.DeepCopy()
		if updated.Phase == v1alpha3.OperationPhaseFailed && updated.Message == reasonTimedOut+": "+mediaNoLoaderTimeoutMessage {
			// The final boot timeout leaves BootAttempts unchanged. Undo only
			// this no-loader failure, not an install timeout or another failure.
			updated.Phase = latest.Phase
			updated.CompletedAt = latest.CompletedAt.DeepCopy()
			updated.Message = "waiting for virtual media installer to write the boot image"
		}

		if updated.BootMedia.BootAttempts != latest.BootMedia.BootAttempts {
			// A boot retry was decided before the loader start was seen. The
			// installer is running, so keep waiting for it instead.
			updated.BootMedia.BootAttempts = latest.BootMedia.BootAttempts
			updated.BootMedia.Phase = latest.BootMedia.Phase
			updated.BootMedia.PhaseStartedAt = latest.BootMedia.PhaseStartedAt.DeepCopy()
			updated.BootMedia.ReadinessStartedAt = latest.BootMedia.ReadinessStartedAt.DeepCopy()
			updated.Message = "waiting for virtual media installer to write the boot image"
		}
	}

	if cond := apimeta.FindStatusCondition(latest.Conditions, v1alpha3.MachineOperationConditionCloudInitDone); cond != nil {
		apimeta.SetStatusCondition(&updated.Conditions, *cond)
	}
}

func mediaHandoffPending(b *v1alpha3.MachineOperationBootMediaStatus) bool {
	return b.RebootRequestedAt == nil && !b.Abandoned && (b.ImageWritten || b.LoaderStartedAt != nil)
}

func (r *Reconciler) mediaBootTimeout() time.Duration {
	if r.MediaBootTimeout > 0 {
		return r.MediaBootTimeout
	}

	return 10 * time.Minute
}

func (r *Reconciler) mediaInstallTimeout() time.Duration {
	if r.MediaInstallTimeout > 0 {
		return r.MediaInstallTimeout
	}

	return time.Hour
}
