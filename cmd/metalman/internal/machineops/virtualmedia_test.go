// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package machineops

import (
	"context"
	"encoding/hex"
	"errors"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/metalman/internal/bootmedia"
	"github.com/Azure/unbounded/cmd/metalman/internal/netboot"
	"github.com/Azure/unbounded/cmd/metalman/internal/redfish"
)

type mediaTestDriver struct {
	PowerClient
	c         client.Client
	opName    string
	calls     []string
	err       error
	supported bool
	state     redfish.PowerState
	seen      *v1alpha3.Machine
}

func (d *mediaTestDriver) ForMachine(_ context.Context, m *v1alpha3.Machine) (PowerClient, error) {
	d.seen = m.DeepCopy()
	return d, nil
}

func (d *mediaTestDriver) effect(ctx context.Context, action string) error {
	var op v1alpha3.MachineOperation
	if err := d.c.Get(ctx, client.ObjectKey{Name: d.opName}, &op); err != nil {
		return err
	}

	if len(op.Finalizers) == 0 || len(op.Status.Targets) == 0 || op.Status.Targets[0].BootMedia == nil {
		return errors.New("effect before durable ownership")
	}

	d.calls = append(d.calls, action)

	return d.err
}

func (d *mediaTestDriver) SupportsVirtualMedia() bool { return d.supported }
func (d *mediaTestDriver) StageVirtualMedia(ctx context.Context, _ bootmedia.Source) error {
	return d.effect(ctx, "stage")
}

func (d *mediaTestDriver) MountVirtualMedia(ctx context.Context, _ bootmedia.Source) error {
	return d.effect(ctx, "mount")
}

func (d *mediaTestDriver) SetVirtualMediaBoot(ctx context.Context) error {
	return d.effect(ctx, "boot")
}

func (d *mediaTestDriver) CleanupVirtualMedia(ctx context.Context, _ bootmedia.Source) error {
	return d.effect(ctx, "cleanup")
}

func (d *mediaTestDriver) DeleteVirtualMedia(ctx context.Context, _ bootmedia.Source) error {
	return d.effect(ctx, "delete")
}

func (d *mediaTestDriver) PowerState(context.Context) (redfish.PowerState, error) {
	return d.state, nil
}

func (d *mediaTestDriver) Reset(ctx context.Context, action redfish.ResetType) error {
	if err := d.effect(ctx, string(action)); err != nil {
		return err
	}

	if action == redfish.ResetForceOff {
		d.state = redfish.PowerOff
	} else {
		d.state = redfish.PowerOn
	}

	return nil
}

func (d *mediaTestDriver) Prepare(ctx context.Context, _ *v1alpha3.Machine, _ *v1alpha3.MachineOperation, id string) (bootmedia.Source, error) {
	u, _ := d.SourceURL(id)
	return bootmedia.Source{Name: "ub-" + id + ".iso", Server: "10.0.0.1", URL: u}, d.effect(ctx, "prepare")
}

func (d *mediaTestDriver) SourceURL(id string) (string, error) {
	return "http://10.0.0.1:8880/bootmedia/" + id + "/boot.iso", nil
}

func (d *mediaTestDriver) Release(ctx context.Context, id string) error {
	var op v1alpha3.MachineOperation
	if err := d.c.Get(ctx, client.ObjectKey{Name: d.opName}, &op); err != nil {
		return err
	}

	for _, target := range op.Status.Targets {
		if b := target.BootMedia; b != nil && b.ID == id && !b.Cleaned && b.Phase != "Replacing" {
			return errors.New("release before Cleaned or Replacing persisted")
		}
	}

	return d.effect(ctx, "release")
}

func mediaFixture(t *testing.T) (*Reconciler, *mediaTestDriver, *v1alpha3.Machine, *v1alpha3.MachineOperation) {
	t.Helper()

	m := testBareMetalMachine("media-machine", "rack-a")
	m.UID = "machine-uid"
	m.Spec.Netboot().BootProtocol = v1alpha3.PXEBootProtocolVirtualMedia
	op := testOperation("media-op", v1alpha3.OperationHostReplace)
	op.UID = "op-uid"
	op.Spec.MachineRef = m.Name
	c := fake.NewClientBuilder().WithScheme(testScheme(t)).WithObjects(m, op).WithStatusSubresource(op).Build()
	d := &mediaTestDriver{c: c, opName: op.Name, supported: true, state: redfish.PowerOn}
	r := testReconciler(c, d, "rack-a")
	r.BootMedia = d

	return r, d, m, op
}

func mediaStep(t *testing.T, r *Reconciler, name string) *v1alpha3.MachineOperation {
	t.Helper()
	_, err := r.Reconcile(t.Context(), ctrl.Request{NamespacedName: types.NamespacedName{Name: name}})
	require.NoError(t, err)

	var op v1alpha3.MachineOperation
	require.NoError(t, r.Get(t.Context(), client.ObjectKey{Name: name}, &op))

	return &op
}

func TestVirtualMediaDurableLifecycleAndRestart(t *testing.T) {
	r, d, m, op := mediaFixture(t)
	current := mediaStep(t, r, op.Name)
	require.Empty(t, d.calls)
	require.Equal(t, "Preparing", current.Status.Targets[0].BootMedia.Phase)
	require.Regexp(t, `^[0-9a-f]{32}$`, current.Status.Targets[0].BootMedia.ID)
	require.Contains(t, current.Finalizers, mediaFinalizer)
	// Recreate the reconciler at each phase, retaining only API and BMC state.
	for range 9 {
		r = testReconciler(r.Client, d, "rack-a")
		r.BootMedia = d
		current = mediaStep(t, r, op.Name)
	}

	require.Equal(t, "Installing", current.Status.Targets[0].BootMedia.Phase)
	require.Len(t, current.Status.Targets[0].BootMedia.SourceName, 39)
	require.Equal(t, []string{"prepare", "stage", "ForceOff", "mount", "boot", "On"}, d.calls)

	current.Status.Targets[0].BootMedia.ImageWritten = true
	current.Status.Targets[0].BootMedia.RebootRequestedAt = ptrTo(fixedNow())
	require.NoError(t, r.Status().Update(t.Context(), current))
	current = mediaStep(t, r, op.Name)
	require.True(t, current.Status.Targets[0].BootMedia.Cleaned)
	require.False(t, current.Status.Targets[0].BootMedia.Released)
	current = mediaStep(t, r, op.Name)
	require.True(t, current.Status.Targets[0].BootMedia.StagedDeleted)
	current = mediaStep(t, r, op.Name)
	require.True(t, current.Status.Targets[0].BootMedia.Released)
	mediaStep(t, r, op.Name)
	q := &StatusQueue{Client: r.Client, Site: r.Site}
	require.NoError(t, q.flushOperationCondition(t.Context(), m.Name, v1alpha3.MachineOperationConditionCloudInitDone, metav1.ConditionTrue, "Succeeded", "done"))
	require.NoError(t, r.Create(t.Context(), &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: m.Name}}))
	mediaStep(t, r, op.Name)
	current = mediaStep(t, r, op.Name)
	require.Equal(t, v1alpha3.OperationPhaseComplete, current.Status.Phase)
	require.Empty(t, current.Finalizers)
}

func TestVirtualMediaForeignSiteReconcileLeavesTargetUntouched(t *testing.T) {
	for _, sites := range []struct {
		name       string
		controller string
		media      string
	}{
		{name: "two sites", controller: "site-a", media: "site-b"},
		{name: "empty controller site", media: "site-b"},
		{name: "empty media site", controller: "site-a"},
	} {
		for _, state := range []string{"installing", "cleanup pending", "cleaned", "released"} {
			t.Run(sites.name+"/"+state, func(t *testing.T) {
				r, d, machine, op := mediaFixture(t)
				r.Site = sites.controller
				machine.Labels = map[string]string{siteLabel: sites.media}
				require.NoError(t, r.Update(t.Context(), machine))

				op.Finalizers = []string{mediaFinalizer}
				require.NoError(t, r.Update(t.Context(), op))
				now := r.now()
				op.Status.Phase = v1alpha3.OperationPhaseInProgress

				op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
					MachineRef: machine.Name, Phase: v1alpha3.OperationPhaseInProgress,
					Stage: v1alpha3.OperationStageWaitingRepave, StartedAt: &now,
					Message: "owning controller progress",
					BootMedia: &v1alpha3.MachineOperationBootMediaStatus{
						ID: "foreign-media", Site: sites.media, MachineUID: machine.UID,
						Netboot: machine.Spec.Netboot().DeepCopy(), NodeName: machine.Name,
						Phase: "Installing", PhaseStartedAt: &now,
						ImageWritten: state != "installing", Cleaned: state == "cleaned" || state == "released",
						StagedDeleted: state == "released", Released: state == "released",
					},
					Conditions: []metav1.Condition{{
						Type:   v1alpha3.MachineOperationConditionCloudInitDone,
						Status: metav1.ConditionTrue, Reason: "Succeeded", LastTransitionTime: now,
					}},
				}}
				if state != "installing" {
					op.Status.Targets[0].BootMedia.RebootRequestedAt = &now
				}

				require.NoError(t, r.Status().Update(t.Context(), op))
				require.NoError(t, r.Create(t.Context(), &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: machine.Name}}))

				before := op.Status.Targets[0].DeepCopy()

				current := mediaStep(t, r, op.Name)
				require.Equal(t, *before, current.Status.Targets[0])
				require.Contains(t, current.Finalizers, mediaFinalizer)
				require.Nil(t, d.seen)
				require.Empty(t, d.calls)

				change := r.advanceTarget(t.Context(), current, current.Status.Targets[0])
				require.True(t, change.aggregateOnly)

				current.Status.Targets[0] = completeTarget(current.Status.Targets[0], "owner completed", now).target
				require.NoError(t, r.Status().Update(t.Context(), current))
				completed := current.Status.Targets[0].DeepCopy()

				require.NoError(t, r.applyTargetChange(t.Context(), op, change))
				require.NoError(t, r.Get(t.Context(), client.ObjectKeyFromObject(op), current))
				require.Equal(t, *completed, current.Status.Targets[0])
				require.Nil(t, d.seen)
				require.Empty(t, d.calls)
			})
		}
	}
}

func TestVirtualMediaMatchingSiteAdvancesCleanedTarget(t *testing.T) {
	for _, site := range []string{"site-a", ""} {
		t.Run("site="+site, func(t *testing.T) {
			r, _, machine, op := mediaFixture(t)
			r.Site = site
			require.NoError(t, r.Create(t.Context(), &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: machine.Name}}))
			target := v1alpha3.MachineOperationTargetStatus{
				MachineRef: machine.Name, Phase: v1alpha3.OperationPhaseInProgress,
				BootMedia: &v1alpha3.MachineOperationBootMediaStatus{
					Site: site, Cleaned: true, NodeName: machine.Name, Netboot: machine.Spec.Netboot().DeepCopy(),
					RebootRequestedAt: ptrTo(r.now()),
				},
				Conditions: []metav1.Condition{{
					Type: v1alpha3.MachineOperationConditionCloudInitDone, Status: metav1.ConditionTrue, Reason: "Succeeded",
				}},
			}

			change := r.advanceTarget(t.Context(), op, target)
			require.NoError(t, change.err)
			require.False(t, change.aggregateOnly)
			require.Equal(t, v1alpha3.OperationPhaseComplete, change.target.Phase)
			require.NotNil(t, change.target.CompletedAt)
		})
	}
}

func TestVirtualMediaUnsupportedBeforePower(t *testing.T) {
	r, d, _, op := mediaFixture(t)
	d.supported = false
	current := mediaStep(t, r, op.Name)
	require.Equal(t, v1alpha3.OperationPhaseFailed, current.Status.Phase)
	require.Empty(t, d.calls)
	require.Nil(t, current.Status.Targets[0].BootMedia)
}

func TestVirtualMediaNotReadyThenTimeoutCleanup(t *testing.T) {
	r, d, _, op := mediaFixture(t)
	mediaStep(t, r, op.Name)
	mediaStep(t, r, op.Name)

	d.err = redfish.ErrNotReady
	current := mediaStep(t, r, op.Name)
	require.Zero(t, current.Status.Targets[0].Attempts)
	require.Equal(t, "Staging", current.Status.Targets[0].BootMedia.Phase)

	r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(10 * time.Minute)) }
	current = mediaStep(t, r, op.Name)
	require.Equal(t, v1alpha3.OperationPhaseFailed, current.Status.Phase)

	d.err = nil
	current = mediaStep(t, r, op.Name)
	require.True(t, current.Status.Targets[0].BootMedia.Cleaned)
	require.NotContains(t, d.calls, "ForceOff")
}

func TestVirtualMediaStagingUnsupportedBeforePower(t *testing.T) {
	r, d, _, op := mediaFixture(t)
	mediaStep(t, r, op.Name)
	mediaStep(t, r, op.Name)

	d.err = redfish.ErrUnsupported
	current := mediaStep(t, r, op.Name)
	require.Equal(t, v1alpha3.OperationPhaseFailed, current.Status.Phase)
	require.Contains(t, current.Status.Targets[0].Message, reasonUnsupportedTarget)
	require.NotContains(t, d.calls, "ForceOff")
	require.NotContains(t, d.calls, "mount")
}

type stagingMediaTestDriver struct {
	*mediaTestDriver
	readOnly bool
}

func (d stagingMediaTestDriver) ForMachine(context.Context, *v1alpha3.Machine) (PowerClient, error) {
	return d, nil
}

func (d stagingMediaTestDriver) VirtualMediaStagingReadOnly() bool { return d.readOnly }

func TestVirtualMediaPreMountCleanupRetainsStagedDeletion(t *testing.T) {
	for _, kind := range []string{"legacy", "rack", "read-only"} {
		for _, phase := range []string{"Staging", "PoweringOff"} {
			t.Run(kind+"/"+phase, func(t *testing.T) {
				r, d, _, op := mediaFixture(t)
				mediaStep(t, r, op.Name)

				current := mediaStep(t, r, op.Name)
				if phase == "PoweringOff" {
					current = mediaStep(t, r, op.Name)
				}

				require.Equal(t, phase, current.Status.Targets[0].BootMedia.Phase)

				if kind != "legacy" {
					r.PowerClients = stagingMediaTestDriver{mediaTestDriver: d, readOnly: kind == "read-only"}
				}

				d.calls = nil
				current.Status.Phase = v1alpha3.OperationPhaseFailed
				require.NoError(t, r.Status().Update(t.Context(), current))

				request := ctrl.Request{NamespacedName: client.ObjectKeyFromObject(op)}
				d.err = errors.New("cleanup failed")

				_, err := r.Reconcile(t.Context(), request)
				if kind != "read-only" {
					require.ErrorContains(t, err, "cleanup failed")
					require.NoError(t, r.Get(t.Context(), request.NamespacedName, current))
					require.False(t, current.Status.Targets[0].BootMedia.Cleaned)
					require.Contains(t, current.Finalizers, mediaFinalizer)
					require.Equal(t, []string{"cleanup"}, d.calls)
					d.err = nil
					current = mediaStep(t, r, op.Name)
				} else {
					require.NoError(t, err)
					require.Empty(t, d.calls)
					require.NoError(t, r.Get(t.Context(), request.NamespacedName, current))
				}

				require.True(t, current.Status.Targets[0].BootMedia.Cleaned)
				require.False(t, current.Status.Targets[0].BootMedia.StagedDeleted)

				d.calls = nil
				d.err = errors.New("delete failed")
				_, err = r.Reconcile(t.Context(), request)
				require.ErrorContains(t, err, "delete failed")
				require.NoError(t, r.Get(t.Context(), request.NamespacedName, current))
				require.Contains(t, current.Finalizers, mediaFinalizer)
				require.False(t, current.Status.Targets[0].BootMedia.StagedDeleted)
				require.False(t, current.Status.Targets[0].BootMedia.Released)
				require.Equal(t, []string{"delete"}, d.calls)
				d.err = nil

				for range 3 {
					current = mediaStep(t, r, op.Name)
				}

				require.Empty(t, current.Finalizers)
				require.True(t, current.Status.Targets[0].BootMedia.Released)
				require.Equal(t, []string{"delete", "delete", "release"}, d.calls)
			})
		}
	}
}

func TestVirtualMediaDeletionUsesSnapshot(t *testing.T) {
	r, d, m, op := mediaFixture(t)
	for range 4 {
		mediaStep(t, r, op.Name)
	}

	require.NoError(t, r.Delete(t.Context(), m))

	var latest v1alpha3.MachineOperation
	require.NoError(t, r.Get(t.Context(), client.ObjectKeyFromObject(op), &latest))
	require.NoError(t, r.Delete(t.Context(), &latest))
	mediaStep(t, r, op.Name)

	expectedNetboot := m.Spec.Netboot().DeepCopy()
	expectedNetboot.Redfish.CertFingerprint = "fp"
	require.Equal(t, expectedNetboot, d.seen.Spec.Netboot())
	require.Equal(t, "fp", d.seen.Status.Redfish.CertFingerprint)
	mediaStep(t, r, op.Name)
	mediaStep(t, r, op.Name)
	_, err := r.Reconcile(t.Context(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	require.True(t, apierrors.IsNotFound(r.Get(t.Context(), client.ObjectKeyFromObject(op), &latest)))
}

func TestVirtualMediaSnapshotTrustsSpecFingerprintOnly(t *testing.T) {
	r, _, m, op := mediaFixture(t)
	m.Spec.Netboot().Redfish.CertFingerprint = "spec-fp"
	m.Status.Redfish = &v1alpha3.RedfishStatus{CertFingerprint: "status-fp"}
	require.NoError(t, r.Update(t.Context(), m))

	current := mediaStep(t, r, op.Name)
	require.Equal(t, "spec-fp", current.Status.Targets[0].BootMedia.Netboot.Redfish.CertFingerprint)
	require.Equal(t, "spec-fp", current.Status.Targets[0].BootMedia.CertFingerprint)
}

func TestLegacyMediaMachineWithoutNetbootFailsCleanupCleanly(t *testing.T) {
	r, _, _, _ := mediaFixture(t)
	r.PowerClients = &RedfishPowerClientFactory{Reader: r.Client, Pool: redfish.NewPool()}

	target := v1alpha3.MachineOperationTargetStatus{
		MachineRef: "legacy-machine",
		BootMedia: &v1alpha3.MachineOperationBootMediaStatus{
			ID:              "legacy-id",
			Phase:           "Mounting",
			CertFingerprint: "legacy-fp",
		},
	}

	machine := mediaMachine(target)
	require.Nil(t, machine.Spec.Netboot())
	require.Equal(t, "legacy-fp", machine.Status.Redfish.CertFingerprint)

	err := r.cleanupMedia(t.Context(), target, false)
	require.ErrorContains(t, err, "machine legacy-machine has no Redfish config")
}

func TestVirtualMediaTerminalConflictAndCallbackMerge(t *testing.T) {
	r, _, _, op := mediaFixture(t)
	current := mediaStep(t, r, op.Name)
	target := current.Status.Targets[0]
	stale := target
	b := *stale.BootMedia
	stale.BootMedia = &b
	current.Status.Targets[0].BootMedia.ImageWritten = true
	current.Status.Targets[0].BootMedia.RebootRequestedAt = ptrTo(fixedNow())
	current.Status.Targets[0].Conditions = []metav1.Condition{{Type: v1alpha3.MachineOperationConditionCloudInitDone, Status: metav1.ConditionTrue, Reason: "Succeeded"}}
	other := v1alpha3.MachineOperationTargetStatus{MachineRef: "another-machine", Phase: v1alpha3.OperationPhaseInProgress}
	current.Status.Targets = append(current.Status.Targets, other)
	require.NoError(t, r.Status().Update(t.Context(), current))

	stale.Phase = v1alpha3.OperationPhaseFailed
	require.NoError(t, r.applyTargetChange(t.Context(), op, targetChange{target: stale}))
	require.NoError(t, r.Get(t.Context(), client.ObjectKeyFromObject(op), current))
	require.True(t, current.Status.Targets[0].BootMedia.ImageWritten)
	require.NotNil(t, current.Status.Targets[0].BootMedia.RebootRequestedAt)
	require.True(t, current.Status.Targets[0].BootMedia.RebootRequestedAt.Equal(ptrTo(fixedNow())))
	require.True(t, apimeta.IsStatusConditionTrue(current.Status.Targets[0].Conditions, v1alpha3.MachineOperationConditionCloudInitDone))
	require.Nil(t, current.Status.Targets[1].BootMedia)
	require.Empty(t, current.Status.Targets[1].Conditions)
	keys, err := r.operationConflictKeys(t.Context(), current)
	require.NoError(t, err)
	require.Contains(t, keys, "redfish:https://bmc.example.com")
	require.Contains(t, keys, "machine:media-machine")
	require.NotContains(t, keys, "machine:another-machine")
}

func TestConflictingOperationsMediaPriority(t *testing.T) {
	for _, tc := range []struct {
		name          string
		olderMedia    bool
		newerMedia    bool
		released      bool
		sameTimestamp bool
		winner        int
	}{
		{name: "newer media owner", newerMedia: true, winner: 1},
		{name: "newer released media with unconfirmed boot", newerMedia: true, released: true, winner: 1},
		{name: "older media owner", olderMedia: true},
		{name: "both retain media", olderMedia: true, newerMedia: true},
		{name: "neither retains media"},
		{name: "media priority before name", newerMedia: true, sameTimestamp: true, winner: 1},
		{name: "both retain media name tie-break", olderMedia: true, newerMedia: true, sameTimestamp: true},
		{name: "neither retains media name tie-break", sameTimestamp: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			machine := testBareMetalMachine("machine", "rack-a")

			ops := []*v1alpha3.MachineOperation{
				testOperation("op-z", v1alpha3.OperationHostReplace),
				testOperation("op-a", v1alpha3.OperationHostReplace),
			}
			if tc.sameTimestamp {
				ops[0].Name, ops[1].Name = "op-a", "op-z"
			} else {
				ops[0].CreationTimestamp = metav1.NewTime(fixedNow().Add(-time.Minute))
			}

			for i, retainsMedia := range []bool{tc.olderMedia, tc.newerMedia} {
				ops[i].Spec.MachineRef = machine.Name
				ops[i].Status.Phase = v1alpha3.OperationPhaseInProgress

				ops[i].Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
					MachineRef: machine.Name, Phase: v1alpha3.OperationPhaseInProgress,
				}}
				if retainsMedia {
					ops[i].Status.Targets[0].BootMedia = &v1alpha3.MachineOperationBootMediaStatus{
						Netboot: machine.Spec.Netboot().DeepCopy(), Released: tc.released, ImageWritten: tc.released,
					}
				}
			}

			c := fake.NewClientBuilder().WithScheme(testScheme(t)).WithObjects(machine, ops[0], ops[1]).Build()

			r := testReconciler(c, nil, "rack-a")
			for i, op := range ops {
				blocker, err := r.olderConflictingOperation(t.Context(), op)
				require.NoError(t, err)

				if i == tc.winner {
					require.Empty(t, blocker, "winning operation must not wait")
				} else {
					require.Equal(t, ops[tc.winner].Name, blocker, "only the losing operation must wait")
				}
			}
		})
	}
}

func TestVirtualMediaConflictAfterRedfishURLChangeAllowsInstallTimeout(t *testing.T) {
	r, d, machine, op := mediaFixture(t)

	var current *v1alpha3.MachineOperation
	for range 10 {
		current = mediaStep(t, r, op.Name)
	}

	require.Equal(t, "Installing", current.Status.Targets[0].BootMedia.Phase)

	otherMachine := testBareMetalMachine("other-machine", "rack-a")
	otherMachine.Spec.Netboot().Redfish.URL = "https://other-bmc.example.com"
	older := testOperation("older-op", v1alpha3.OperationHostPowerOff)
	older.CreationTimestamp = metav1.NewTime(op.CreationTimestamp.Add(-time.Minute))
	older.Spec.MachineRef = otherMachine.Name
	older.Status.Phase = v1alpha3.OperationPhaseInProgress
	older.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef: otherMachine.Name, Phase: v1alpha3.OperationPhaseInProgress,
	}}
	require.NoError(t, r.Create(t.Context(), otherMachine))
	require.NoError(t, r.Create(t.Context(), older))

	for _, candidate := range []*v1alpha3.MachineOperation{older, current} {
		blocker, err := r.olderConflictingOperation(t.Context(), candidate)
		require.NoError(t, err)
		require.Empty(t, blocker)
	}

	otherMachine.Spec.Netboot().Redfish.URL = machine.Spec.Netboot().Redfish.URL + "/"
	require.NoError(t, r.Update(t.Context(), otherMachine))

	callsBefore := slices.Clone(d.calls)
	waiting := mediaStep(t, r, older.Name)
	require.Equal(t, v1alpha3.OperationPhasePending, waiting.Status.Phase)
	require.Contains(t, waiting.Status.Message, op.Name)
	require.Equal(t, older.Status.Targets, waiting.Status.Targets)
	require.Equal(t, callsBefore, d.calls)

	r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(r.mediaInstallTimeout())) }
	current = mediaStep(t, r, op.Name)
	require.Equal(t, v1alpha3.OperationPhaseFailed, current.Status.Phase)
	require.Equal(t, v1alpha3.OperationPhaseFailed, current.Status.Targets[0].Phase)
	require.Contains(t, current.Status.Targets[0].Message, reasonTimedOut)
	require.True(t, hasOutstandingMedia(current))
	require.Equal(t, callsBefore, d.calls)
}

func TestVirtualMediaMergeCallbackFields(t *testing.T) {
	cloudInit := metav1.Condition{
		Type: v1alpha3.MachineOperationConditionCloudInitDone, Status: metav1.ConditionTrue,
		Reason: "Succeeded", LastTransitionTime: fixedNow(),
	}
	latest := v1alpha3.MachineOperationTargetStatus{
		Message: "not callback-owned",
		BootMedia: &v1alpha3.MachineOperationBootMediaStatus{
			ID: "a", Phase: "Installing", ImageWritten: true, LoaderStartedAt: ptrTo(fixedNow()),
			RebootRequestedAt: ptrTo(metav1.NewTime(fixedNow().Add(time.Minute))),
			Cleaned:           true, StagedDeleted: true, Released: true, Abandoned: true,
		},
		Conditions: []metav1.Condition{
			cloudInit,
			{Type: v1alpha3.MachineOperationConditionBootImageWritten, Status: metav1.ConditionTrue},
			{Type: v1alpha3.MachineOperationConditionBootLoaderDownloaded, Status: metav1.ConditionTrue},
		},
	}
	updated := v1alpha3.MachineOperationTargetStatus{
		Message: "controller message",
		BootMedia: &v1alpha3.MachineOperationBootMediaStatus{
			ID: "a", Phase: "Installed", PhaseStartedAt: ptrTo(fixedNow()), CleanedAt: ptrTo(fixedNow()),
		},
		Conditions: []metav1.Condition{{Type: "ControllerCondition", Status: metav1.ConditionTrue}},
	}
	want := updated.DeepCopy()
	want.BootMedia.ImageWritten = true
	want.BootMedia.LoaderStartedAt = latest.BootMedia.LoaderStartedAt.DeepCopy()
	want.BootMedia.RebootRequestedAt = latest.BootMedia.RebootRequestedAt.DeepCopy()
	want.BootMedia.Cleaned = true
	want.BootMedia.StagedDeleted = true
	want.BootMedia.Released = true
	want.BootMedia.Abandoned = true
	want.Conditions = append(want.Conditions, cloudInit)

	mergeMediaCallbacks(&updated, latest)
	require.Equal(t, *want, updated)
	require.NotSame(t, latest.BootMedia.LoaderStartedAt, updated.BootMedia.LoaderStartedAt)
	require.NotSame(t, latest.BootMedia.RebootRequestedAt, updated.BootMedia.RebootRequestedAt)

	mergeMediaCallbacks(&updated, v1alpha3.MachineOperationTargetStatus{
		BootMedia: &v1alpha3.MachineOperationBootMediaStatus{ID: "a"},
	})
	require.Equal(t, *want, updated, "missing callback values must not clear saved progress")
}

func TestVirtualMediaMergeRequiresMatchingMedia(t *testing.T) {
	for _, tt := range []struct {
		name    string
		updated *v1alpha3.MachineOperationBootMediaStatus
		latest  *v1alpha3.MachineOperationBootMediaStatus
	}{
		{name: "missing updated media", latest: &v1alpha3.MachineOperationBootMediaStatus{ID: "a", ImageWritten: true}},
		{name: "missing latest media", updated: &v1alpha3.MachineOperationBootMediaStatus{ID: "a"}},
		{name: "different IDs", updated: &v1alpha3.MachineOperationBootMediaStatus{ID: "a"}, latest: &v1alpha3.MachineOperationBootMediaStatus{ID: "b", ImageWritten: true}},
	} {
		t.Run(tt.name, func(t *testing.T) {
			updated := v1alpha3.MachineOperationTargetStatus{BootMedia: tt.updated}
			want := updated.DeepCopy()
			latest := v1alpha3.MachineOperationTargetStatus{
				BootMedia: tt.latest,
				Conditions: []metav1.Condition{{
					Type: v1alpha3.MachineOperationConditionCloudInitDone, Status: metav1.ConditionTrue,
				}},
			}
			mergeMediaCallbacks(&updated, latest)
			require.Equal(t, *want, updated)
		})
	}
}

func TestVirtualMediaCleanupRequiresDeclaredMachine(t *testing.T) {
	r, driver, _, op := mediaFixture(t)
	current := mediaInstalling(t, r, op.Name)
	current.Status.Targets[0].MachineRef = "other-machine"
	current.Status.Phase = v1alpha3.OperationPhaseFailed
	require.NoError(t, r.Status().Update(t.Context(), current))

	driver.calls = nil
	current = mediaStep(t, r, op.Name)
	require.Empty(t, driver.calls)
	require.False(t, current.Status.Targets[0].BootMedia.Cleaned)
	require.Contains(t, current.Finalizers, mediaFinalizer)
}

func TestVirtualMediaCleanupAfterKindChange(t *testing.T) {
	r, d, _, op := mediaFixture(t)
	current := mediaInstalling(t, r, op.Name)
	d.calls = nil
	current.Spec.OperationKind = v1alpha3.OperationHostPowerOff
	require.NoError(t, r.Update(t.Context(), current))

	current = mediaStep(t, r, op.Name)
	require.Equal(t, v1alpha3.OperationPhaseFailed, current.Status.Phase)
	require.Contains(t, current.Status.Targets[0].Message, reasonUnsupportedTarget)
	require.Empty(t, d.calls)

	for range 4 {
		current = mediaStep(t, r, op.Name)
	}

	require.Equal(t, []string{"cleanup", "delete", "release"}, d.calls)
	require.True(t, current.Status.Targets[0].BootMedia.Released)
	require.NotContains(t, current.Finalizers, mediaFinalizer)
}

func TestVirtualMediaCleanupAfterChangeToAgentOperation(t *testing.T) {
	for _, state := range []string{"active", "terminal", "deleting"} {
		t.Run(state, func(t *testing.T) {
			r, d, machine, op := mediaFixture(t)
			current := mediaInstalling(t, r, op.Name)
			d.calls = nil
			current.Spec.OperationKind = v1alpha3.OperationNodeReboot
			require.NoError(t, r.Update(t.Context(), current))

			current.Status.Targets[0].BootMedia.LoaderStartedAt = ptrTo(fixedNow())
			if state == "terminal" {
				current.Status.Phase = v1alpha3.OperationPhaseComplete
			}

			require.NoError(t, r.Status().Update(t.Context(), current))

			if state == "deleting" {
				require.NoError(t, r.Delete(t.Context(), current))
				require.NoError(t, r.Get(t.Context(), client.ObjectKeyFromObject(op), current))
			}

			require.True(t, shouldReconcile(current))
			phase := current.Status.Phase

			mediaStep(t, r, op.Name)
			current = mediaStep(t, r, op.Name)
			require.True(t, current.Status.Targets[0].BootMedia.StagedDeleted)

			// Wait for the running installer before unblocking another operation.
			result, err := r.Reconcile(t.Context(), ctrl.Request{NamespacedName: client.ObjectKeyFromObject(op)})
			require.NoError(t, err)
			require.Positive(t, result.RequeueAfter)

			next := testOperation("next", v1alpha3.OperationHostPowerOff)
			next.Spec.MachineRef = machine.Name
			blocker, err := r.olderConflictingOperation(t.Context(), next)
			require.NoError(t, err)
			require.Equal(t, op.Name, blocker)

			r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(r.mediaInstallTimeout())) }
			mediaStep(t, r, op.Name)
			current = mediaStep(t, r, op.Name)
			require.Equal(t, []string{"cleanup", "delete", "release"}, d.calls)
			require.Equal(t, phase, current.Status.Phase)
			require.True(t, current.Status.Targets[0].BootMedia.Released)
			require.True(t, shouldReconcile(current), "finalizer removal must survive a restart")
			reconcileOnce(t, r, op.Name)

			err = r.Get(t.Context(), client.ObjectKeyFromObject(op), current)
			if state == "deleting" {
				require.True(t, apierrors.IsNotFound(err))
			} else {
				require.NoError(t, err)
				require.NotContains(t, current.Finalizers, mediaFinalizer)
				require.False(t, shouldReconcile(current))
			}

			blocker, err = r.olderConflictingOperation(t.Context(), next)
			require.NoError(t, err)
			require.Empty(t, blocker)
		})
	}
}

func TestVirtualMediaCleanupRequiresFinalizerAfterKindChange(t *testing.T) {
	r, d, machine, op := mediaFixture(t)
	current := mediaInstalling(t, r, op.Name)
	d.calls = nil
	current.Spec.OperationKind = v1alpha3.OperationNodeReboot
	current.Finalizers = []string{"example.com/unrelated"}
	require.NoError(t, r.Update(t.Context(), current))
	current.Status.Phase = v1alpha3.OperationPhaseFailed
	require.NoError(t, r.Status().Update(t.Context(), current))

	require.False(t, shouldReconcile(current))
	current = mediaStep(t, r, op.Name)
	require.False(t, current.Status.Targets[0].BootMedia.Cleaned)
	require.Empty(t, d.calls)

	next := testOperation("next", v1alpha3.OperationHostPowerOff)
	next.Spec.MachineRef = machine.Name
	blocker, err := r.olderConflictingOperation(t.Context(), next)
	require.NoError(t, err)
	require.Empty(t, blocker)
}

func TestVirtualMediaCleanupFailureKeepsOwnership(t *testing.T) {
	r, d, _, op := mediaFixture(t)

	var current *v1alpha3.MachineOperation
	for range 3 {
		current = mediaStep(t, r, op.Name)
	}

	current.Status.Targets[0].BootMedia.ImageWritten = true
	require.NoError(t, r.Status().Update(t.Context(), current))

	d.err = errors.New("cleanup unavailable")
	_, err := r.Reconcile(t.Context(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.ErrorContains(t, err, "cleanup unavailable")
	require.NoError(t, r.Get(t.Context(), client.ObjectKeyFromObject(op), current))
	require.False(t, current.Status.Targets[0].BootMedia.Cleaned)
	require.Contains(t, current.Finalizers, mediaFinalizer)
	require.True(t, hasOutstandingMedia(current))

	d.err = nil
	current = mediaStep(t, r, op.Name)
	require.True(t, current.Status.Targets[0].BootMedia.Cleaned)
}

type mediaTestClients map[string]*mediaTestDriver

func (clients mediaTestClients) ForMachine(ctx context.Context, machine *v1alpha3.Machine) (PowerClient, error) {
	return clients[machine.Name].ForMachine(ctx, machine)
}

func TestVirtualMediaCleanupFailureDoesNotBlockOtherTargets(t *testing.T) {
	for _, action := range []string{"cleanup", "delete"} {
		t.Run(action, func(t *testing.T) {
			r, d, m, op := mediaFixture(t)
			current := mediaInstalling(t, r, op.Name)
			second := m.DeepCopy()
			second.Name = "second-machine"
			second.UID = "second-uid"
			second.ResourceVersion = ""
			second.Spec.Netboot().Redfish.URL = "https://second-bmc.example.com"
			require.NoError(t, r.Create(t.Context(), second))

			current.Status.Targets[0].BootMedia.ImageWritten = true
			current.Status.Targets[0].BootMedia.LoaderStartedAt = ptrTo(fixedNow())
			healthy := current.Status.Targets[0].DeepCopy()
			healthy.MachineRef = second.Name
			healthy.BootMedia.ID = strings.Repeat("b", 32)
			healthy.BootMedia.MachineUID = second.UID
			healthy.BootMedia.NodeName = second.Name
			healthy.BootMedia.Netboot = second.Spec.Netboot().DeepCopy()
			healthy.BootMedia.SourceName = "ub-" + healthy.BootMedia.ID + ".iso"

			otherOp := testOperation("second-operation", v1alpha3.OperationHostReplace)
			otherOp.Spec.MachineRef = second.Name
			otherOp.Finalizers = []string{mediaFinalizer}
			otherOp.Status.Phase = v1alpha3.OperationPhaseInProgress
			otherOp.Status.Targets = []v1alpha3.MachineOperationTargetStatus{*healthy}
			require.NoError(t, r.Create(t.Context(), otherOp))

			if action == "delete" {
				current.Status.Targets[0].BootMedia.Cleaned = true
				current.Status.Targets[0].BootMedia.CleanedAt = ptrTo(fixedNow())
			}

			require.NoError(t, r.Status().Update(t.Context(), current))
			failedTarget := current.Status.Targets[0].DeepCopy()
			cleanupErr := errors.New("BMC unavailable")
			d.err = cleanupErr
			d.calls = nil
			healthyDriver := &mediaTestDriver{c: r.Client, opName: otherOp.Name, supported: true}
			r.PowerClients = mediaTestClients{m.Name: d, second.Name: healthyDriver}
			r.BootMedia = healthyDriver

			for attempt := range 4 {
				_, err := r.Reconcile(t.Context(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
				require.ErrorIs(t, err, cleanupErr, "failed cleanup must be retried")
				require.ErrorContains(t, err, m.Name)
				require.NoError(t, r.Get(t.Context(), client.ObjectKeyFromObject(op), current))
				require.Equal(t, *failedTarget, current.Status.Targets[0], "failed target must not advance or lose ownership")
				require.True(t, outstandingMedia(current.Status.Targets[0]))
				require.Contains(t, current.Finalizers, mediaFinalizer)
				otherOp = mediaStep(t, r, otherOp.Name)
				other := otherOp.Status.Targets[0]
				require.True(t, other.BootMedia.Cleaned)
				require.NotNil(t, other.BootMedia.CleanedAt)
				require.True(t, other.BootMedia.CleanedAt.Equal(ptrTo(fixedNow())))

				if attempt == 0 {
					otherOp.Status.Targets[0].BootMedia.RebootRequestedAt = ptrTo(fixedNow())
					require.NoError(t, r.Status().Update(t.Context(), otherOp))
				} else {
					require.True(t, other.BootMedia.StagedDeleted)
				}

				if attempt >= 2 {
					require.True(t, other.BootMedia.Released)
				}
			}

			require.Equal(t, []string{action, action, action, action}, d.calls)
			require.Equal(t, []string{"cleanup", "delete", "release"}, healthyDriver.calls)

			q := &StatusQueue{Client: r.Client, Site: r.Site}
			require.NoError(t, q.flushOperationCondition(t.Context(), second.Name, v1alpha3.MachineOperationConditionCloudInitDone, metav1.ConditionTrue, "Succeeded", "booted"))
			require.NoError(t, r.Create(t.Context(), &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: second.Name}}))
			_, err := r.Reconcile(t.Context(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
			require.ErrorIs(t, err, cleanupErr)
			require.NoError(t, r.Get(t.Context(), client.ObjectKeyFromObject(op), current))
			otherOp = mediaStep(t, r, otherOp.Name)
			require.NotContains(t, otherOp.Finalizers, mediaFinalizer)
			otherOp = mediaStep(t, r, otherOp.Name)
			require.Equal(t, v1alpha3.OperationPhaseComplete, otherOp.Status.Targets[0].Phase)
			require.False(t, outstandingMedia(otherOp.Status.Targets[0]))
			require.Equal(t, *failedTarget, current.Status.Targets[0])
			require.Contains(t, current.Finalizers, mediaFinalizer)
		})
	}
}

func TestVirtualMediaPrepareFailureHasNoBMCleanup(t *testing.T) {
	r, d, _, op := mediaFixture(t)
	mediaStep(t, r, op.Name)

	d.err = errors.New("invalid image")

	var current *v1alpha3.MachineOperation
	for range r.maxAttempts() + 1 {
		current = mediaStep(t, r, op.Name)
	}

	require.Equal(t, v1alpha3.OperationPhaseFailed, current.Status.Phase)

	d.err = nil
	current = mediaStep(t, r, op.Name)
	require.True(t, current.Status.Targets[0].BootMedia.Cleaned)
	mediaStep(t, r, op.Name)
	require.NotContains(t, d.calls, "cleanup")
	require.NotContains(t, d.calls, "ForceOff")
	require.Contains(t, d.calls, "release")
}

func TestVirtualMediaCloudInitIsTargetScoped(t *testing.T) {
	r, _, m, op := mediaFixture(t)
	current := mediaStep(t, r, op.Name)
	current.Status.Targets[0].BootMedia.ImageWritten = true
	current.Status.Targets[0].BootMedia.Cleaned = true
	current.Status.Targets[0].BootMedia.RebootRequestedAt = ptrTo(fixedNow())
	current.Status.Targets = append(current.Status.Targets, v1alpha3.MachineOperationTargetStatus{
		MachineRef: "second", Phase: v1alpha3.OperationPhaseInProgress,
		BootMedia: &v1alpha3.MachineOperationBootMediaStatus{ID: "second", ImageWritten: true, Cleaned: true},
	})
	require.NoError(t, r.Status().Update(t.Context(), current))
	q := &StatusQueue{Client: r.Client, Site: r.Site}
	require.NoError(t, q.flushOperationCondition(t.Context(), m.Name, v1alpha3.MachineOperationConditionCloudInitDone, metav1.ConditionTrue, "Succeeded", "done"))
	require.NoError(t, r.Get(t.Context(), client.ObjectKeyFromObject(op), current))
	require.True(t, apimeta.IsStatusConditionTrue(current.Status.Targets[0].Conditions, v1alpha3.MachineOperationConditionCloudInitDone))
	require.Empty(t, current.Status.Targets[1].Conditions)
	require.False(t, apimeta.IsStatusConditionTrue(current.Status.Conditions, v1alpha3.MachineOperationConditionCloudInitDone))
}

func TestVirtualMediaCapabilityIsRandomAndDurable(t *testing.T) {
	ids := map[string]bool{}

	for range 8 {
		// Identical public inputs must not produce the same capability.
		r, d, _, op := mediaFixture(t)
		current := mediaStep(t, r, op.Name)
		id := current.Status.Targets[0].BootMedia.ID
		bytes, err := hex.DecodeString(id)
		require.NoError(t, err)
		require.Len(t, bytes, 16)
		require.Equal(t, strings.ToLower(id), id)
		require.False(t, ids[id])
		ids[id] = true

		require.Empty(t, d.calls)
		restarted := testReconciler(r.Client, d, "rack-a")
		restarted.BootMedia = d
		current = mediaStep(t, restarted, op.Name)
		require.Equal(t, id, current.Status.Targets[0].BootMedia.ID)
		require.Equal(t, "ub-"+id+".iso", current.Status.Targets[0].BootMedia.SourceName)
	}
}

func TestVirtualMediaReleaseFailureDoesNotRepeatBMCCleanup(t *testing.T) {
	r, d, _, op := mediaFixture(t)
	for range 3 {
		mediaStep(t, r, op.Name)
	}

	var current v1alpha3.MachineOperation
	require.NoError(t, r.Get(t.Context(), client.ObjectKeyFromObject(op), &current))
	current.Status.Targets[0].BootMedia.ImageWritten = true
	require.NoError(t, r.Status().Update(t.Context(), &current))
	mediaStep(t, r, op.Name)
	mediaStep(t, r, op.Name)
	require.NoError(t, r.Get(t.Context(), client.ObjectKeyFromObject(op), &current))
	current.Status.Targets[0].BootMedia.RebootRequestedAt = ptrTo(fixedNow())
	require.NoError(t, r.Status().Update(t.Context(), &current))

	d.err = errors.New("local release failed")
	_, err := r.Reconcile(t.Context(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.ErrorContains(t, err, "local release failed")
	require.NoError(t, r.Get(t.Context(), client.ObjectKeyFromObject(op), &current))
	require.True(t, current.Status.Targets[0].BootMedia.Cleaned)
	require.False(t, current.Status.Targets[0].BootMedia.Released)
	require.Contains(t, current.Finalizers, mediaFinalizer)

	d.err = nil
	r = testReconciler(r.Client, d, "rack-a")
	r.BootMedia = d
	mediaStep(t, r, op.Name)
	require.Equal(t, []string{"prepare", "stage", "cleanup", "delete", "release", "release"}, d.calls)
}

func TestVirtualMediaPhaseDeadlineWithoutReadiness(t *testing.T) {
	r, _, _, op := mediaFixture(t)
	mediaStep(t, r, op.Name)
	r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(r.powerActionTimeout())) }
	current := mediaStep(t, r, op.Name)
	require.Equal(t, v1alpha3.OperationPhaseFailed, current.Status.Phase)
	require.Contains(t, current.Status.Targets[0].Message, "progress timed out")
}

func TestVirtualMediaReadinessGraceSurvivesRestart(t *testing.T) {
	for _, recover := range []bool{false, true} {
		t.Run(map[bool]string{false: "bounded", true: "recovers"}[recover], func(t *testing.T) {
			r, d, _, op := mediaFixture(t)
			mediaStep(t, r, op.Name)
			mediaStep(t, r, op.Name)

			d.err = redfish.ErrNotReady
			current := mediaStep(t, r, op.Name)
			started := current.Status.Targets[0].BootMedia.ReadinessStartedAt
			require.NotNil(t, started)

			for _, elapsed := range []time.Duration{6 * time.Minute, 9 * time.Minute} {
				r = testReconciler(r.Client, d, "rack-a")
				r.BootMedia = d
				r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(elapsed)) }
				current = mediaStep(t, r, op.Name)
				require.Equal(t, v1alpha3.OperationPhaseInProgress, current.Status.Phase)
				require.Equal(t, started, current.Status.Targets[0].BootMedia.ReadinessStartedAt)
				require.Zero(t, current.Status.Targets[0].Attempts)
			}

			if recover {
				d.err = nil
				current = mediaStep(t, r, op.Name)
				require.Equal(t, "PoweringOff", current.Status.Targets[0].BootMedia.Phase)
				require.Nil(t, current.Status.Targets[0].BootMedia.ReadinessStartedAt)
			} else {
				r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(mediaReadinessGrace)) }
				current = mediaStep(t, r, op.Name)
				require.Equal(t, v1alpha3.OperationPhaseFailed, current.Status.Phase)
				require.Zero(t, current.Status.Targets[0].Attempts)
			}
		})
	}
}

func TestVirtualMediaRealProviderCallbackAndPartialCleanup(t *testing.T) {
	r, d, m, op := mediaFixture(t)
	cache := netboot.NewOCICache(t.TempDir())
	digest := strings.Repeat("a", 64)
	ref := "test/netboot@sha256:" + digest

	files := map[string]string{
		"metadata.yaml": "mediaFormat: unbounded-uefi-v1\nmediaShim: shimx64.efi\nmediaGrub: grubx64.efi\n",
		"shimx64.efi":   "shim", "grubx64.efi": "grub",
		"grub/grub.cfg.tmpl": "config {{.MediaCallbackURL}}",
	}
	for name, data := range files {
		path := filepath.Join(cache.CacheDir, "oci", "sha256_"+digest, "amd64", "disk", name)
		require.NoError(t, os.MkdirAll(filepath.Dir(path), 0o700))
		require.NoError(t, os.WriteFile(path, []byte(data), 0o600))
	}

	cache.SetDigestForArchitecture(ref, "amd64", "sha256:"+digest)
	m.Spec.Netboot().NetbootImage = ref
	m.Spec.Netboot().Image = "test/disk@sha256:" + strings.Repeat("b", 64)
	m.Spec.Netboot().DHCPLeases = []v1alpha3.DHCPLease{{MAC: "02:11:22:33:44:55", IPv4: "192.0.2.20", SubnetMask: "255.255.255.0", Gateway: "192.0.2.1"}}
	require.NoError(t, r.Update(t.Context(), m))
	p := &netboot.MediaProvider{Site: r.Site, Client: r.Client, CacheDir: cache.CacheDir, TFTPServer: "192.0.2.2", Resolver: &netboot.FileResolver{Cache: cache, Reader: r.Client, ServeURL: "http://192.0.2.2:8080"}}
	builds := 0
	p.Run = func(_ context.Context, command string, args ...string) error {
		if command == "xorriso" {
			builds++

			for i, arg := range args {
				if arg == "-o" {
					return os.WriteFile(args[i+1], []byte("iso"), 0o600)
				}
			}
		}

		return nil
	}
	r.BootMedia = p
	current := mediaStep(t, r, op.Name)
	id := current.Status.Targets[0].BootMedia.ID

	require.Empty(t, d.calls)
	current = mediaStep(t, r, op.Name)
	require.Equal(t, "Staging", current.Status.Targets[0].BootMedia.Phase)
	require.Equal(t, 1, builds)
	f, err := p.OpenISO(t.Context(), current.Status.Targets[0].BootMedia.SourceName)
	require.NoError(t, err)
	require.NoError(t, f.Close())

	for range 8 {
		current = mediaStep(t, r, op.Name)
	}

	require.Equal(t, "Installing", current.Status.Targets[0].BootMedia.Phase)

	request := func(method, action string) int {
		req := httptest.NewRequest(method, "/bootmedia/"+id+"/"+action, nil)
		req.RemoteAddr = "192.0.2.20:4567"
		w := httptest.NewRecorder()
		p.ServeHTTP(w, req)

		return w.Code
	}
	require.Equal(t, http.StatusServiceUnavailable, request(http.MethodGet, "ready"))
	require.Equal(t, http.StatusOK, request(http.MethodPost, "complete"))

	d.err = errors.New("unmount temporarily unavailable")
	_, err = r.Reconcile(t.Context(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.Error(t, err)
	require.Equal(t, http.StatusServiceUnavailable, request(http.MethodGet, "ready"))

	d.err = nil
	current = mediaStep(t, r, op.Name)
	require.True(t, current.Status.Targets[0].BootMedia.Cleaned)
	require.False(t, current.Status.Targets[0].BootMedia.Released)
	require.False(t, current.Status.IsTerminal())
	require.Equal(t, http.StatusOK, request(http.MethodGet, "ready"))
	require.FileExists(t, filepath.Join(p.CacheDir, "bootmedia", id, "bootstrap.iso"))

	d.err = errors.New("rack delete temporarily unavailable")
	_, err = r.Reconcile(t.Context(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.ErrorContains(t, err, "rack delete")
	require.Equal(t, http.StatusOK, request(http.MethodGet, "ready"))
	require.NoError(t, r.Get(t.Context(), client.ObjectKeyFromObject(op), current))
	require.NotNil(t, current.Status.Targets[0].BootMedia.RebootRequestedAt)
	require.True(t, current.Status.Targets[0].BootMedia.Cleaned)
	require.False(t, current.Status.Targets[0].BootMedia.StagedDeleted)
	require.True(t, hasOutstandingMedia(current))

	d.err = nil
	// Restart between persisted cleanup and local file release.
	r = testReconciler(r.Client, d, "rack-a")
	r.BootMedia = p
	current = mediaStep(t, r, op.Name)
	require.True(t, current.Status.Targets[0].BootMedia.StagedDeleted)
	current = mediaStep(t, r, op.Name)
	require.True(t, current.Status.Targets[0].BootMedia.Released)
	require.NoDirExists(t, filepath.Join(p.CacheDir, "bootmedia", id))
	require.Equal(t, http.StatusOK, request(http.MethodGet, "ready"))
	mediaStep(t, r, op.Name)
	current = mediaStep(t, r, op.Name)
	require.Equal(t, v1alpha3.OperationStageWaitingCloudInit, current.Status.Targets[0].Stage)
	require.Equal(t, http.StatusOK, request(http.MethodGet, "ready"))

	q := &StatusQueue{Client: r.Client, Site: r.Site}
	require.NoError(t, q.flushOperationCondition(t.Context(), m.Name, v1alpha3.MachineOperationConditionCloudInitDone, metav1.ConditionTrue, "Succeeded", "done"))
	require.NoError(t, r.Create(t.Context(), &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: m.Name}}))
	mediaStep(t, r, op.Name)
	current = mediaStep(t, r, op.Name)
	require.True(t, current.Status.IsTerminal())
	require.Equal(t, http.StatusOK, request(http.MethodGet, "ready"))
}

func TestVirtualMediaLongInstallAndLateHandoff(t *testing.T) {
	r, d, _, op := mediaFixture(t)
	current := mediaInstalling(t, r, op.Name)
	current.Status.Targets[0].BootMedia.LoaderStartedAt = ptrTo(fixedNow())
	require.NoError(t, r.Status().Update(t.Context(), current))

	r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(30 * time.Minute)) }
	current = mediaStep(t, r, op.Name)
	require.Equal(t, v1alpha3.OperationPhaseInProgress, current.Status.Phase)

	r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(time.Hour)) }
	current = mediaStep(t, r, op.Name)
	require.Equal(t, v1alpha3.OperationPhaseFailed, current.Status.Phase)
	current = mediaStep(t, r, op.Name)
	require.True(t, current.Status.Targets[0].BootMedia.Cleaned)
	current = mediaStep(t, r, op.Name)
	require.True(t, current.Status.Targets[0].BootMedia.StagedDeleted)
	current = mediaStep(t, r, op.Name)
	require.False(t, current.Status.Targets[0].BootMedia.Released)
	require.Contains(t, current.Finalizers, mediaFinalizer)
	require.NotContains(t, d.calls, "release")
	// A late installer handoff must not revive the failed operation.
	current.Status.Targets[0].BootMedia.ImageWritten = true
	current.Status.Targets[0].BootMedia.RebootRequestedAt = ptrTo(r.now())
	require.NoError(t, r.Status().Update(t.Context(), current))
	current = mediaStep(t, r, op.Name)
	require.True(t, current.Status.Targets[0].BootMedia.Released)
	require.Equal(t, v1alpha3.OperationPhaseFailed, current.Status.Phase)
}

func TestVirtualMediaCloudInitAllowsSlowFirmwarePOST(t *testing.T) {
	r, _, _, op := mediaFixture(t)
	current := mediaStep(t, r, op.Name)
	target := current.Status.Targets[0]
	target.BootMedia.Cleaned = true
	target.BootMedia.CleanedAt = ptrTo(fixedNow())
	target.BootMedia.ImageWritten = true
	reboot := fixedNow()
	target.BootMedia.RebootRequestedAt = &reboot

	// Large GPU servers can spend most of ten minutes in POST before cloud-init
	// reports anything.
	change := r.advanceMediaInstalled(t.Context(), target, metav1.NewTime(reboot.Add(10*time.Minute)))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, change.target.Phase)
	require.Equal(t, v1alpha3.OperationStageWaitingCloudInit, change.target.Stage)

	change.target.Conditions = []metav1.Condition{{
		Type: v1alpha3.MachineOperationConditionCloudInitDone, Status: metav1.ConditionFalse,
		Reason: "Running", LastTransitionTime: metav1.NewTime(reboot.Add(9 * time.Minute)),
	}}
	change = r.advanceMediaInstalled(t.Context(), change.target, metav1.NewTime(reboot.Add(15*time.Minute)))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, change.target.Phase)
	require.Equal(t, v1alpha3.OperationStageWaitingCloudInit, change.target.Stage)

	change = r.advanceMediaInstalled(t.Context(), change.target, metav1.NewTime(reboot.Add(20*time.Minute)))
	require.Equal(t, v1alpha3.OperationPhaseFailed, change.target.Phase)
	require.Equal(t, "TimedOut: waiting for cloud-init timed out", change.target.Message)
}

func TestVirtualMediaConfiguredCloudInitTimeout(t *testing.T) {
	r := &Reconciler{}
	reboot := fixedNow()
	target := v1alpha3.MachineOperationTargetStatus{
		Phase: v1alpha3.OperationPhaseInProgress,
		BootMedia: &v1alpha3.MachineOperationBootMediaStatus{
			Phase:             "Installed",
			PhaseStartedAt:    ptrTo(reboot),
			RebootRequestedAt: &reboot,
			Netboot: &v1alpha3.PXESpec{
				CloudInitTimeout: &metav1.Duration{Duration: 45 * time.Minute},
			},
		},
	}

	change := r.advanceMediaInstalled(t.Context(), target, metav1.NewTime(reboot.Add(30*time.Minute)))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, change.target.Phase)

	change = r.advanceMediaInstalled(t.Context(), target, metav1.NewTime(reboot.Add(45*time.Minute)))
	require.Equal(t, v1alpha3.OperationPhaseFailed, change.target.Phase)
	require.Equal(t, "TimedOut: waiting for cloud-init timed out", change.target.Message)
}

func TestVirtualMediaCloudInitDeadlineStartsAtRebootHandoff(t *testing.T) {
	r, _, _, op := mediaFixture(t)
	current := mediaStep(t, r, op.Name)
	target := current.Status.Targets[0]
	target.BootMedia.Cleaned = true
	target.BootMedia.CleanedAt = ptrTo(fixedNow())
	target.BootMedia.ImageWritten = true
	now := metav1.NewTime(fixedNow().Add(30 * time.Minute))
	change := r.advanceMediaInstalled(t.Context(), target, now)
	require.Equal(t, v1alpha3.OperationPhaseInProgress, change.target.Phase)
	require.Contains(t, change.target.Message, "handoff")
	target.BootMedia.RebootRequestedAt = &now
	change = r.advanceMediaInstalled(t.Context(), target, now)
	require.Equal(t, v1alpha3.OperationStageWaitingCloudInit, change.target.Stage)
	require.Equal(t, &now, change.target.BootMedia.PhaseStartedAt)
	change.target.Conditions = []metav1.Condition{{
		Type: v1alpha3.MachineOperationConditionCloudInitDone, Status: metav1.ConditionFalse,
		Reason: "Running", LastTransitionTime: metav1.NewTime(now.Add(time.Minute)),
	}}
	timeout := target.BootMedia.Netboot.TargetCloudInitTimeout()
	change = r.advanceMediaInstalled(t.Context(), change.target, metav1.NewTime(now.Add(timeout-time.Second)))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, change.target.Phase)
	change = r.advanceMediaInstalled(t.Context(), change.target, metav1.NewTime(now.Add(timeout)))
	require.Equal(t, v1alpha3.OperationPhaseFailed, change.target.Phase)
	require.Equal(t, "TimedOut: waiting for cloud-init timed out", change.target.Message)
	target.BootMedia.RebootRequestedAt = nil
	change = r.advanceMediaInstalled(t.Context(), target, metav1.NewTime(fixedNow().Add(time.Hour)))
	require.Equal(t, v1alpha3.OperationPhaseFailed, change.target.Phase)
	require.True(t, mediaHandoffPending(change.target.BootMedia))
}

func TestVirtualMediaConfiguredInstallDeadline(t *testing.T) {
	r := &Reconciler{MediaInstallTimeout: 2 * time.Hour, PowerActionTimeout: time.Minute}
	b := &v1alpha3.MachineOperationBootMediaStatus{Phase: "Installing", PhaseStartedAt: ptrTo(fixedNow())}
	require.False(t, r.mediaProgressExpired(b, metav1.NewTime(fixedNow().Add(time.Hour))))
	require.True(t, r.mediaProgressExpired(b, metav1.NewTime(fixedNow().Add(2*time.Hour))))
}

func TestVirtualMediaDeletingLostReadyResponseRetainsCallback(t *testing.T) {
	for _, failed := range []bool{false, true} {
		t.Run(map[bool]string{false: "deleting", true: "failed-and-deleting"}[failed], func(t *testing.T) {
			r, _, m, op := mediaFixture(t)

			var current *v1alpha3.MachineOperation
			for range 10 {
				current = mediaStep(t, r, op.Name)
			}

			current.Status.Targets[0].BootMedia.Netboot.DHCPLeases = []v1alpha3.DHCPLease{{MAC: "02:11:22:33:44:55", IPv4: "192.0.2.20", SubnetMask: "255.255.255.0", Gateway: "192.0.2.1"}}

			current.Status.Targets[0].BootMedia.ImageWritten = true
			if failed {
				current.Status.Phase = v1alpha3.OperationPhaseFailed
				current.Status.Targets[0].Phase = v1alpha3.OperationPhaseFailed
			}

			require.NoError(t, r.Status().Update(t.Context(), current))
			require.NoError(t, r.Delete(t.Context(), current))
			mediaStep(t, r, op.Name)
			p := &netboot.MediaProvider{Site: r.Site, Client: r.Client}
			ready := func() int {
				req := httptest.NewRequest(http.MethodGet, "/bootmedia/"+current.Status.Targets[0].BootMedia.ID+"/ready", nil)
				req.RemoteAddr = "192.0.2.20:5678"
				w := httptest.NewRecorder()
				p.ServeHTTP(w, req)

				return w.Code
			}
			require.Equal(t, http.StatusOK, ready())
			// Treat the first success response as lost, then drain cleanup.
			for range 4 {
				current = mediaStep(t, r, op.Name)
			}

			require.True(t, current.Status.Targets[0].BootMedia.Released)
			require.Contains(t, current.Finalizers, mediaFinalizer)
			require.True(t, hasOutstandingMedia(current))
			require.Equal(t, http.StatusOK, ready())

			newer := testOperation("newer-op", v1alpha3.OperationHostReplace)
			newer.Spec.MachineRef = m.Name
			newer.CreationTimestamp = metav1.NewTime(fixedNow().Add(time.Hour))
			require.NoError(t, r.Create(t.Context(), newer))
			q := &StatusQueue{Client: r.Client, Site: r.Site}
			require.NoError(t, q.flushOperationCondition(t.Context(), m.Name, v1alpha3.MachineOperationConditionCloudInitDone, metav1.ConditionTrue, "Succeeded", "booted"))
			require.NoError(t, r.Get(t.Context(), client.ObjectKeyFromObject(op), current))
			require.True(t, apimeta.IsStatusConditionTrue(current.Status.Targets[0].Conditions, v1alpha3.MachineOperationConditionCloudInitDone))
			require.NoError(t, r.Get(t.Context(), client.ObjectKeyFromObject(newer), newer))
			require.Empty(t, newer.Status.Conditions)
			_, err := r.Reconcile(t.Context(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
			require.NoError(t, err)
			require.True(t, apierrors.IsNotFound(r.Get(t.Context(), client.ObjectKeyFromObject(op), current)))
		})
	}
}

func TestVirtualMediaKnownSuccessAfterCleanupDelay(t *testing.T) {
	r, d, m, op := mediaFixture(t)

	var current *v1alpha3.MachineOperation
	for range 10 {
		current = mediaStep(t, r, op.Name)
	}

	current.Status.Targets[0].BootMedia.ImageWritten = true
	current.Status.Targets[0].BootMedia.RebootRequestedAt = ptrTo(fixedNow())
	require.NoError(t, r.Status().Update(t.Context(), current))
	mediaStep(t, r, op.Name)

	d.err = errors.New("rack deletion unavailable")
	_, err := r.Reconcile(t.Context(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.Error(t, err)

	q := &StatusQueue{Client: r.Client, Site: r.Site}
	require.NoError(t, q.flushOperationCondition(t.Context(), m.Name, v1alpha3.MachineOperationConditionCloudInitDone, metav1.ConditionTrue, "Succeeded", "booted"))
	require.NoError(t, r.Create(t.Context(), &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: m.Name}}))
	r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(20 * time.Minute)) }
	d.err = nil

	for range 4 {
		current = mediaStep(t, r, op.Name)
	}

	require.Equal(t, v1alpha3.OperationPhaseComplete, current.Status.Phase)
}

func TestVirtualMediaUsesFrozenActionsAndRejectsReplacement(t *testing.T) {
	r, d, m, op := mediaFixture(t)
	current := mediaStep(t, r, op.Name)
	frozen := current.Status.Targets[0].BootMedia.Netboot.DeepCopy()
	m.Spec.Netboot().Redfish.URL = "https://different-bmc"
	m.Spec.Netboot().Image = "changed-image"
	require.NoError(t, r.Update(t.Context(), m))
	mediaStep(t, r, op.Name)
	require.Equal(t, frozen, d.seen.Spec.Netboot())
	require.NoError(t, r.Delete(t.Context(), m))
	replacement := m.DeepCopy()
	replacement.ResourceVersion = ""
	replacement.UID = "replacement-uid"
	require.NoError(t, r.Create(t.Context(), replacement))
	current = mediaStep(t, r, op.Name)
	require.Equal(t, v1alpha3.OperationPhaseFailed, current.Status.Phase)
	require.NotContains(t, d.calls, "stage")
	current = mediaStep(t, r, op.Name)
	require.True(t, current.Status.Targets[0].BootMedia.Cleaned)
	require.Equal(t, frozen, d.seen.Spec.Netboot())
}

func mediaInstalling(t *testing.T, r *Reconciler, name string) *v1alpha3.MachineOperation {
	t.Helper()

	var current *v1alpha3.MachineOperation
	for range 10 {
		current = mediaStep(t, r, name)
	}

	require.Equal(t, "Installing", current.Status.Targets[0].BootMedia.Phase)

	return current
}

func TestVirtualMediaBootRetryWithoutLoaderStart(t *testing.T) {
	r, d, _, op := mediaFixture(t)
	mediaInstalling(t, r, op.Name)

	r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(9 * time.Minute)) }
	current := mediaStep(t, r, op.Name)
	require.Equal(t, "Installing", current.Status.Targets[0].BootMedia.Phase)
	require.Contains(t, current.Status.Targets[0].Message, "waiting for host to boot")

	// No loader start after the boot timeout: replace the image under a new
	// name, then power cycle and mount again.
	oldID := current.Status.Targets[0].BootMedia.ID
	resets := slices.Clone(d.calls)
	r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(10 * time.Minute)) }
	current = mediaStep(t, r, op.Name)
	b := current.Status.Targets[0].BootMedia
	require.Equal(t, "Replacing", b.Phase)
	require.Equal(t, oldID, b.ID)
	require.Equal(t, int32(1), b.BootAttempts)
	require.Equal(t, int32(0), current.Status.Targets[0].Attempts)
	require.Contains(t, current.Status.Targets[0].Message, "attempt 2")
	require.Len(t, d.calls, len(resets), "the retry decision must be saved before side effects")

	current = mediaStep(t, r, op.Name)
	b = current.Status.Targets[0].BootMedia
	require.Equal(t, "Preparing", b.Phase)
	require.NotEqual(t, oldID, b.ID)
	require.Regexp(t, "^[0-9a-f]{32}$", b.ID)
	require.Empty(t, b.SourceName)
	require.Equal(t, []string{"cleanup", "delete", "release"}, d.calls[len(resets):])

	for range 8 {
		current = mediaStep(t, r, op.Name)
	}

	b = current.Status.Targets[0].BootMedia
	require.Equal(t, "Installing", b.Phase)
	require.Equal(t, "ub-"+b.ID+".iso", b.SourceName)
	require.Equal(t, []string{"cleanup", "delete", "release", "prepare", "stage", string(redfish.ResetForceOff), "mount", "boot", string(redfish.ResetOn)}, d.calls[len(resets):])
	require.False(t, b.Cleaned)
}

func TestVirtualMediaReplaceRetriesFailedCleanup(t *testing.T) {
	r, d, _, op := mediaFixture(t)
	current := mediaInstalling(t, r, op.Name)
	oldID := current.Status.Targets[0].BootMedia.ID

	r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(10 * time.Minute)) }
	mediaStep(t, r, op.Name)

	d.err = errors.New("bmc unavailable")
	current = mediaStep(t, r, op.Name)
	require.Equal(t, "Replacing", current.Status.Targets[0].BootMedia.Phase)
	require.Equal(t, oldID, current.Status.Targets[0].BootMedia.ID)

	d.err = nil
	current = mediaStep(t, r, op.Name)
	require.Equal(t, "Preparing", current.Status.Targets[0].BootMedia.Phase)
	require.NotEqual(t, oldID, current.Status.Targets[0].BootMedia.ID)
}

func TestVirtualMediaBootRetriesAreBounded(t *testing.T) {
	r, _, _, op := mediaFixture(t)
	mediaInstalling(t, r, op.Name)

	offset := time.Duration(0)
	for attempt := 1; attempt < mediaMaxBootAttempts; attempt++ {
		offset += 10 * time.Minute
		r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(offset)) }

		var current *v1alpha3.MachineOperation
		for range 10 {
			current = mediaStep(t, r, op.Name)
		}

		require.Equal(t, "Installing", current.Status.Targets[0].BootMedia.Phase)
		require.Equal(t, int32(attempt), current.Status.Targets[0].BootMedia.BootAttempts)
	}

	r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(offset + 10*time.Minute)) }
	current := mediaStep(t, r, op.Name)
	require.Equal(t, v1alpha3.OperationPhaseFailed, current.Status.Targets[0].Phase)
	require.Contains(t, current.Status.Targets[0].Message, "did not boot the virtual media")
}

func TestVirtualMediaNoBootRetryAfterLoaderStart(t *testing.T) {
	r, _, _, op := mediaFixture(t)
	current := mediaInstalling(t, r, op.Name)
	current.Status.Targets[0].BootMedia.LoaderStartedAt = ptrTo(fixedNow())
	require.NoError(t, r.Status().Update(t.Context(), current))

	r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(30 * time.Minute)) }
	current = mediaStep(t, r, op.Name)
	require.Equal(t, "Installing", current.Status.Targets[0].BootMedia.Phase)
	require.Zero(t, current.Status.Targets[0].BootMedia.BootAttempts)
	require.Contains(t, current.Status.Targets[0].Message, "write the boot image")
}

func TestVirtualMediaMergeKeepsLoaderStartOverStaleRetry(t *testing.T) {
	started := ptrTo(fixedNow())
	latest := v1alpha3.MachineOperationTargetStatus{BootMedia: &v1alpha3.MachineOperationBootMediaStatus{
		ID: "a", Phase: "Installing", PhaseStartedAt: ptrTo(fixedNow()), LoaderStartedAt: started,
	}}
	updated := v1alpha3.MachineOperationTargetStatus{BootMedia: &v1alpha3.MachineOperationBootMediaStatus{
		ID: "a", Phase: "Replacing", PhaseStartedAt: ptrTo(metav1.NewTime(fixedNow().Add(time.Minute))), BootAttempts: 1,
	}}
	mergeMediaCallbacks(&updated, latest)
	require.Equal(t, "Installing", updated.BootMedia.Phase)
	require.Zero(t, updated.BootMedia.BootAttempts)
	require.Equal(t, started, updated.BootMedia.LoaderStartedAt)
	require.Equal(t, latest.BootMedia.PhaseStartedAt, updated.BootMedia.PhaseStartedAt)
	require.Equal(t, latest.BootMedia.ReadinessStartedAt, updated.BootMedia.ReadinessStartedAt)
	require.Contains(t, updated.Message, "write the boot image")

	// Without a retry decision, only the loader start is merged.
	updated = v1alpha3.MachineOperationTargetStatus{BootMedia: &v1alpha3.MachineOperationBootMediaStatus{ID: "a", Phase: "Installing"}}
	mergeMediaCallbacks(&updated, latest)
	require.Equal(t, started, updated.BootMedia.LoaderStartedAt)
}

func TestVirtualMediaMergeLoaderStartWithFailure(t *testing.T) {
	tests := []struct {
		name           string
		elapsed        time.Duration
		loaderStarts   bool
		machineChanged bool
		wantMessage    string
		wantFailed     bool
	}{
		{
			name: "final boot timeout with loader start", elapsed: 10 * time.Minute, loaderStarts: true,
			wantMessage: "host did not boot the virtual media",
		},
		{
			name: "final boot timeout without loader start", elapsed: 10 * time.Minute,
			wantMessage: "host did not boot the virtual media", wantFailed: true,
		},
		{
			name: "install timeout with loader start", elapsed: time.Hour, loaderStarts: true,
			wantMessage: "virtual media progress timed out in Installing", wantFailed: true,
		},
		{
			name: "Machine changed with loader start", elapsed: 10 * time.Minute, loaderStarts: true, machineChanged: true,
			wantMessage: "Machine identity or ownership changed", wantFailed: true,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			r, d, machine, op := mediaFixture(t)
			current := mediaInstalling(t, r, op.Name)
			current.Status.Targets[0].BootMedia.BootAttempts = mediaMaxBootAttempts - 1
			require.NoError(t, r.Status().Update(t.Context(), current))
			snapshot := current.DeepCopy()

			if tt.machineChanged {
				machine.UID = "replacement-machine-uid"
				require.NoError(t, r.Update(t.Context(), machine))
			}

			r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(tt.elapsed)) }
			change := r.advanceVirtualMedia(t.Context(), snapshot, machine, snapshot.Status.Targets[0], r.now())
			require.NoError(t, change.err)
			require.Equal(t, v1alpha3.OperationPhaseFailed, change.target.Phase)
			require.NotNil(t, change.target.CompletedAt)
			require.Contains(t, change.target.Message, tt.wantMessage)
			require.Nil(t, change.target.BootMedia.LoaderStartedAt)
			require.Equal(t, int32(mediaMaxBootAttempts-1), change.target.BootMedia.BootAttempts)

			// The loader start is saved after the timeout decision but before its write.
			if tt.loaderStarts {
				current.Status.Targets[0].BootMedia.LoaderStartedAt = ptrTo(r.now())
				require.NoError(t, r.Status().Update(t.Context(), current))
			}

			require.NoError(t, r.applyTargetChange(t.Context(), op, change))

			var saved v1alpha3.MachineOperation
			require.NoError(t, r.Get(t.Context(), client.ObjectKey{Name: op.Name}, &saved))
			target := saved.Status.Targets[0]
			require.Equal(t, current.Status.Targets[0].BootMedia, target.BootMedia)

			if tt.wantFailed {
				require.Equal(t, v1alpha3.OperationPhaseFailed, target.Phase)
				require.True(t, change.target.CompletedAt.Equal(target.CompletedAt))
				require.Equal(t, change.target.Message, target.Message)
				require.Equal(t, v1alpha3.OperationPhaseFailed, saved.Status.Phase)
				require.NotNil(t, saved.Status.CompletedAt)
			} else {
				require.Equal(t, v1alpha3.OperationPhaseInProgress, target.Phase)
				require.Nil(t, target.CompletedAt)
				require.Contains(t, target.Message, "write the boot image")
				require.Equal(t, v1alpha3.OperationPhaseInProgress, saved.Status.Phase)
				require.Nil(t, saved.Status.CompletedAt)

				calls := slices.Clone(d.calls)
				current = mediaStep(t, r, op.Name)
				require.Equal(t, "Installing", current.Status.Targets[0].BootMedia.Phase)
				require.False(t, current.Status.Targets[0].BootMedia.Cleaned)
				require.Equal(t, calls, d.calls)
			}
		})
	}
}

func TestVirtualMediaFailedBootReleasesWithoutHandoff(t *testing.T) {
	r, d, _, op := mediaFixture(t)
	mediaInstalling(t, r, op.Name)

	// The host never booted the media, so no installer can be running.
	r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(2 * time.Hour)) }

	var current *v1alpha3.MachineOperation
	for range 5 {
		current = mediaStep(t, r, op.Name)
	}

	require.True(t, current.Status.Targets[0].BootMedia.Released)
	require.Contains(t, d.calls, "release")
	require.False(t, hasOutstandingMedia(current))
	require.NotContains(t, current.Finalizers, mediaFinalizer)
}

func TestVirtualMediaAbandonsDeadInstallerAfterTimeout(t *testing.T) {
	for _, handoff := range []bool{false, true} {
		t.Run(map[bool]string{false: "no-handoff", true: "no-cloud-init"}[handoff], func(t *testing.T) {
			r, _, _, op := mediaFixture(t)
			current := mediaInstalling(t, r, op.Name)
			current.Status.Targets[0].BootMedia.LoaderStartedAt = ptrTo(fixedNow())
			require.NoError(t, r.Status().Update(t.Context(), current))

			r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(time.Hour)) }
			for range 4 {
				current = mediaStep(t, r, op.Name)
			}

			require.Equal(t, v1alpha3.OperationPhaseFailed, current.Status.Phase)
			require.True(t, current.Status.Targets[0].BootMedia.StagedDeleted)

			if handoff {
				current.Status.Targets[0].BootMedia.ImageWritten = true
				current.Status.Targets[0].BootMedia.RebootRequestedAt = ptrTo(metav1.NewTime(fixedNow().Add(time.Hour)))
				require.NoError(t, r.Status().Update(t.Context(), current))
			}

			current = mediaStep(t, r, op.Name)
			require.True(t, hasOutstandingMedia(current))
			require.Contains(t, current.Finalizers, mediaFinalizer)
			require.False(t, current.Status.Targets[0].BootMedia.Abandoned)

			r.Now = func() metav1.Time { return metav1.NewTime(fixedNow().Add(2*time.Hour + time.Minute)) }
			for range 4 {
				current = mediaStep(t, r, op.Name)
			}

			require.True(t, current.Status.Targets[0].BootMedia.Abandoned)
			require.True(t, current.Status.Targets[0].BootMedia.Released)
			require.False(t, hasOutstandingMedia(current))
			require.NotContains(t, current.Finalizers, mediaFinalizer)
		})
	}
}

func TestVirtualMediaReleasesAfterCloudInitFailure(t *testing.T) {
	r, _, _, op := mediaFixture(t)
	current := mediaInstalling(t, r, op.Name)
	current.Status.Targets[0].BootMedia.LoaderStartedAt = ptrTo(fixedNow())
	current.Status.Targets[0].BootMedia.ImageWritten = true
	current.Status.Targets[0].BootMedia.RebootRequestedAt = ptrTo(fixedNow())
	require.NoError(t, r.Status().Update(t.Context(), current))

	require.True(t, mediaBootUnconfirmed(current.Status.Targets[0]))

	current.Status.Targets[0].Conditions = []metav1.Condition{{
		Type:               v1alpha3.MachineOperationConditionCloudInitDone,
		Status:             metav1.ConditionFalse,
		Reason:             "Failed",
		Message:            "stage failed",
		LastTransitionTime: fixedNow(),
	}}
	require.NoError(t, r.Status().Update(t.Context(), current))

	for range 6 {
		current = mediaStep(t, r, op.Name)
	}

	require.Equal(t, v1alpha3.OperationPhaseFailed, current.Status.Phase)
	require.True(t, current.Status.Targets[0].BootMedia.Released)
	require.False(t, current.Status.Targets[0].BootMedia.Abandoned)
	require.False(t, hasOutstandingMedia(current))
	require.NotContains(t, current.Finalizers, mediaFinalizer)
}

func TestCloudInitReported(t *testing.T) {
	tests := []struct {
		name string
		cond *metav1.Condition
		want bool
	}{
		{name: "missing", want: false},
		{name: "pending", cond: &metav1.Condition{Status: metav1.ConditionUnknown, Reason: "Pending"}, want: false},
		{name: "in progress", cond: &metav1.Condition{Status: metav1.ConditionFalse, Reason: "InProgress"}, want: false},
		{name: "failed", cond: &metav1.Condition{Status: metav1.ConditionFalse, Reason: "Failed"}, want: true},
		{name: "succeeded", cond: &metav1.Condition{Status: metav1.ConditionTrue, Reason: "Succeeded"}, want: true},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			target := v1alpha3.MachineOperationTargetStatus{}

			if tt.cond != nil {
				c := *tt.cond
				c.Type = v1alpha3.MachineOperationConditionCloudInitDone
				target.Conditions = []metav1.Condition{c}
			}

			require.Equal(t, tt.want, cloudInitReported(target))
		})
	}
}
