// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package machineops

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"log/slog"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/metalman/internal/netboot"
	"github.com/Azure/unbounded/cmd/metalman/internal/redfish"
)

func TestReconcilerAddsMachineOperationNameToHandlerLogs(t *testing.T) {
	s := testScheme(t)
	op := testOperation("op-logged", v1alpha3.OperationHostPowerOff)
	op.Spec.MachineRef = "missing"

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(op).WithStatusSubresource(op).Build()
	reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

	var logs bytes.Buffer

	previousLogger := slog.Default()

	slog.SetDefault(slog.New(slog.NewTextHandler(&logs, &slog.HandlerOptions{Level: slog.LevelDebug})))
	t.Cleanup(func() { slog.SetDefault(previousLogger) })

	_, err := reconciler.Reconcile(t.Context(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	require.Contains(t, logs.String(), "machineOperation=op-logged")
}

func TestReconcilerCompletesMachineRefPowerOff(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-1", v1alpha3.OperationHostPowerOff)
	op.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op).Build()
	power := &recordingPowerClient{states: map[string]redfish.PowerState{machine.Name: redfish.PowerOn}}
	reconciler := testReconciler(c, power, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseComplete, updated.Status.Phase)
	require.Len(t, updated.Status.Targets, 1)
	require.Equal(t, v1alpha3.OperationPhaseComplete, updated.Status.Targets[0].Phase)
	require.Equal(t, []string{"machine-1:ForceOff"}, power.calls)
}

func TestReconcilerDoesNotCompletePowerOnForTransientState(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-poweron", v1alpha3.OperationHostPowerOn)
	op.Spec.MachineRef = machine.Name
	op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef:    machine.Name,
		Phase:         v1alpha3.OperationPhaseInProgress,
		Stage:         v1alpha3.OperationStageWaitingOn,
		Attempts:      1,
		LastAttemptAt: ptrTo(metav1.NewTime(fixedNow().Add(-30 * time.Second))),
		StartedAt:     ptrTo(fixedNow()),
	}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op).Build()
	power := &recordingPowerClient{states: map[string]redfish.PowerState{machine.Name: redfish.PowerState("PoweringOn")}}
	reconciler := testReconciler(c, power, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Targets[0].Phase)
	require.Equal(t, "waiting for power on", updated.Status.Targets[0].Message)
	require.Empty(t, power.calls)
}

func TestReconcilerWaitsForRedfishReadiness(t *testing.T) {
	t.Parallel()

	for _, tc := range []struct {
		name   string
		kind   v1alpha3.OperationKind
		method string
		state  redfish.PowerState
		stage  v1alpha3.OperationStage
	}{
		{"poweron factory", v1alpha3.OperationHostPowerOn, "factory", redfish.PowerOff, ""},
		{"poweron boot", v1alpha3.OperationHostPowerOn, "disable", redfish.PowerOff, ""},
		{"poweron state", v1alpha3.OperationHostPowerOn, "state", redfish.PowerOff, ""},
		{"poweron reset", v1alpha3.OperationHostPowerOn, "On", redfish.PowerOff, ""},
		{"reboot boot", v1alpha3.OperationHostHardReboot, "disable", redfish.PowerOff, v1alpha3.OperationStagePoweringOn},
		{"reboot state", v1alpha3.OperationHostHardReboot, "state", redfish.PowerOn, ""},
		{"reboot off", v1alpha3.OperationHostHardReboot, "ForceOff", redfish.PowerOn, ""},
		{"reboot on", v1alpha3.OperationHostHardReboot, "On", redfish.PowerOff, v1alpha3.OperationStagePoweringOn},
		{"repave factory", v1alpha3.OperationHostReplace, "factory", redfish.PowerOff, ""},
		{"repave state", v1alpha3.OperationHostReplace, "state", redfish.PowerOff, ""},
		{"repave off", v1alpha3.OperationHostReplace, "ForceOff", redfish.PowerOn, ""},
		{"repave boot", v1alpha3.OperationHostReplace, "boot", redfish.PowerOff, ""},
		{"repave on", v1alpha3.OperationHostReplace, "On", redfish.PowerOff, ""},
		{"repave expired boot", v1alpha3.OperationHostReplace, "boot", redfish.PowerOff, v1alpha3.OperationStageWaitingRepave},
		{"repave expired on", v1alpha3.OperationHostReplace, "On", redfish.PowerOff, v1alpha3.OperationStageWaitingRepave},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()

			machine := testBareMetalMachine("machine-1", "rack-a")
			op := testOperation("op-readiness", tc.kind)
			op.Spec.MachineRef = machine.Name
			lastAttempt := metav1.NewTime(fixedNow().Add(-2 * time.Minute))
			op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
				MachineRef:    machine.Name,
				Phase:         v1alpha3.OperationPhaseInProgress,
				Stage:         tc.stage,
				Attempts:      1,
				LastAttemptAt: &lastAttempt,
			}}
			c := fake.NewClientBuilder().WithScheme(testScheme(t)).WithObjects(machine, op).WithStatusSubresource(op).Build()
			waitingErr := fmt.Errorf("waiting for blade: %w", redfish.ErrNotReady)
			power := &recordingPowerClient{
				states:       map[string]redfish.PowerState{machine.Name: tc.state},
				methodErrors: map[string]error{tc.method: waitingErr},
			}
			r := testReconciler(c, power, "rack-a")
			now := fixedNow()
			r.Now = func() metav1.Time { return now }
			req := ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}}
			pendingPowerOn := tc.kind == v1alpha3.OperationHostReplace && tc.method == "On"
			pendingSince := now

			for range r.MaxAttempts + 1 {
				result, err := r.Reconcile(t.Context(), req)
				require.NoError(t, err)
				require.Equal(t, r.PollInterval, result.RequeueAfter)

				var waiting v1alpha3.MachineOperation
				require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &waiting))
				target := waiting.Status.Targets[0]
				require.Equal(t, v1alpha3.OperationPhaseInProgress, waiting.Status.Phase)
				require.Equal(t, v1alpha3.OperationPhaseInProgress, target.Phase)
				require.Equal(t, int32(1), target.Attempts)

				if pendingPowerOn {
					require.True(t, pendingSince.Equal(target.LastAttemptAt))
					require.Equal(t, v1alpha3.OperationStagePoweringOn, target.Stage)
					require.Equal(t, "waiting for power on before PXE repave: "+waitingErr.Error(), target.Message)
				} else {
					require.True(t, lastAttempt.Equal(target.LastAttemptAt))
					require.Equal(t, tc.stage, target.Stage)
					require.Equal(t, waitingErr.Error(), target.Message)
				}

				require.Nil(t, target.CompletedAt)

				now = metav1.NewTime(now.Add(2 * time.Minute))
			}

			delete(power.methodErrors, tc.method)

			for range 4 {
				_, err := r.Reconcile(t.Context(), req)
				require.NoError(t, err)
			}

			var resumed v1alpha3.MachineOperation
			require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &resumed))

			if tc.kind == v1alpha3.OperationHostReplace {
				require.Equal(t, v1alpha3.OperationStageWaitingRepave, resumed.Status.Targets[0].Stage)
				require.Equal(t, int32(2), resumed.Status.Targets[0].Attempts)
				markOperationCondition(t, c, op.Name, v1alpha3.MachineOperationConditionBootImageWritten, metav1.ConditionTrue, "Succeeded", "boot image written")
				markOperationCondition(t, c, op.Name, v1alpha3.MachineOperationConditionCloudInitDone, metav1.ConditionTrue, "Succeeded", "cloud-init completed")
				require.NoError(t, c.Create(t.Context(), &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: machine.Name}}))
				_, err := r.Reconcile(t.Context(), req)
				require.NoError(t, err)
				require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &resumed))
			}

			require.Equal(t, v1alpha3.OperationPhaseComplete, resumed.Status.Phase)
		})
	}
}

func TestReconcilerReadinessDefersExpiredStageTimeout(t *testing.T) {
	t.Parallel()

	for _, kind := range []v1alpha3.OperationKind{v1alpha3.OperationHostPowerOn, v1alpha3.OperationHostHardReboot, v1alpha3.OperationHostReplace} {
		t.Run(string(kind), func(t *testing.T) {
			t.Parallel()

			machine := testBareMetalMachine("machine-1", "rack-a")
			op := testOperation("op-timeout", kind)
			op.Spec.MachineRef = machine.Name

			stage := v1alpha3.OperationStageWaitingOn
			if kind == v1alpha3.OperationHostReplace {
				stage = v1alpha3.OperationStageWaitingRepave
			}

			lastAttempt := metav1.NewTime(fixedNow().Add(-9 * time.Minute))
			op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
				MachineRef:    machine.Name,
				Phase:         v1alpha3.OperationPhaseInProgress,
				Stage:         stage,
				Attempts:      3,
				LastAttemptAt: &lastAttempt,
			}}
			c := fake.NewClientBuilder().WithScheme(testScheme(t)).WithObjects(machine, op).WithStatusSubresource(op).Build()
			power := &recordingPowerClient{
				states:       map[string]redfish.PowerState{machine.Name: redfish.PowerOff},
				methodErrors: map[string]error{"state": redfish.ErrNotReady},
			}
			r := testReconciler(c, power, "rack-a")
			req := ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}}
			_, err := r.Reconcile(t.Context(), req)
			require.NoError(t, err)

			var updated v1alpha3.MachineOperation
			require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &updated))
			require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Phase)
			require.Equal(t, int32(3), updated.Status.Targets[0].Attempts)
			require.True(t, lastAttempt.Equal(updated.Status.Targets[0].LastAttemptAt))
			require.Equal(t, redfish.ErrNotReady.Error(), updated.Status.Targets[0].Message)

			delete(power.methodErrors, "state")

			_, err = r.Reconcile(t.Context(), req)
			require.NoError(t, err)
			require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &updated))
			require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Phase)
			require.Contains(t, updated.Status.Targets[0].Message, "timed out")
		})
	}
}

func TestRetryTargetPreservesReadinessBudget(t *testing.T) {
	t.Parallel()

	for _, attempts := range []int32{0, 2, 3} {
		t.Run(fmt.Sprint(attempts), func(t *testing.T) {
			t.Parallel()

			target := v1alpha3.MachineOperationTargetStatus{Phase: v1alpha3.OperationPhaseInProgress, Attempts: attempts}
			if attempts > 0 {
				target.LastAttemptAt = ptrTo(metav1.NewTime(fixedNow().Add(-time.Minute)))
			}

			err := fmt.Errorf("boot write: %w", redfish.ErrNotReady)
			change := retryTarget(target, err, fixedNow(), 3)
			require.NoError(t, change.err)
			target.Message = err.Error()
			require.Equal(t, target, change.target)
		})
	}
}

func TestReconcilerOrdinaryRedfishErrorsStillRetryAndFail(t *testing.T) {
	t.Parallel()

	for _, kind := range []v1alpha3.OperationKind{v1alpha3.OperationHostPowerOn, v1alpha3.OperationHostHardReboot, v1alpha3.OperationHostReplace} {
		t.Run(string(kind), func(t *testing.T) {
			t.Parallel()

			machine := testBareMetalMachine("machine-1", "rack-a")
			op := testOperation("op-error", kind)
			op.Spec.MachineRef = machine.Name

			method := "disable"
			if kind == v1alpha3.OperationHostReplace {
				method = "boot"
			}

			if kind == v1alpha3.OperationHostHardReboot {
				// The boot override is cleared right before power on, after the
				// host has been observed off.
				op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
					MachineRef: machine.Name,
					Phase:      v1alpha3.OperationPhaseInProgress,
					Stage:      v1alpha3.OperationStagePoweringOn,
				}}
			}

			c := fake.NewClientBuilder().WithScheme(testScheme(t)).WithObjects(machine, op).WithStatusSubresource(op).Build()
			power := &recordingPowerClient{
				states:       map[string]redfish.PowerState{machine.Name: redfish.PowerOff},
				methodErrors: map[string]error{method: errors.New("ordinary failure")},
			}

			r := testReconciler(c, power, "rack-a")
			for i := int32(1); i <= r.MaxAttempts+1; i++ {
				_, err := r.Reconcile(t.Context(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
				require.NoError(t, err)

				var updated v1alpha3.MachineOperation
				require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &updated))
				require.Equal(t, min(i, r.MaxAttempts), updated.Status.Targets[0].Attempts)
				require.True(t, ptrTo(fixedNow()).Equal(updated.Status.Targets[0].LastAttemptAt))
				require.Contains(t, updated.Status.Targets[0].Message, "ordinary failure")

				if i <= r.MaxAttempts {
					require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Phase)
				} else {
					require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Phase)
				}
			}
		})
	}
}

func TestReconcilerDoesNotCompleteRebootPowerOnForTransientState(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-reboot", v1alpha3.OperationHostHardReboot)
	op.Spec.MachineRef = machine.Name
	op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef:    machine.Name,
		Phase:         v1alpha3.OperationPhaseInProgress,
		Stage:         v1alpha3.OperationStageWaitingOn,
		Attempts:      2,
		LastAttemptAt: ptrTo(metav1.NewTime(fixedNow().Add(-30 * time.Second))),
		StartedAt:     ptrTo(fixedNow()),
	}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op).Build()
	power := &recordingPowerClient{states: map[string]redfish.PowerState{machine.Name: redfish.PowerState("PoweringOn")}}
	reconciler := testReconciler(c, power, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Targets[0].Phase)
	require.Equal(t, "waiting for power on", updated.Status.Targets[0].Message)
	require.Empty(t, power.calls)
}

func TestReconcilerRecordsBootDisableFallbackOnOperationTarget(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-poweron-fallback", v1alpha3.OperationHostPowerOn)
	op.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
	power := &recordingPowerClient{
		states:                 map[string]redfish.PowerState{machine.Name: redfish.PowerOff},
		disableBootUnsupported: map[string]bool{machine.Name: true},
	}
	reconciler := testReconciler(c, power, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.Len(t, updated.Status.Targets, 1)
	require.Equal(t, v1alpha3.OperationStageWaitingOn, updated.Status.Targets[0].Stage)
	require.Equal(t, []string{"machine-1:DisableBootOverride", "machine-1:SetBootOverride:Hdd:Continuous", "machine-1:On"}, power.calls)

	cond := apimeta.FindStatusCondition(updated.Status.Targets[0].Conditions, v1alpha3.MachineOperationTargetConditionRedfishDisableBootOverrideUnsupported)
	require.NotNil(t, cond)
	require.Equal(t, metav1.ConditionTrue, cond.Status)
	require.Equal(t, "Unsupported", cond.Reason)

	var updatedMachine v1alpha3.Machine
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: machine.Name}, &updatedMachine))
	require.Empty(t, updatedMachine.Status.Conditions)
}

func TestReconcilerDoesNotReuseBootDisableFallbackAcrossOperations(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	previous := testOperation("op-previous", v1alpha3.OperationHostPowerOn)
	previous.Spec.MachineRef = machine.Name
	previous.Status.Phase = v1alpha3.OperationPhaseComplete
	previous.Status.StartedAt = ptrTo(fixedNow())
	previous.Status.CompletedAt = ptrTo(fixedNow())
	previous.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef: machine.Name,
		Phase:      v1alpha3.OperationPhaseComplete,
		Conditions: []metav1.Condition{{
			Type:   v1alpha3.MachineOperationTargetConditionRedfishDisableBootOverrideUnsupported,
			Status: metav1.ConditionTrue,
			Reason: "Unsupported",
		}},
	}}
	current := testOperation("op-current", v1alpha3.OperationHostPowerOn)
	current.CreationTimestamp = metav1.NewTime(fixedNow().Add(time.Minute))
	current.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, previous, current, testRedfishSecret()).WithStatusSubresource(previous, current, machine).Build()
	power := &recordingPowerClient{states: map[string]redfish.PowerState{machine.Name: redfish.PowerOff}}
	reconciler := testReconciler(c, power, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: current.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: current.Name}, &updated))
	require.Equal(t, []string{"machine-1:DisableBootOverride", "machine-1:On"}, power.calls)
	require.Nil(t, apimeta.FindStatusCondition(updated.Status.Targets[0].Conditions, v1alpha3.MachineOperationTargetConditionRedfishDisableBootOverrideUnsupported))
}

func TestReconcilerFailsPowerOffAfterIneffectiveResetAttempts(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-poweroff", v1alpha3.OperationHostPowerOff)
	op.Spec.MachineRef = machine.Name
	op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef:    machine.Name,
		Phase:         v1alpha3.OperationPhaseInProgress,
		Stage:         v1alpha3.OperationStageWaitingOff,
		Attempts:      3,
		LastAttemptAt: ptrTo(metav1.NewTime(fixedNow().Add(-2 * time.Minute))),
		StartedAt:     ptrTo(fixedNow()),
	}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op).Build()
	power := &recordingPowerClient{states: map[string]redfish.PowerState{machine.Name: redfish.PowerOn}}
	reconciler := testReconciler(c, power, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Targets[0].Phase)
	require.Contains(t, updated.Status.Targets[0].Message, "timed out waiting for power off after 3 attempts")
	require.Empty(t, power.calls)
}

func TestRedfishPowerClientFactoryRejectsMissingSecretKey(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	secret := testRedfishSecret()
	secret.Data = map[string][]byte{}
	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, secret).Build()
	factory := &RedfishPowerClientFactory{Reader: c, Pool: redfish.NewPool()}

	_, err := factory.ForMachine(context.Background(), machine)
	require.ErrorContains(t, err, `redfish password secret unbounded-system/redfish missing key "password"`)
	require.ErrorContains(t, err, "set passwordRef.key")
}

func TestRedfishPowerClientFactoryRejectsLegacyStatusOnlyFingerprint(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	machine.Spec.Netboot().Redfish.CertFingerprint = ""
	machine.Status.Redfish = &v1alpha3.RedfishStatus{CertFingerprint: "legacy-fp"}
	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, testRedfishSecret()).Build()
	factory := &RedfishPowerClientFactory{Reader: c, Pool: redfish.NewPool()}

	_, err := factory.ForMachine(context.Background(), machine)
	require.ErrorContains(t, err, "has no trusted Redfish certificate fingerprint")
	require.ErrorContains(t, err, "kubectl unbounded machine trust machine-1")
}

func TestRedfishPassword(t *testing.T) {
	t.Parallel()

	secret := &corev1.Secret{
		ObjectMeta: metav1.ObjectMeta{Name: "redfish", Namespace: "unbounded-system"},
		Data: map[string][]byte{
			"password":       []byte("from-password"),
			"bmc-01":         []byte("from-bmc-01"),
			"ssh-privatekey": []byte("from-ssh-privatekey"),
		},
	}

	tests := []struct {
		name    string
		ref     v1alpha3.RedfishPasswordSelector
		want    string
		wantErr string
	}{
		{
			name: "empty key reads the password key",
			ref:  v1alpha3.RedfishPasswordSelector{Name: "redfish", Namespace: "unbounded-system"},
			want: "from-password",
		},
		{
			name: "explicit key",
			ref:  v1alpha3.RedfishPasswordSelector{Name: "redfish", Namespace: "unbounded-system", Key: "bmc-01"},
			want: "from-bmc-01",
		},
		{
			name: "explicit ssh-privatekey key still works",
			ref:  v1alpha3.RedfishPasswordSelector{Name: "redfish", Namespace: "unbounded-system", Key: "ssh-privatekey"},
			want: "from-ssh-privatekey",
		},
		{
			name:    "missing key",
			ref:     v1alpha3.RedfishPasswordSelector{Name: "redfish", Namespace: "unbounded-system", Key: "absent"},
			wantErr: `redfish password secret unbounded-system/redfish missing key "absent"`,
		},
		{
			name:    "missing secret",
			ref:     v1alpha3.RedfishPasswordSelector{Name: "absent", Namespace: "unbounded-system"},
			wantErr: "get Redfish password secret",
		},
	}

	c := fake.NewClientBuilder().WithScheme(testScheme(t)).WithObjects(secret).Build()

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			got, err := redfishPassword(context.Background(), c, tt.ref)
			if tt.wantErr != "" {
				require.ErrorContains(t, err, tt.wantErr)
				require.Empty(t, got)

				return
			}

			require.NoError(t, err)
			require.Equal(t, tt.want, got)
		})
	}
}

func TestRedfishPowerClientFactoryDefaultsEmptySecretKey(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	machine.Spec.PXE.Redfish.PasswordRef.Key = ""
	secret := testRedfishSecret()
	secret.Data = map[string][]byte{"ssh-privatekey": []byte("secret")}
	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, secret).Build()
	factory := &RedfishPowerClientFactory{Reader: c, Pool: redfish.NewPool()}

	// An empty key means "password", not the SSH default "ssh-privatekey".
	_, err := factory.ForMachine(context.Background(), machine)
	require.ErrorContains(t, err, `redfish password secret unbounded-system/redfish missing key "password"`)
}

func TestShouldReconcileIgnoresSelectorOnlyOperation(t *testing.T) {
	t.Parallel()

	ttl := int32(0)
	completedAt := fixedNow()

	tests := []struct {
		name string
		op   *v1alpha3.MachineOperation
	}{
		{
			name: "pending host operation",
			op:   testOperation("op-selector", v1alpha3.OperationHostPowerOff),
		},
		{
			name: "terminal operation with TTL",
			op: func() *v1alpha3.MachineOperation {
				op := testOperation("op-selector-ttl", v1alpha3.OperationHostPowerOff)
				op.Spec.TTLSecondsAfterFinished = &ttl
				op.Status.Phase = v1alpha3.OperationPhaseComplete
				op.Status.CompletedAt = &completedAt

				return op
			}(),
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			tt.op.Spec.MachineSelector = &metav1.LabelSelector{MatchLabels: map[string]string{siteLabel: "rack-a"}}
			require.False(t, shouldReconcile(tt.op), "selector-only operation")

			tt.op.Spec.MachineRef = "machine-1"
			require.True(t, shouldReconcile(tt.op), "machineRef operation")
		})
	}
}

func TestReconcilerIgnoresSelectorOnlyOperation(t *testing.T) {
	t.Parallel()

	ttl := int32(0)
	completedAt := fixedNow()

	tests := []struct {
		name string
		site string
		spec func(*v1alpha3.MachineOperation)
	}{
		{
			name: "selector on the owning site",
			site: "rack-a",
			spec: func(op *v1alpha3.MachineOperation) {
				op.Spec.MachineSelector = &metav1.LabelSelector{MatchLabels: map[string]string{siteLabel: "rack-a"}}
			},
		},
		{
			name: "selector on another site",
			site: "rack-b",
			spec: func(op *v1alpha3.MachineOperation) {
				op.Spec.MachineSelector = &metav1.LabelSelector{MatchLabels: map[string]string{siteLabel: "rack-a"}}
			},
		},
		{
			name: "selector naming no site",
			site: "rack-a",
			spec: func(op *v1alpha3.MachineOperation) {
				op.Spec.MachineSelector = &metav1.LabelSelector{MatchLabels: map[string]string{"rack": "a"}}
			},
		},
		{
			name: "default metalman",
			site: "",
			spec: func(op *v1alpha3.MachineOperation) {
				op.Spec.MachineSelector = &metav1.LabelSelector{MatchLabels: map[string]string{siteLabel: "rack-a"}}
			},
		},
		{
			name: "terminal operation with expired TTL",
			site: "rack-a",
			spec: func(op *v1alpha3.MachineOperation) {
				op.Spec.MachineSelector = &metav1.LabelSelector{MatchLabels: map[string]string{siteLabel: "rack-a"}}
				op.Spec.TTLSecondsAfterFinished = &ttl
				op.Status.Phase = v1alpha3.OperationPhaseComplete
				op.Status.CompletedAt = &completedAt
				op.Finalizers = []string{mediaFinalizer}
			},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			s := testScheme(t)
			machine := testBareMetalMachine("machine-1", "rack-a")
			op := testOperation("op-selector", v1alpha3.OperationHostPowerOff)
			tt.spec(op)

			c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op).Build()
			before := getOperation(t, c, op.Name)
			power := &recordingPowerClient{}
			reconciler := testReconciler(c, power, tt.site)

			result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
			require.NoError(t, err)
			require.Equal(t, ctrl.Result{}, result)

			after := getOperation(t, c, op.Name)
			require.Equal(t, before.ResourceVersion, after.ResourceVersion)
			require.Equal(t, before.Status, after.Status)
			require.Equal(t, before.Finalizers, after.Finalizers)
			require.Empty(t, after.Status.Targets)
			require.Empty(t, power.calls)
		})
	}
}

// A held machineRef operation is not started: while spec.suspend is set
// metalman writes no status, adds no finalizer, installs no boot media and
// makes no power call. An operation that has already started, or that is
// terminal, is not held.
func TestReconcilerIgnoresHeldOperation(t *testing.T) {
	t.Parallel()

	startedAt := fixedNow()
	ttl := int32(0)
	completedAt := metav1.NewTime(fixedNow().Add(-time.Hour))

	tests := []struct {
		name        string
		mutate      func(*v1alpha3.MachineOperation)
		wantGone    bool
		wantStarted bool
	}{
		{
			name:   "not started",
			mutate: func(*v1alpha3.MachineOperation) {},
		},
		{
			name: "pending",
			mutate: func(op *v1alpha3.MachineOperation) {
				op.Status.Phase = v1alpha3.OperationPhasePending
			},
		},
		{
			// Every agent may write any operation's status. A status that
			// claims the operation started does not release it.
			name: "forged in-progress status is still held",
			mutate: func(op *v1alpha3.MachineOperation) {
				op.Status.Phase = v1alpha3.OperationPhaseInProgress
				op.Status.StartedAt = &startedAt
			},
		},
		{
			name: "forged terminal status is still held",
			mutate: func(op *v1alpha3.MachineOperation) {
				op.Spec.TTLSecondsAfterFinished = &ttl
				op.Status.Phase = v1alpha3.OperationPhaseComplete
				op.Status.CompletedAt = &completedAt
			},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			s := testScheme(t)
			machine := testBareMetalMachine("machine-1", "rack-a")
			op := testOperation("op-held", v1alpha3.OperationHostPowerOff)
			op.Spec.MachineRef = machine.Name
			op.Spec.Suspend = true
			tt.mutate(op)

			c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op).Build()
			before := getOperation(t, c, op.Name)
			power := &recordingPowerClient{}
			reconciler := testReconciler(c, power, "rack-a")

			result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
			require.NoError(t, err)

			if tt.wantStarted {
				// The started operation keeps running as usual.
				require.Equal(t, []string{"machine-1:ForceOff"}, power.calls)

				after := getOperation(t, c, op.Name)
				require.Equal(t, v1alpha3.OperationPhaseInProgress, after.Status.Phase)
				require.Len(t, after.Status.Targets, 1)

				return
			}

			require.Equal(t, ctrl.Result{}, result)

			var after v1alpha3.MachineOperation

			err = c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &after)

			if tt.wantGone {
				require.True(t, apierrors.IsNotFound(err))

				return
			}

			require.NoError(t, err)
			require.Equal(t, before.ResourceVersion, after.ResourceVersion)
			require.Equal(t, before.Status, after.Status)
			require.Equal(t, before.Finalizers, after.Finalizers)
			require.Empty(t, after.Status.Targets)
			require.Empty(t, power.calls)
		})
	}
}

// A held machineRef operation is not started. The release clears
// spec.suspend, which bumps the generation; the watch predicate then
// re-enqueues the operation and metalman runs it as usual.
func TestReconcilerExecutesHeldOperationOnceReleased(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-held", v1alpha3.OperationHostPowerOff)
	op.Spec.MachineRef = machine.Name
	op.Spec.Suspend = true

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op).Build()
	power := &recordingPowerClient{}
	reconciler := testReconciler(c, power, "rack-a")
	req := ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}}

	// Held: no status write, no power call.
	result, err := reconciler.Reconcile(context.Background(), req)
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, power.calls)
	require.Equal(t, v1alpha3.MachineOperationStatus{}, getOperation(t, c, op.Name).Status)

	// Release.
	released := getOperation(t, c, op.Name)
	released.Spec.Suspend = false
	require.NoError(t, c.Update(context.Background(), &released))

	// The operation runs and completes as usual.
	for range 2 {
		_, err := reconciler.Reconcile(context.Background(), req)
		require.NoError(t, err)
	}

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseComplete, updated.Status.Phase, updated.Status.Message)
	require.Equal(t, []string{machine.Name}, targetNames(updated.Status.Targets))
	require.Equal(t, []string{"machine-1:ForceOff"}, power.calls)
}

// The watch predicate keys on the new object: a held machineRef operation is
// enqueued, and the release that clears spec.suspend is enqueued too, so
// metalman reconciles the operation once it is no longer held.
func TestShouldReconcileReconcilesHeldOperationRelease(t *testing.T) {
	t.Parallel()

	held := testOperation("op-held", v1alpha3.OperationHostPowerOff)
	held.Spec.MachineRef = "machine-1"
	held.Spec.Suspend = true
	require.True(t, shouldReconcile(held), "the held operation is enqueued; Reconcile skips it while it is held")

	released := held.DeepCopy()
	released.Spec.Suspend = false
	require.True(t, shouldReconcile(released), "the release is reconciled")
}

func TestReconcilerIgnoresMachineRefOutsideSite(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-b")
	op := testOperation("op-1", v1alpha3.OperationHostPowerOff)
	op.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op).Build()
	reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Empty(t, updated.Status.Phase)
}

func TestReconcilerIgnoresHostOSReboot(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-soft", v1alpha3.OperationHostSoftReboot)
	op.Spec.MachineRef = machine.Name

	require.False(t, shouldReconcile(op))

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op).Build()
	power := &recordingPowerClient{}
	reconciler := testReconciler(c, power, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	require.Empty(t, power.calls)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Empty(t, updated.Status.Phase)
}

func TestReconcilerIgnoresAllocationOperations(t *testing.T) {
	t.Parallel()

	for _, kind := range []v1alpha3.OperationKind{v1alpha3.OperationHostAllocate, v1alpha3.OperationHostRelease} {
		t.Run(string(kind), func(t *testing.T) {
			t.Parallel()

			require.False(t, isHostOperation(kind))

			ttl := int32(0)
			completedAt := metav1.NewTime(fixedNow().Add(-time.Minute))
			newAllocationOperation := func(name string) *v1alpha3.MachineOperation {
				op := testOperation(name, kind)
				op.Spec.MachineRef = "machine-1"
				op.Spec.AllocationRef = &v1alpha3.UIDReference{Name: "alloc-1", UID: "alloc-1-uid"}

				return op
			}

			pending := newAllocationOperation("op-pending")
			require.False(t, shouldReconcile(pending), "non-terminal")

			terminal := newAllocationOperation("op-terminal")
			terminal.Spec.TTLSecondsAfterFinished = &ttl
			terminal.Status.Phase = v1alpha3.OperationPhaseComplete
			terminal.Status.CompletedAt = &completedAt
			require.False(t, shouldReconcile(terminal), "terminal with ttl")

			s := testScheme(t)
			machine := testBareMetalMachine("machine-1", "rack-a")
			c := fake.NewClientBuilder().
				WithScheme(s).
				WithObjects(machine, pending, terminal, testRedfishSecret()).
				WithStatusSubresource(pending, terminal).
				Build()
			power := &recordingPowerClient{}
			reconciler := testReconciler(c, power, "rack-a")

			result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: pending.Name}})
			require.NoError(t, err)
			require.Equal(t, ctrl.Result{}, result)
			require.Empty(t, power.calls)

			var updated v1alpha3.MachineOperation
			require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: pending.Name}, &updated))
			require.Equal(t, v1alpha3.MachineOperationStatus{}, updated.Status)

			result, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: terminal.Name}})
			require.NoError(t, err)
			require.Equal(t, ctrl.Result{}, result)
			require.Empty(t, power.calls)

			var kept v1alpha3.MachineOperation
			require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: terminal.Name}, &kept))
			require.Equal(t, v1alpha3.OperationPhaseComplete, kept.Status.Phase)
		})
	}
}

func TestReconcilerRequestsHostReplaceOnceAndCompletesAfterRepave(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-replace", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
	power := &recordingPowerClient{}
	reconciler := testReconciler(c, power, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var poweringOff v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &poweringOff))
	require.Equal(t, v1alpha3.OperationStageWaitingOff, poweringOff.Status.Targets[0].Stage)
	require.Equal(t, []string{"machine-1:ForceOff"}, power.calls)

	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var inProgress v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &inProgress))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, inProgress.Status.Phase)
	require.Len(t, inProgress.Status.Targets, 1)
	require.Equal(t, v1alpha3.OperationStageWaitingRepave, inProgress.Status.Targets[0].Stage)
	require.Equal(t, int32(1), inProgress.Status.Targets[0].Attempts)
	require.Equal(t, []string{"machine-1:ForceOff", "machine-1:SetBootOverride:Pxe:Continuous", "machine-1:On"}, power.calls)

	bootLoaderCond := apimeta.FindStatusCondition(inProgress.Status.Conditions, v1alpha3.MachineOperationConditionBootLoaderDownloaded)
	require.NotNil(t, bootLoaderCond)
	require.Equal(t, metav1.ConditionUnknown, bootLoaderCond.Status)
	require.Equal(t, "Pending", bootLoaderCond.Reason)

	bootImageCond := apimeta.FindStatusCondition(inProgress.Status.Conditions, v1alpha3.MachineOperationConditionBootImageWritten)
	require.NotNil(t, bootImageCond)
	require.Equal(t, metav1.ConditionUnknown, bootImageCond.Status)
	require.Equal(t, "Pending", bootImageCond.Reason)

	cloudInitCond := apimeta.FindStatusCondition(inProgress.Status.Conditions, v1alpha3.MachineOperationConditionCloudInitDone)
	require.NotNil(t, cloudInitCond)
	require.Equal(t, metav1.ConditionUnknown, cloudInitCond.Status)
	require.Equal(t, "Pending", cloudInitCond.Reason)

	markOperationCondition(t, c, op.Name, v1alpha3.MachineOperationConditionBootImageWritten, metav1.ConditionTrue, "Succeeded", "boot image written")
	markOperationCondition(t, c, op.Name, v1alpha3.MachineOperationConditionCloudInitDone, metav1.ConditionTrue, "Succeeded", "cloud-init completed successfully")
	require.NoError(t, c.Create(context.Background(), &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: machine.Name}}))

	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var completed v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &completed))
	require.Equal(t, v1alpha3.OperationPhaseComplete, completed.Status.Phase)
}

func TestReconcilerHostReplaceHonorsExperimentalContainerIsolation(t *testing.T) {
	t.Parallel()

	for _, enabled := range []bool{false, true} {
		t.Run(fmt.Sprintf("enabled=%t", enabled), func(t *testing.T) {
			t.Parallel()

			s := testScheme(t)
			machine := testBareMetalMachine("machine-1", "rack-a")
			machine.Spec.Isolation = v1alpha3.IsolationContainer
			op := testOperation("op-replace-container", v1alpha3.OperationHostReplace)
			op.Spec.MachineRef = machine.Name

			c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
			power := &recordingPowerClient{}
			reconciler := testReconciler(c, power, "rack-a")
			reconciler.ExperimentalContainerIsolation = enabled

			_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
			require.NoError(t, err)

			var got v1alpha3.MachineOperation
			require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &got))
			require.Len(t, got.Status.Targets, 1)

			if enabled {
				// The replace starts as for any other mode.
				require.Equal(t, v1alpha3.OperationStageWaitingOff, got.Status.Targets[0].Stage)
				require.Equal(t, []string{"machine-1:ForceOff"}, power.calls)

				return
			}

			// Refused before any power action.
			require.Empty(t, power.calls)
			require.Equal(t, v1alpha3.OperationPhaseFailed, got.Status.Targets[0].Phase)
			require.Contains(t, got.Status.Targets[0].Message, reasonExperimentalModeDisabled)
			require.Contains(t, got.Status.Targets[0].Message, "--experimental-container-isolation")
			require.Equal(t, v1alpha3.OperationPhaseFailed, got.Status.Phase)
		})
	}
}

func TestReconcilerPowersOnHostReplaceTargetWhenOff(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-replace-off", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
	power := &recordingPowerClient{states: map[string]redfish.PowerState{machine.Name: redfish.PowerOff}}
	reconciler := testReconciler(c, power, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var inProgress v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &inProgress))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, inProgress.Status.Phase)
	require.Len(t, inProgress.Status.Targets, 1)
	require.Equal(t, v1alpha3.OperationStageWaitingRepave, inProgress.Status.Targets[0].Stage)
	require.Equal(t, int32(1), inProgress.Status.Targets[0].Attempts)
	require.Equal(t, []string{"machine-1:SetBootOverride:Pxe:Continuous", "machine-1:On"}, power.calls)
}

func TestReconcilerFinishesPendingRepavePowerOn(t *testing.T) {
	t.Parallel()

	for _, stage := range []v1alpha3.OperationStage{v1alpha3.OperationStageWaitingRepave, v1alpha3.OperationStageWaitingOff} {
		for _, becomesOn := range []bool{true, false} {
			t.Run(fmt.Sprintf("%s/becomesOn=%t", stage, becomesOn), func(t *testing.T) {
				t.Parallel()

				machine := testBareMetalMachine("machine-1", "rack-a")
				op := testOperation("op-pending-on", v1alpha3.OperationHostReplace)
				op.Spec.MachineRef = machine.Name
				op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
					MachineRef:    machine.Name,
					Phase:         v1alpha3.OperationPhaseInProgress,
					Stage:         stage,
					Attempts:      2,
					LastAttemptAt: ptrTo(metav1.NewTime(fixedNow().Add(-2 * time.Minute))),
				}}
				c := fake.NewClientBuilder().WithScheme(testScheme(t)).WithObjects(machine, op).WithStatusSubresource(op).Build()
				power := &recordingPowerClient{
					states:       map[string]redfish.PowerState{machine.Name: redfish.PowerOff},
					methodErrors: map[string]error{"On": fmt.Errorf("blade waking: %w", redfish.ErrNotReady)},
				}
				r := testReconciler(c, power, "rack-a")
				now := fixedNow()
				pendingSince := now
				r.Now = func() metav1.Time { return now }
				req := ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}}
				_, err := r.Reconcile(t.Context(), req)
				require.NoError(t, err)

				var updated v1alpha3.MachineOperation
				require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &updated))
				target := updated.Status.Targets[0]
				require.Equal(t, v1alpha3.OperationStagePoweringOn, target.Stage)
				require.Equal(t, int32(2), target.Attempts)
				require.True(t, pendingSince.Equal(target.LastAttemptAt))
				require.Contains(t, target.Message, "waiting for power on before PXE repave")

				expectedCalls := []string{"machine-1:SetBootOverride:Pxe:Continuous", "machine-1:On"}
				require.Equal(t, expectedCalls, power.calls)

				if becomesOn {
					// Slot recovery can power on the host even when Reset returns ErrNotReady.
					power.states[machine.Name] = redfish.PowerOn
				} else {
					for range 2 {
						now = metav1.NewTime(now.Add(10 * time.Second))
						_, err = r.Reconcile(t.Context(), req)
						require.NoError(t, err)
						require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &updated))
						target = updated.Status.Targets[0]
						require.Equal(t, v1alpha3.OperationStagePoweringOn, target.Stage)
						require.Equal(t, int32(2), target.Attempts)
						require.True(t, pendingSince.Equal(target.LastAttemptAt))

						expectedCalls = append(expectedCalls, "machine-1:On")
						require.Equal(t, expectedCalls, power.calls)
					}

					delete(power.methodErrors, "On")

					expectedCalls = append(expectedCalls, "machine-1:On")
				}

				now = metav1.NewTime(now.Add(10 * time.Second))
				_, err = r.Reconcile(t.Context(), req)
				require.NoError(t, err)
				require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &updated))
				target = updated.Status.Targets[0]
				require.Equal(t, v1alpha3.OperationPhaseInProgress, target.Phase)
				require.Equal(t, v1alpha3.OperationStageWaitingRepave, target.Stage)
				require.Equal(t, int32(3), target.Attempts)
				require.True(t, now.Equal(target.LastAttemptAt))
				require.Equal(t, "requested PXE repave boot", target.Message)
				require.Equal(t, expectedCalls, power.calls)

				installStarted := now
				now = metav1.NewTime(now.Add(r.powerActionTimeout() - time.Second))
				_, err = r.Reconcile(t.Context(), req)
				require.NoError(t, err)
				require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &updated))
				target = updated.Status.Targets[0]
				require.Equal(t, v1alpha3.OperationPhaseInProgress, target.Phase)
				require.Equal(t, v1alpha3.OperationStageWaitingRepave, target.Stage)
				require.Equal(t, int32(3), target.Attempts)
				require.True(t, installStarted.Equal(target.LastAttemptAt))
				require.Equal(t, expectedCalls, power.calls)
			})
		}
	}
}

func TestRepavePendingPowerOnTimeout(t *testing.T) {
	t.Parallel()

	for _, tc := range []struct {
		name      string
		state     redfish.PowerState
		elapsed   time.Duration
		stage     v1alpha3.OperationStage
		attempts  int32
		calls     []string
		freshTime bool
	}{
		{"transient before timeout", "PoweringOn", time.Minute - time.Second, v1alpha3.OperationStagePoweringOn, 1, nil, false},
		{"transient at timeout", "PoweringOn", time.Minute, v1alpha3.OperationStageWaitingOff, 1, []string{"machine-1:ForceOff"}, true},
		{"off at timeout", redfish.PowerOff, time.Minute, v1alpha3.OperationStageWaitingRepave, 2, []string{"machine-1:SetBootOverride:Pxe:Continuous", "machine-1:On"}, true},
		{"on after timeout", redfish.PowerOn, 2 * time.Minute, v1alpha3.OperationStageWaitingRepave, 2, nil, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()

			machine := testBareMetalMachine("machine-1", "rack-a")
			power := &recordingPowerClient{states: map[string]redfish.PowerState{machine.Name: tc.state}}
			r := testReconciler(nil, power, "rack-a")
			r.PowerActionTimeout = time.Minute
			now := fixedNow()
			pendingSince := metav1.NewTime(now.Add(-tc.elapsed))
			target := v1alpha3.MachineOperationTargetStatus{
				MachineRef: machine.Name, Phase: v1alpha3.OperationPhaseInProgress,
				Stage: v1alpha3.OperationStagePoweringOn, Attempts: 1, LastAttemptAt: &pendingSince,
			}

			change := r.waitForRepaveBoot(t.Context(), machine, target, now)
			require.NoError(t, change.err)
			require.Equal(t, v1alpha3.OperationPhaseInProgress, change.target.Phase)
			require.Equal(t, tc.stage, change.target.Stage)
			require.Equal(t, tc.attempts, change.target.Attempts)
			require.Equal(t, tc.calls, power.calls)

			if tc.freshTime {
				require.True(t, now.Equal(change.target.LastAttemptAt))
			} else {
				require.True(t, pendingSince.Equal(change.target.LastAttemptAt))
			}
		})
	}
}

func TestRepavePendingPowerOnErrorsPreserveTransition(t *testing.T) {
	t.Parallel()

	for _, method := range []string{"factory", "state", "On"} {
		for _, failure := range []error{redfish.ErrNotReady, errors.New("AC recovery grace expired")} {
			t.Run(method+"/"+failure.Error(), func(t *testing.T) {
				t.Parallel()

				machine := testBareMetalMachine("machine-1", "rack-a")
				power := &recordingPowerClient{
					states:       map[string]redfish.PowerState{machine.Name: redfish.PowerOff},
					methodErrors: map[string]error{method: failure},
				}
				r := testReconciler(nil, power, "rack-a")
				target := v1alpha3.MachineOperationTargetStatus{
					MachineRef: machine.Name, Phase: v1alpha3.OperationPhaseInProgress,
					Stage: v1alpha3.OperationStagePoweringOn, Attempts: 2,
					LastAttemptAt: ptrTo(metav1.NewTime(fixedNow().Add(-10 * time.Second))),
				}

				change := r.waitForRepaveBoot(t.Context(), machine, target, fixedNow())
				if errors.Is(failure, redfish.ErrNotReady) {
					require.NoError(t, change.err)
					require.Contains(t, change.target.Message, failure.Error())
					target.Message = change.target.Message
				} else {
					require.ErrorIs(t, change.err, failure)
				}

				require.Equal(t, target, change.target)

				if method == "On" {
					require.Equal(t, []string{"machine-1:On"}, power.calls)
				} else {
					require.Empty(t, power.calls)
				}
			})
		}
	}
}

func TestReconcilerRetriesHostReplacePowerOffAfterTimeout(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-replace-poweroff-failed", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name
	op.Status.Phase = v1alpha3.OperationPhaseInProgress
	op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef:    machine.Name,
		Phase:         v1alpha3.OperationPhaseInProgress,
		Stage:         v1alpha3.OperationStageWaitingOff,
		LastAttemptAt: ptrTo(metav1.NewTime(fixedNow().Add(-2 * time.Minute))),
		StartedAt:     ptrTo(fixedNow()),
	}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
	power := &recordingPowerClient{states: map[string]redfish.PowerState{machine.Name: redfish.PowerOn}}
	reconciler := testReconciler(c, power, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Targets[0].Phase)
	require.Equal(t, v1alpha3.OperationStageWaitingOff, updated.Status.Targets[0].Stage)
	require.Zero(t, updated.Status.Targets[0].Attempts)
	require.Equal(t, "sent ForceOff before configuring repave boot", updated.Status.Targets[0].Message)
	require.Equal(t, []string{"machine-1:ForceOff"}, power.calls)
}

func TestReconcilerReturnsHostReplacePowerOnFailure(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-replace-poweron-failed", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
	power := &recordingPowerClient{
		states:      map[string]redfish.PowerState{machine.Name: redfish.PowerOff},
		resetErrors: map[redfish.ResetType]error{redfish.ResetOn: errors.New("power on failed")},
	}
	reconciler := testReconciler(c, power, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.ErrorContains(t, err, "power on failed")

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.Equal(t, v1alpha3.OperationPhasePending, updated.Status.Targets[0].Phase)
	require.Equal(t, int32(0), updated.Status.Targets[0].Attempts)
	require.Equal(t, "target snapshotted", updated.Status.Targets[0].Message)
	require.Equal(t, []string{"machine-1:SetBootOverride:Pxe:Continuous", "machine-1:On"}, power.calls)
}

func TestRepavePowerErrorsRemainErrors(t *testing.T) {
	t.Parallel()

	for _, method := range []string{"factory", "state", "ForceOff", "On"} {
		t.Run(method, func(t *testing.T) {
			t.Parallel()

			machine := testBareMetalMachine("machine-1", "rack-a")

			state := redfish.PowerOff
			if method == "ForceOff" {
				state = redfish.PowerOn
			}

			ordinaryErr := errors.New("AC recovery grace expired")
			power := &recordingPowerClient{
				states:       map[string]redfish.PowerState{machine.Name: state},
				methodErrors: map[string]error{method: ordinaryErr},
			}
			r := testReconciler(nil, power, "rack-a")
			target := v1alpha3.MachineOperationTargetStatus{
				MachineRef:    machine.Name,
				Phase:         v1alpha3.OperationPhaseInProgress,
				Attempts:      2,
				LastAttemptAt: ptrTo(metav1.NewTime(fixedNow().Add(-2 * time.Minute))),
			}
			change := r.waitForRepaveBoot(t.Context(), machine, target, fixedNow())
			require.ErrorIs(t, change.err, ordinaryErr)
			require.Equal(t, target, change.target)
		})
	}
}

func TestReconcilerFallsBackToBIOSHTTPBootURIForHostReplace(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	machine.Spec.PXE.BootProtocol = v1alpha3.PXEBootProtocolHTTP
	machine.Spec.PXE.DHCPLeases = []v1alpha3.DHCPLease{httpBootLease()}
	op := testOperation("op-replace-http", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
	power := &recordingPowerClient{httpBootUnsupported: map[string]bool{machine.Name: true}}
	reconciler := testReconciler(c, power, "rack-a")
	reconciler.HTTPBootURL = func(m *v1alpha3.Machine) (string, error) {
		require.Equal(t, machine.Name, m.Name)

		return "http://10.0.0.10:8880/http/shimx64.efi", nil
	}

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var inProgress v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &inProgress))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, inProgress.Status.Phase)
	require.Len(t, inProgress.Status.Targets, 1)
	require.Equal(t, v1alpha3.OperationStageWaitingRepave, inProgress.Status.Targets[0].Stage)
	require.Equal(t, []string{
		"machine-1:ForceOff",
		"machine-1:GetBootConfig",
		"machine-1:SetStaticIPv4:aa:bb:cc:dd:ee:01:10.0.0.20:255.255.255.0:10.0.0.1:10.0.0.53",
		"machine-1:SetHTTPBootOverride:http://10.0.0.10:8880/http/shimx64.efi",
		"machine-1:SetBIOSStaticIPv4:10.0.0.20:255.255.255.0:10.0.0.1",
		"machine-1:SetBIOSHTTPBootURI:http://10.0.0.10:8880/http/shimx64.efi",
		"machine-1:SetBootOverride:UefiHttp:Once",
		"machine-1:On",
	}, power.calls)
}

func TestReconcilerUsesBIOSHTTPBootURIWhenStandardURIAbsent(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	machine.Spec.PXE.BootProtocol = v1alpha3.PXEBootProtocolHTTP
	machine.Spec.PXE.DHCPLeases = []v1alpha3.DHCPLease{httpBootLease()}
	op := testOperation("op-replace-http-bios", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
	power := &recordingPowerClient{httpBootURIAbsent: map[string]bool{machine.Name: true}}
	reconciler := testReconciler(c, power, "rack-a")
	reconciler.HTTPBootURL = func(m *v1alpha3.Machine) (string, error) {
		require.Equal(t, machine.Name, m.Name)

		return "http://10.0.0.10:8880/http/shimx64.efi", nil
	}

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var inProgress v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &inProgress))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, inProgress.Status.Phase)
	require.Len(t, inProgress.Status.Targets, 1)
	require.Equal(t, v1alpha3.OperationStageWaitingRepave, inProgress.Status.Targets[0].Stage)
	require.Equal(t, []string{
		"machine-1:ForceOff",
		"machine-1:GetBootConfig",
		"machine-1:SetBIOSStaticIPv4:10.0.0.20:255.255.255.0:10.0.0.1",
		"machine-1:SetBIOSHTTPBootURI:http://10.0.0.10:8880/http/shimx64.efi",
		"machine-1:SetBootOverride:UefiHttp:Once",
		"machine-1:On",
	}, power.calls)
}

func TestReconcilerFallsBackToBIOSWhenStaticInterfaceIsReadOnly(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	machine.Spec.PXE.BootProtocol = v1alpha3.PXEBootProtocolHTTP
	machine.Spec.PXE.DHCPLeases = []v1alpha3.DHCPLease{httpBootLease()}
	op := testOperation("op-replace-http-read-only-nic", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
	power := &recordingPowerClient{staticIPv4Unsupported: map[string]bool{machine.Name: true}}
	reconciler := testReconciler(c, power, "rack-a")
	reconciler.HTTPBootURL = func(m *v1alpha3.Machine) (string, error) {
		require.Equal(t, machine.Name, m.Name)

		return "http://10.0.0.10:8880/http/shimx64.efi", nil
	}

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var inProgress v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &inProgress))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, inProgress.Status.Phase)
	require.Equal(t, v1alpha3.OperationStageWaitingRepave, inProgress.Status.Targets[0].Stage)
	require.Equal(t, []string{
		"machine-1:ForceOff",
		"machine-1:GetBootConfig",
		"machine-1:SetStaticIPv4:aa:bb:cc:dd:ee:01:10.0.0.20:255.255.255.0:10.0.0.1:10.0.0.53",
		"machine-1:SetBIOSStaticIPv4:10.0.0.20:255.255.255.0:10.0.0.1",
		"machine-1:SetBIOSHTTPBootURI:http://10.0.0.10:8880/http/shimx64.efi",
		"machine-1:SetBootOverride:UefiHttp:Once",
		"machine-1:On",
	}, power.calls)
}

func TestSetHTTPBootOverrideRefreshesStandardAndBIOSURLs(t *testing.T) {
	t.Parallel()

	power := &recordingPowerClient{}
	client := &recordingMachinePowerClient{parent: power, machine: "machine-1"}
	staticConfig := redfish.StaticIPv4Config{
		MAC:        "aa:bb:cc:dd:ee:01",
		Address:    "10.0.0.20",
		SubnetMask: "255.255.255.0",
		Gateway:    "10.0.0.1",
		DNS:        []string{"10.0.0.53"},
	}

	require.NoError(t, setHTTPBootOverride(t.Context(), client, "http://10.0.0.10:8880/http/shimx64.efi", staticConfig))
	require.Equal(t, []string{
		"machine-1:GetBootConfig",
		"machine-1:SetStaticIPv4:aa:bb:cc:dd:ee:01:10.0.0.20:255.255.255.0:10.0.0.1:10.0.0.53",
		"machine-1:SetHTTPBootOverride:http://10.0.0.10:8880/http/shimx64.efi",
		"machine-1:SetBIOSStaticIPv4:10.0.0.20:255.255.255.0:10.0.0.1",
		"machine-1:SetBIOSHTTPBootURI:http://10.0.0.10:8880/http/shimx64.efi",
	}, power.calls)
}

func TestSetHTTPBootOverrideAllowsUnsupportedBIOSURL(t *testing.T) {
	t.Parallel()

	power := &recordingPowerClient{biosHTTPBootUnsupported: map[string]bool{"machine-1": true}}
	client := &recordingMachinePowerClient{parent: power, machine: "machine-1"}

	require.NoError(t, setHTTPBootOverride(t.Context(), client, "http://10.0.0.10:8880/http/shimx64.efi", redfish.StaticIPv4Config{}))
	require.Equal(t, []string{
		"machine-1:GetBootConfig",
		"machine-1:SetStaticIPv4:::::",
		"machine-1:SetHTTPBootOverride:http://10.0.0.10:8880/http/shimx64.efi",
		"machine-1:SetBIOSStaticIPv4:::",
		"machine-1:SetBIOSHTTPBootURI:http://10.0.0.10:8880/http/shimx64.efi",
	}, power.calls)
}

func TestReconcilerRetriesHTTPHostReplaceWithoutStaticLease(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	machine.Spec.PXE.BootProtocol = v1alpha3.PXEBootProtocolHTTP
	op := testOperation("op-replace-http-no-lease", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
	power := &recordingPowerClient{}
	reconciler := testReconciler(c, power, "rack-a")
	reconciler.HTTPBootURL = func(m *v1alpha3.Machine) (string, error) {
		require.Equal(t, machine.Name, m.Name)

		return "http://10.0.0.10:8880/http/shimx64.efi", nil
	}

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Targets[0].Phase)
	require.Equal(t, "HTTP boot requires at least one static lease in spec.host.netboot.dhcpLeases", updated.Status.Targets[0].Message)
	require.Empty(t, power.calls)
}

func TestReconcilerWaitsForHTTPBootImage(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	machine.Spec.PXE.BootProtocol = v1alpha3.PXEBootProtocolHTTP
	machine.Spec.PXE.DHCPLeases = []v1alpha3.DHCPLease{httpBootLease()}
	op := testOperation("op-replace-http-wait-image", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
	power := &recordingPowerClient{}
	reconciler := testReconciler(c, power, "rack-a")
	imageAvailable := false
	reconciler.HTTPBootURL = func(m *v1alpha3.Machine) (string, error) {
		require.Equal(t, machine.Name, m.Name)

		if !imageAvailable {
			return "", fmt.Errorf("resolve HTTP boot image: %w", netboot.ErrNotYetDownloaded)
		}

		return "http://10.0.0.10:8880/http/shimx64.efi", nil
	}

	for range reconciler.MaxAttempts + 1 {
		_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
		require.NoError(t, err)
	}

	var waiting v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &waiting))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, waiting.Status.Phase)
	require.Equal(t, v1alpha3.OperationPhaseInProgress, waiting.Status.Targets[0].Phase)
	require.Zero(t, waiting.Status.Targets[0].Attempts)
	require.Equal(t, "waiting for OCI image to become available", waiting.Status.Targets[0].Message)
	require.Empty(t, power.calls)

	imageAvailable = true
	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var resumed v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &resumed))
	require.Equal(t, v1alpha3.OperationStageWaitingRepave, resumed.Status.Targets[0].Stage)
	require.Equal(t, int32(1), resumed.Status.Targets[0].Attempts)
	require.NotEmpty(t, power.calls)
}

func TestReconcilerRestoresMissingHostReplaceTriggerConditions(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-replace-conditions", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name
	op.Status.Phase = v1alpha3.OperationPhaseInProgress
	op.Status.Conditions = []metav1.Condition{{
		Type:    v1alpha3.MachineOperationConditionBootImageWritten,
		Status:  metav1.ConditionTrue,
		Reason:  "Succeeded",
		Message: "Machine machine-1 finished writing the boot image to disk",
	}}
	op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              v1alpha3.OperationPhaseInProgress,
		Stage:              v1alpha3.OperationStageWaitingRepave,
		ObservedGeneration: machine.Generation,
	}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
	reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	bootLoaderCond := apimeta.FindStatusCondition(updated.Status.Conditions, v1alpha3.MachineOperationConditionBootLoaderDownloaded)
	require.NotNil(t, bootLoaderCond)
	require.Equal(t, metav1.ConditionUnknown, bootLoaderCond.Status)
	require.Equal(t, "Pending", bootLoaderCond.Reason)

	bootImageCond := apimeta.FindStatusCondition(updated.Status.Conditions, v1alpha3.MachineOperationConditionBootImageWritten)
	require.NotNil(t, bootImageCond)
	require.Equal(t, metav1.ConditionTrue, bootImageCond.Status)
	require.Equal(t, "Succeeded", bootImageCond.Reason)

	cloudInitCond := apimeta.FindStatusCondition(updated.Status.Conditions, v1alpha3.MachineOperationConditionCloudInitDone)
	require.NotNil(t, cloudInitCond)
	require.Equal(t, metav1.ConditionUnknown, cloudInitCond.Status)
	require.Equal(t, "Pending", cloudInitCond.Reason)
}

func TestReconcilerKeepsHostReplaceInProgressUntilNodeExists(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	ttl := int32(0)
	op := testOperation("op-replace-wait-node", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name
	op.Spec.TTLSecondsAfterFinished = &ttl
	op.Status.Phase = v1alpha3.OperationPhaseInProgress
	op.Status.Conditions = hostReplaceConditions(metav1.ConditionTrue, metav1.ConditionTrue)
	op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              v1alpha3.OperationPhaseInProgress,
		Stage:              v1alpha3.OperationStageWaitingRepave,
		ObservedGeneration: machine.Generation,
	}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
	reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.Nil(t, updated.Status.CompletedAt)
	require.Len(t, updated.Status.Targets, 1)
	require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Targets[0].Phase)
	require.Equal(t, v1alpha3.OperationStageWaitingNode, updated.Status.Targets[0].Stage)
	require.Equal(t, "waiting for Node machine-1 to exist", updated.Status.Targets[0].Message)
}

func TestReconcilerKeepsHostReplaceInProgressUntilCloudInitCompletes(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-replace-wait-cloudinit", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name
	op.Status.Phase = v1alpha3.OperationPhaseInProgress
	op.Status.Conditions = hostReplaceConditions(metav1.ConditionTrue, metav1.ConditionUnknown)
	op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              v1alpha3.OperationPhaseInProgress,
		Stage:              v1alpha3.OperationStageWaitingRepave,
		ObservedGeneration: machine.Generation,
	}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret(), &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: machine.Name}}).WithStatusSubresource(op, machine).Build()
	reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var waiting v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &waiting))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, waiting.Status.Phase)
	require.Nil(t, waiting.Status.CompletedAt)
	require.Len(t, waiting.Status.Targets, 1)
	require.Equal(t, v1alpha3.OperationPhaseInProgress, waiting.Status.Targets[0].Phase)
	require.Equal(t, v1alpha3.OperationStageWaitingCloudInit, waiting.Status.Targets[0].Stage)
	require.Equal(t, "waiting for first-boot cloud-init to complete", waiting.Status.Targets[0].Message)

	markOperationCondition(t, c, op.Name, v1alpha3.MachineOperationConditionCloudInitDone, metav1.ConditionTrue, "Succeeded", "cloud-init completed successfully")

	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var completed v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &completed))
	require.Equal(t, v1alpha3.OperationPhaseComplete, completed.Status.Phase)
	require.Equal(t, v1alpha3.OperationPhaseComplete, completed.Status.Targets[0].Phase)
}

func TestReconcilerFailsHostReplaceWhenCloudInitFails(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-replace-cloudinit-failed", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name
	op.Status.Phase = v1alpha3.OperationPhaseInProgress
	op.Status.Conditions = hostReplaceConditions(metav1.ConditionTrue, metav1.ConditionFalse)
	op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              v1alpha3.OperationPhaseInProgress,
		Stage:              v1alpha3.OperationStageWaitingRepave,
		ObservedGeneration: machine.Generation,
	}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret(), &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: machine.Name}}).WithStatusSubresource(op, machine).Build()
	reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Targets[0].Phase)
	require.Contains(t, updated.Status.Targets[0].Message, "first-boot cloud-init failed")
}

func TestReconcilerTimesOutHostReplaceCloudInitCondition(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-replace-cloudinit-timeout", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name
	op.Status.Phase = v1alpha3.OperationPhaseInProgress
	op.Status.Conditions = hostReplaceConditions(metav1.ConditionTrue, metav1.ConditionUnknown)
	apimeta.SetStatusCondition(&op.Status.Conditions, metav1.Condition{
		Type:               v1alpha3.MachineOperationConditionCloudInitDone,
		Status:             metav1.ConditionFalse,
		Reason:             "Running",
		Message:            "stage \"modules-config\" started",
		LastTransitionTime: metav1.NewTime(fixedNow().Add(-20 * time.Minute)),
	})
	op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              v1alpha3.OperationPhaseInProgress,
		Stage:              v1alpha3.OperationStageWaitingCloudInit,
		ObservedGeneration: machine.Generation,
	}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret(), &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: machine.Name}}).WithStatusSubresource(op, machine).Build()
	reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Targets[0].Phase)
	require.Contains(t, updated.Status.Targets[0].Message, "cloud-init did not complete within 20m0s")
}

func TestCloudInitReplaceStatusUsesTimeout(t *testing.T) {
	t.Parallel()

	target := v1alpha3.MachineOperationTargetStatus{Phase: v1alpha3.OperationPhaseInProgress}
	conditions := []metav1.Condition{{
		Type:               v1alpha3.MachineOperationConditionCloudInitDone,
		Status:             metav1.ConditionFalse,
		Reason:             "Running",
		LastTransitionTime: metav1.NewTime(fixedNow().Add(-20 * time.Minute)),
	}}

	change, done := cloudInitReplaceStatus(conditions, target, 30*time.Minute, fixedNow())
	require.True(t, done)
	require.Equal(t, v1alpha3.OperationPhaseInProgress, change.target.Phase)
	require.Equal(t, v1alpha3.OperationStageWaitingCloudInit, change.target.Stage)

	conditions[0].LastTransitionTime = metav1.NewTime(fixedNow().Add(-30 * time.Minute))
	change, done = cloudInitReplaceStatus(conditions, target, 30*time.Minute, fixedNow())
	require.True(t, done)
	require.Equal(t, v1alpha3.OperationPhaseFailed, change.target.Phase)
	require.Equal(t, "TimedOut: cloud-init did not complete within 30m0s", change.target.Message)
}

func TestReconcilerUsesMachineCloudInitTimeout(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	machine.Spec.PXE.CloudInitTimeout = &metav1.Duration{Duration: 30 * time.Minute}
	op := testOperation("op-replace-machine-cloudinit-timeout", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name
	op.Status.Phase = v1alpha3.OperationPhaseInProgress
	op.Status.Conditions = hostReplaceConditions(metav1.ConditionTrue, metav1.ConditionUnknown)
	apimeta.SetStatusCondition(&op.Status.Conditions, metav1.Condition{
		Type:               v1alpha3.MachineOperationConditionCloudInitDone,
		Status:             metav1.ConditionFalse,
		Reason:             "Running",
		Message:            "stage \"modules-config\" started",
		LastTransitionTime: metav1.NewTime(fixedNow().Add(-20 * time.Minute)),
	})
	op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              v1alpha3.OperationPhaseInProgress,
		Stage:              v1alpha3.OperationStageWaitingCloudInit,
		ObservedGeneration: machine.Generation,
	}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret(), &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: machine.Name}}).WithStatusSubresource(op, machine).Build()
	reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Phase)

	for i := range updated.Status.Conditions {
		if updated.Status.Conditions[i].Type == v1alpha3.MachineOperationConditionCloudInitDone {
			updated.Status.Conditions[i].LastTransitionTime = metav1.NewTime(fixedNow().Add(-30 * time.Minute))
		}
	}

	require.NoError(t, c.Status().Update(context.Background(), &updated))

	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Targets[0].Phase)
	require.Contains(t, updated.Status.Targets[0].Message, "cloud-init did not complete within 30m0s")
}

func TestReconcilerTimesOutPXECloudInitFromRebootHandoff(t *testing.T) {
	t.Parallel()

	for _, tc := range []struct {
		name         string
		cloudInit    metav1.ConditionStatus
		reason       string
		transitioned metav1.Time
	}{
		{
			name:         "cloud-init still running",
			cloudInit:    metav1.ConditionFalse,
			reason:       "Running",
			transitioned: metav1.NewTime(fixedNow().Add(-5 * time.Minute)),
		},
		{
			name:      "cloud-init never reported",
			cloudInit: metav1.ConditionUnknown,
			reason:    "Pending",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()

			s := testScheme(t)
			machine := testBareMetalMachine("machine-1", "rack-a")
			machine.Spec.PXE.CloudInitTimeout = &metav1.Duration{Duration: 30 * time.Minute}

			op := testOperation("op-replace-pxe-cloudinit-timeout", v1alpha3.OperationHostReplace)
			op.Spec.MachineRef = machine.Name
			op.Status.Phase = v1alpha3.OperationPhaseInProgress
			op.Status.Conditions = []metav1.Condition{
				{Type: v1alpha3.MachineOperationConditionBootLoaderDownloaded, Status: metav1.ConditionUnknown, Reason: "Pending"},
				{
					Type:               v1alpha3.MachineOperationConditionBootImageWritten,
					Status:             metav1.ConditionTrue,
					Reason:             "Succeeded",
					LastTransitionTime: metav1.NewTime(fixedNow().Add(-45 * time.Minute)),
				},
				{
					Type:               v1alpha3.MachineOperationConditionCloudInitDone,
					Status:             tc.cloudInit,
					Reason:             tc.reason,
					LastTransitionTime: tc.transitioned,
				},
			}
			op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
				MachineRef:         machine.Name,
				Phase:              v1alpha3.OperationPhaseInProgress,
				Stage:              v1alpha3.OperationStageWaitingRepave,
				ObservedGeneration: machine.Generation,
			}}

			c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
			reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

			_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
			require.NoError(t, err)

			var updated v1alpha3.MachineOperation
			require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
			require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Phase)
			require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Targets[0].Phase)
			require.Equal(t, "TimedOut: cloud-init did not complete within 30m0s", updated.Status.Targets[0].Message)
		})
	}
}

func TestReconcilerTimesOutPXEWaitingForNodeFromRebootHandoff(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	machine.Spec.PXE.CloudInitTimeout = &metav1.Duration{Duration: 30 * time.Minute}

	op := testOperation("op-replace-pxe-node-timeout", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name
	op.Status.Phase = v1alpha3.OperationPhaseInProgress
	op.Status.Conditions = []metav1.Condition{
		{Type: v1alpha3.MachineOperationConditionBootLoaderDownloaded, Status: metav1.ConditionUnknown, Reason: "Pending"},
		{
			Type:               v1alpha3.MachineOperationConditionBootImageWritten,
			Status:             metav1.ConditionTrue,
			Reason:             "Succeeded",
			LastTransitionTime: metav1.NewTime(fixedNow().Add(-45 * time.Minute)),
		},
		{
			Type:               v1alpha3.MachineOperationConditionCloudInitDone,
			Status:             metav1.ConditionTrue,
			Reason:             "Succeeded",
			LastTransitionTime: metav1.NewTime(fixedNow().Add(-35 * time.Minute)),
		},
	}
	op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              v1alpha3.OperationPhaseInProgress,
		Stage:              v1alpha3.OperationStageWaitingNode,
		ObservedGeneration: machine.Generation,
	}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
	reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Targets[0].Phase)
	require.Equal(t, "TimedOut: Node machine-1 did not register within 30m0s", updated.Status.Targets[0].Message)
}

func TestReconcilerWaitsForPXEWithinRebootHandoffBudget(t *testing.T) {
	t.Parallel()

	for _, tc := range []struct {
		name      string
		cloudInit metav1.ConditionStatus
		reason    string
		node      bool
		stage     v1alpha3.OperationStage
		message   string
	}{
		{
			name:      "cloud-init within budget",
			cloudInit: metav1.ConditionFalse,
			reason:    "Running",
			stage:     v1alpha3.OperationStageWaitingCloudInit,
			message:   "waiting for first-boot cloud-init to complete",
		},
		{
			name:      "Node registration within budget",
			cloudInit: metav1.ConditionTrue,
			reason:    "Succeeded",
			stage:     v1alpha3.OperationStageWaitingNode,
			message:   "waiting for Node machine-1 to exist",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()

			s := testScheme(t)
			machine := testBareMetalMachine("machine-1", "rack-a")
			machine.Spec.PXE.CloudInitTimeout = &metav1.Duration{Duration: 30 * time.Minute}

			op := testOperation("op-replace-pxe-within-budget", v1alpha3.OperationHostReplace)
			op.Spec.MachineRef = machine.Name
			op.Status.Phase = v1alpha3.OperationPhaseInProgress
			op.Status.Conditions = []metav1.Condition{
				{Type: v1alpha3.MachineOperationConditionBootLoaderDownloaded, Status: metav1.ConditionUnknown, Reason: "Pending"},
				{
					Type:               v1alpha3.MachineOperationConditionBootImageWritten,
					Status:             metav1.ConditionTrue,
					Reason:             "Succeeded",
					LastTransitionTime: metav1.NewTime(fixedNow().Add(-5 * time.Minute)),
				},
				{
					Type:               v1alpha3.MachineOperationConditionCloudInitDone,
					Status:             tc.cloudInit,
					Reason:             tc.reason,
					LastTransitionTime: metav1.NewTime(fixedNow().Add(-2 * time.Minute)),
				},
			}
			op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
				MachineRef:         machine.Name,
				Phase:              v1alpha3.OperationPhaseInProgress,
				Stage:              v1alpha3.OperationStageWaitingRepave,
				ObservedGeneration: machine.Generation,
			}}

			objects := []client.Object{machine, op, testRedfishSecret()}
			if tc.node {
				objects = append(objects, &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: machine.Name}})
			}

			c := fake.NewClientBuilder().WithScheme(s).WithObjects(objects...).WithStatusSubresource(op, machine).Build()
			reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

			_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
			require.NoError(t, err)

			var updated v1alpha3.MachineOperation
			require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
			require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Phase)
			require.Nil(t, updated.Status.CompletedAt)
			require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Targets[0].Phase)
			require.Equal(t, tc.stage, updated.Status.Targets[0].Stage)
			require.Equal(t, tc.message, updated.Status.Targets[0].Message)
		})
	}
}

func TestReconcilerUsesKubernetesNodeRefForHostReplaceCompletion(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	machine.Spec.Kubernetes = &v1alpha3.KubernetesSpec{NodeRef: &v1alpha3.LocalObjectReference{Name: "custom-node"}}
	op := testOperation("op-replace-custom-node", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machine.Name
	op.Status.Phase = v1alpha3.OperationPhaseInProgress
	op.Status.Conditions = hostReplaceConditions(metav1.ConditionTrue, metav1.ConditionTrue)
	op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              v1alpha3.OperationPhaseInProgress,
		Stage:              v1alpha3.OperationStageWaitingRepave,
		ObservedGeneration: machine.Generation,
	}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, testRedfishSecret()).WithStatusSubresource(op, machine).Build()
	reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var waiting v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &waiting))
	require.Equal(t, v1alpha3.OperationStageWaitingNode, waiting.Status.Targets[0].Stage)
	require.Equal(t, "waiting for Node custom-node to exist", waiting.Status.Targets[0].Message)
	require.NoError(t, c.Create(context.Background(), &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: "custom-node"}}))

	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var completed v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &completed))
	require.Equal(t, v1alpha3.OperationPhaseComplete, completed.Status.Phase)
}

func TestReconcilerCompletesAllHostReplaceTargetsWhenOperationMilestonesComplete(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machineA := testBareMetalMachine("machine-a", "rack-a")
	machineB := testBareMetalMachine("machine-b", "rack-a")
	op := testOperation("op-replace-multi", v1alpha3.OperationHostReplace)
	op.Spec.MachineRef = machineA.Name
	op.Status.Phase = v1alpha3.OperationPhaseInProgress
	op.Status.Conditions = []metav1.Condition{
		{Type: v1alpha3.MachineOperationConditionBootLoaderDownloaded, Status: metav1.ConditionUnknown, Reason: "Pending"},
		{Type: v1alpha3.MachineOperationConditionBootImageWritten, Status: metav1.ConditionTrue, Reason: "Succeeded"},
		{Type: v1alpha3.MachineOperationConditionCloudInitDone, Status: metav1.ConditionTrue, Reason: "Succeeded", Message: "machine-a completed cloud-init"},
	}
	op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{
		{
			MachineRef: machineA.Name,
			Phase:      v1alpha3.OperationPhaseInProgress,
			Stage:      v1alpha3.OperationStageWaitingRepave,
		},
		{
			MachineRef: machineB.Name,
			Phase:      v1alpha3.OperationPhaseInProgress,
			Stage:      v1alpha3.OperationStageWaitingCloudInit,
		},
	}

	c := fake.NewClientBuilder().
		WithScheme(s).
		WithObjects(
			machineA,
			machineB,
			op,
			testRedfishSecret(),
			&corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: machineA.Name}},
			&corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: machineB.Name}},
		).
		WithStatusSubresource(machineA, machineB, op).
		Build()
	reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhaseComplete, updated.Status.Phase)
	require.Len(t, updated.Status.Targets, 2)
	require.Equal(t, v1alpha3.OperationPhaseComplete, updated.Status.Targets[0].Phase)
	require.Equal(t, v1alpha3.OperationPhaseComplete, updated.Status.Targets[1].Phase)
}

func TestReconcilerWaitsForOlderOperation(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	older := testOperation("op-a", v1alpha3.OperationHostPowerOff)
	older.CreationTimestamp = metav1.NewTime(fixedNow().Add(-time.Minute))
	older.Spec.MachineRef = machine.Name
	older.Status.Phase = v1alpha3.OperationPhaseInProgress
	newer := testOperation("op-b", v1alpha3.OperationHostPowerOn)
	newer.CreationTimestamp = fixedNow()
	newer.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, older, newer, testRedfishSecret()).WithStatusSubresource(older, newer).Build()
	reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: newer.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: newer.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhasePending, updated.Status.Phase)
	require.Contains(t, updated.Status.Message, "waiting for older host operation op-a")
}

// op-a was created first but released last, so it joined the queue after op-b
// started: it waits for op-b, and op-b does not wait for it.
func TestReconcilerWaitsForOlderOperationByQueueTime(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	releasedLate := testOperation("op-a", v1alpha3.OperationHostPowerOn)
	releasedLate.CreationTimestamp = metav1.NewTime(fixedNow().Add(-2 * time.Minute))
	releasedLate.Spec.MachineRef = machine.Name
	releasedLate.Annotations = map[string]string{v1alpha3.MachineOperationReleasedAtAnnotation: fixedNow().Format(time.RFC3339)}
	createdInBetween := testOperation("op-b", v1alpha3.OperationHostPowerOff)
	createdInBetween.CreationTimestamp = metav1.NewTime(fixedNow().Add(-time.Minute))
	createdInBetween.Spec.MachineRef = machine.Name
	createdInBetween.Status.Phase = v1alpha3.OperationPhaseInProgress

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, releasedLate, createdInBetween, testRedfishSecret()).WithStatusSubresource(releasedLate, createdInBetween).Build()
	power := &recordingPowerClient{}
	reconciler := testReconciler(c, power, "rack-a")

	// The operation released last waits for the one that started in the meantime.
	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: releasedLate.Name}})
	require.NoError(t, err)

	var waiting v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: releasedLate.Name}, &waiting))
	require.Equal(t, v1alpha3.OperationPhasePending, waiting.Status.Phase)
	require.Contains(t, waiting.Status.Message, "waiting for older host operation op-b")
	require.Empty(t, waiting.Status.Targets)
	require.Empty(t, power.calls)

	// The operation that started in the meantime does not wait for it.
	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: createdInBetween.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: createdInBetween.Name}, &updated))
	require.NotEqual(t, v1alpha3.OperationPhasePending, updated.Status.Phase)
	require.NotContains(t, updated.Status.Message, "waiting for older host operation")
	require.Equal(t, []string{machine.Name}, targetNames(updated.Status.Targets))
	require.Equal(t, v1alpha3.OperationStageWaitingOff, updated.Status.Targets[0].Stage)
	require.Equal(t, int32(1), updated.Status.Targets[0].Attempts)
	require.Equal(t, []string{"machine-1:ForceOff"}, power.calls)
}

// operationBefore orders a machine's queue by queue time, not creation time:
// an operation created early and released late waits for one created in the
// meantime, the same queue time is broken by name, and without the released-at
// annotation the creation time decides.
func TestOperationBeforeUsesQueueTime(t *testing.T) {
	t.Parallel()

	createdEarly := testOperation("op-early", v1alpha3.OperationHostPowerOff)
	createdEarly.CreationTimestamp = metav1.NewTime(fixedNow().Add(-2 * time.Minute))
	createdEarly.Annotations = map[string]string{v1alpha3.MachineOperationReleasedAtAnnotation: fixedNow().Format(time.RFC3339)}
	createdInBetween := testOperation("op-between", v1alpha3.OperationHostPowerOn)
	createdInBetween.CreationTimestamp = metav1.NewTime(fixedNow().Add(-time.Minute))

	require.True(t, operationBefore(createdInBetween, createdEarly), "the operation released later is behind the one created in the meantime")
	require.False(t, operationBefore(createdEarly, createdInBetween))

	tieA := testOperation("op-tie-a", v1alpha3.OperationHostPowerOff)
	tieA.CreationTimestamp = createdInBetween.CreationTimestamp
	tieB := testOperation("op-tie-b", v1alpha3.OperationHostPowerOn)
	tieB.CreationTimestamp = createdInBetween.CreationTimestamp

	require.True(t, operationBefore(tieA, tieB), "operations with the same queue time are ordered by name")
	require.False(t, operationBefore(tieB, tieA))

	withoutA := testOperation("op-without-a", v1alpha3.OperationHostPowerOff)
	withoutA.CreationTimestamp = createdInBetween.CreationTimestamp
	withoutB := testOperation("op-without-b", v1alpha3.OperationHostPowerOn)
	withoutB.CreationTimestamp = fixedNow()

	require.True(t, operationBefore(withoutA, withoutB), "without the annotation the creation time decides")
	require.False(t, operationBefore(withoutB, withoutA))

	malformed := testOperation("op-malformed", v1alpha3.OperationHostPowerOff)
	malformed.CreationTimestamp = createdInBetween.CreationTimestamp
	malformed.Annotations = map[string]string{v1alpha3.MachineOperationReleasedAtAnnotation: "not-a-time"}

	require.True(t, operationBefore(malformed, withoutB), "an unreadable released-at annotation falls back to the creation time")
}

func TestReconcilerStartsDisjointHostReplaceWhileOlderReplaceInProgress(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machineA := testBareMetalMachine("machine-a", "rack-a")
	machineA.Spec.PXE.Redfish.URL = "https://bmc-a.example.com"
	machineB := testBareMetalMachine("machine-b", "rack-a")
	machineB.Spec.PXE.Redfish.URL = "https://bmc-b.example.com"
	older := testOperation("op-a", v1alpha3.OperationHostReplace)
	older.CreationTimestamp = metav1.NewTime(fixedNow().Add(-time.Minute))
	older.Spec.MachineRef = machineA.Name
	older.Status.Phase = v1alpha3.OperationPhaseInProgress
	older.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef: machineA.Name,
		Phase:      v1alpha3.OperationPhaseInProgress,
		Stage:      v1alpha3.OperationStageWaitingRepave,
	}}
	newer := testOperation("op-b", v1alpha3.OperationHostReplace)
	newer.CreationTimestamp = fixedNow()
	newer.Spec.MachineRef = machineB.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machineA, machineB, older, newer, testRedfishSecret()).WithStatusSubresource(older, newer, machineB).Build()
	reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: newer.Name}})
	require.NoError(t, err)
	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: newer.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: newer.Name}, &updated))
	require.NotEqual(t, v1alpha3.OperationPhasePending, updated.Status.Phase)
	require.NotContains(t, updated.Status.Message, "waiting for older host operation")
	require.Equal(t, []string{machineB.Name}, targetNames(updated.Status.Targets))
	require.Equal(t, v1alpha3.OperationStageWaitingRepave, updated.Status.Targets[0].Stage)
	require.Equal(t, int32(1), updated.Status.Targets[0].Attempts)
}

func TestReconcilerSelectorOperationDoesNotDelayMachineRefOperation(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machineA := testBareMetalMachine("machine-a", "rack-a")
	machineA.Spec.PXE.Redfish.URL = "https://bmc-a.example.com"
	machineB := testBareMetalMachine("machine-b", "rack-a")
	machineB.Spec.PXE.Redfish.URL = "https://bmc-b.example.com"
	older := testOperation("op-a", v1alpha3.OperationHostReplace)
	older.CreationTimestamp = metav1.NewTime(fixedNow().Add(-time.Minute))
	older.Spec.MachineSelector = &metav1.LabelSelector{MatchLabels: map[string]string{siteLabel: "rack-a"}}
	older.Status.Phase = v1alpha3.OperationPhaseInProgress
	newer := testOperation("op-b", v1alpha3.OperationHostReplace)
	newer.CreationTimestamp = fixedNow()
	newer.Spec.MachineRef = machineB.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machineA, machineB, older, newer, testRedfishSecret()).WithStatusSubresource(older, newer, machineB).Build()
	reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

	for range 2 {
		_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: newer.Name}})
		require.NoError(t, err)
	}

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: newer.Name}, &updated))
	require.NotEqual(t, v1alpha3.OperationPhasePending, updated.Status.Phase)
	require.NotContains(t, updated.Status.Message, "waiting for older host operation")
	require.Equal(t, []string{machineB.Name}, targetNames(updated.Status.Targets))
	require.Equal(t, v1alpha3.OperationStageWaitingRepave, updated.Status.Targets[0].Stage)
	require.Equal(t, int32(1), updated.Status.Targets[0].Attempts)

	unchanged := getOperation(t, c, older.Name)
	require.Equal(t, v1alpha3.OperationPhaseInProgress, unchanged.Status.Phase)
	require.Empty(t, unchanged.Status.Targets)
}

// A held operation is not started, so it never makes a newer operation on
// the same Machine wait for it, and it is not started itself while it waits.
func TestReconcilerHeldOperationDoesNotDelayMachineRefOperation(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")
	older := testOperation("op-a", v1alpha3.OperationHostPowerOn)
	older.CreationTimestamp = metav1.NewTime(fixedNow().Add(-time.Minute))
	older.Spec.MachineRef = machine.Name
	older.Spec.Suspend = true
	newer := testOperation("op-b", v1alpha3.OperationHostPowerOff)
	newer.CreationTimestamp = fixedNow()
	newer.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, older, newer, testRedfishSecret()).WithStatusSubresource(older, newer).Build()
	power := &recordingPowerClient{}
	reconciler := testReconciler(c, power, "rack-a")

	// The newer operation does not wait for the held one.
	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: newer.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: newer.Name}, &updated))
	require.NotEqual(t, v1alpha3.OperationPhasePending, updated.Status.Phase)
	require.NotContains(t, updated.Status.Message, "waiting for older host operation")
	require.Equal(t, []string{machine.Name}, targetNames(updated.Status.Targets))
	require.Equal(t, v1alpha3.OperationStageWaitingOff, updated.Status.Targets[0].Stage)
	require.Equal(t, int32(1), updated.Status.Targets[0].Attempts)

	// The held operation is not started either.
	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: older.Name}})
	require.NoError(t, err)

	held := getOperation(t, c, older.Name)
	require.Equal(t, v1alpha3.MachineOperationStatus{}, held.Status)
	require.Equal(t, []string{"machine-1:ForceOff"}, power.calls)
}

// A held operation contributes no conflict keys: it is not started, so it
// never blocks a newer operation on the same Machine.
func TestOperationConflictKeysIgnoreHeldOperation(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machine := testBareMetalMachine("machine-1", "rack-a")

	held := testOperation("op-held", v1alpha3.OperationHostPowerOff)
	held.Spec.MachineRef = machine.Name
	held.Spec.Suspend = true

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, held).WithStatusSubresource(held).Build()
	r := testReconciler(c, &recordingPowerClient{}, "rack-a")

	keys, err := r.operationConflictKeys(t.Context(), held)
	require.NoError(t, err)
	require.Empty(t, keys)

	released := held.DeepCopy()
	released.Spec.Suspend = false
	keys, err = r.operationConflictKeys(t.Context(), released)
	require.NoError(t, err)
	require.Contains(t, keys, "machine:"+machine.Name)
	require.Contains(t, keys, "redfish:https://bmc.example.com")
}

func TestReconcilerWaitsForOlderHostReplaceSharedRedfishEndpoint(t *testing.T) {
	t.Parallel()

	s := testScheme(t)
	machineA := testBareMetalMachine("machine-a", "rack-a")
	machineA.Spec.PXE.Redfish.URL = "https://bmc.example.com/"
	machineB := testBareMetalMachine("machine-b", "rack-a")
	machineB.Spec.PXE.Redfish.URL = "https://bmc.example.com"
	older := testOperation("op-a", v1alpha3.OperationHostReplace)
	older.CreationTimestamp = metav1.NewTime(fixedNow().Add(-time.Minute))
	older.Spec.MachineRef = machineA.Name
	older.Status.Phase = v1alpha3.OperationPhaseInProgress
	older.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
		MachineRef: machineA.Name,
		Phase:      v1alpha3.OperationPhaseInProgress,
		Stage:      v1alpha3.OperationStageWaitingRepave,
	}}
	newer := testOperation("op-b", v1alpha3.OperationHostReplace)
	newer.CreationTimestamp = fixedNow()
	newer.Spec.MachineRef = machineB.Name

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machineA, machineB, older, newer, testRedfishSecret()).WithStatusSubresource(older, newer).Build()
	reconciler := testReconciler(c, &recordingPowerClient{}, "rack-a")

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: newer.Name}})
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: newer.Name}, &updated))
	require.Equal(t, v1alpha3.OperationPhasePending, updated.Status.Phase)
	require.Contains(t, updated.Status.Message, "waiting for older host operation op-a")
}

func testReconciler(c client.Client, power PowerClientFactory, site string) *Reconciler {
	return &Reconciler{
		Client:                c,
		APIReader:             c,
		Site:                  site,
		PowerClients:          power,
		MaxConcurrentMachines: 10,
		MaxAttempts:           3,
		PollInterval:          time.Millisecond,
		PowerActionTimeout:    time.Minute,
		Now:                   fixedNow,
	}
}

type recordingPowerClient struct {
	mu                      sync.Mutex
	states                  map[string]redfish.PowerState
	disableBootUnsupported  map[string]bool
	httpBootUnsupported     map[string]bool
	httpBootURIAbsent       map[string]bool
	staticIPv4Unsupported   map[string]bool
	biosHTTPBootUnsupported map[string]bool
	clearPowerCapErrors     map[string]error
	resetErrors             map[redfish.ResetType]error
	methodErrors            map[string]error
	calls                   []string
}

func (r *recordingPowerClient) ForMachine(_ context.Context, machine *v1alpha3.Machine) (PowerClient, error) {
	r.mu.Lock()
	defer r.mu.Unlock()

	if err := r.methodErrors["factory"]; err != nil {
		return nil, err
	}

	if r.states == nil {
		r.states = map[string]redfish.PowerState{}
	}

	if _, ok := r.states[machine.Name]; !ok {
		r.states[machine.Name] = redfish.PowerOn
	}

	return &recordingMachinePowerClient{parent: r, machine: machine.Name}, nil
}

type recordingMachinePowerClient struct {
	parent  *recordingPowerClient
	machine string
}

func (c *recordingMachinePowerClient) PowerState(_ context.Context) (redfish.PowerState, error) {
	c.parent.mu.Lock()
	defer c.parent.mu.Unlock()

	return c.parent.states[c.machine], c.parent.methodErrors["state"]
}

func (c *recordingMachinePowerClient) Reset(_ context.Context, resetType redfish.ResetType) error {
	c.parent.mu.Lock()
	defer c.parent.mu.Unlock()

	c.parent.calls = append(c.parent.calls, fmt.Sprintf("%s:%s", c.machine, resetType))
	if err := c.parent.methodErrors[string(resetType)]; err != nil {
		return err
	}

	if err := c.parent.resetErrors[resetType]; err != nil {
		return err
	}

	switch resetType {
	case redfish.ResetForceOff:
		c.parent.states[c.machine] = redfish.PowerOff
	case redfish.ResetOn, redfish.ResetForceRestart:
		c.parent.states[c.machine] = redfish.PowerOn
	}

	return nil
}

func (c *recordingMachinePowerClient) DisableBootOverride(context.Context) error {
	c.parent.mu.Lock()
	defer c.parent.mu.Unlock()

	c.parent.calls = append(c.parent.calls, fmt.Sprintf("%s:DisableBootOverride", c.machine))
	if err := c.parent.methodErrors["disable"]; err != nil {
		return err
	}

	if c.parent.disableBootUnsupported[c.machine] {
		return fmt.Errorf("disable unsupported: %w", redfish.ErrUnsupported)
	}

	return nil
}

func (c *recordingMachinePowerClient) SetBootOverride(_ context.Context, target redfish.BootTarget, enabled redfish.BootEnabled) error {
	c.parent.mu.Lock()
	defer c.parent.mu.Unlock()

	c.parent.calls = append(c.parent.calls, fmt.Sprintf("%s:SetBootOverride:%s:%s", c.machine, target, enabled))

	return c.parent.methodErrors["boot"]
}

func (c *recordingMachinePowerClient) GetBootConfig(context.Context) (redfish.BootConfig, error) {
	c.parent.mu.Lock()
	defer c.parent.mu.Unlock()

	c.parent.calls = append(c.parent.calls, fmt.Sprintf("%s:GetBootConfig", c.machine))

	return redfish.BootConfig{HasHTTPBootURI: !c.parent.httpBootURIAbsent[c.machine]}, nil
}

func (c *recordingMachinePowerClient) SetStaticIPv4(_ context.Context, config redfish.StaticIPv4Config) error {
	c.parent.mu.Lock()
	defer c.parent.mu.Unlock()

	c.parent.calls = append(c.parent.calls, fmt.Sprintf(
		"%s:SetStaticIPv4:%s:%s:%s:%s:%s",
		c.machine,
		config.MAC,
		config.Address,
		config.SubnetMask,
		config.Gateway,
		strings.Join(config.DNS, ","),
	))
	if c.parent.staticIPv4Unsupported[c.machine] {
		return fmt.Errorf("static IPv4 unsupported: %w", redfish.ErrUnsupported)
	}

	return nil
}

func (c *recordingMachinePowerClient) SetHTTPBootOverride(_ context.Context, bootURL string) error {
	c.parent.mu.Lock()
	defer c.parent.mu.Unlock()

	c.parent.calls = append(c.parent.calls, fmt.Sprintf("%s:SetHTTPBootOverride:%s", c.machine, bootURL))
	if c.parent.httpBootUnsupported[c.machine] {
		return fmt.Errorf("http boot unsupported: %w", redfish.ErrUnsupported)
	}

	return nil
}

func (c *recordingMachinePowerClient) SetBIOSStaticIPv4(_ context.Context, config redfish.StaticIPv4Config) error {
	c.parent.mu.Lock()
	defer c.parent.mu.Unlock()

	c.parent.calls = append(c.parent.calls, fmt.Sprintf(
		"%s:SetBIOSStaticIPv4:%s:%s:%s",
		c.machine,
		config.Address,
		config.SubnetMask,
		config.Gateway,
	))

	return nil
}

func (c *recordingMachinePowerClient) SetBIOSHTTPBootURI(_ context.Context, bootURL string) error {
	c.parent.mu.Lock()
	defer c.parent.mu.Unlock()

	c.parent.calls = append(c.parent.calls, fmt.Sprintf("%s:SetBIOSHTTPBootURI:%s", c.machine, bootURL))
	if c.parent.biosHTTPBootUnsupported[c.machine] {
		return fmt.Errorf("BIOS HTTP boot unsupported: %w", redfish.ErrUnsupported)
	}

	return nil
}

func (c *recordingMachinePowerClient) ClearPowerCap(_ context.Context, limitWatts int) error {
	c.parent.mu.Lock()
	defer c.parent.mu.Unlock()

	c.parent.calls = append(c.parent.calls, fmt.Sprintf("%s:ClearPowerCap:%d", c.machine, limitWatts))
	if err := c.parent.clearPowerCapErrors[c.machine]; err != nil {
		return err
	}

	return c.parent.methodErrors["clearPowerCap"]
}

func testScheme(t *testing.T) *runtime.Scheme {
	t.Helper()

	s := runtime.NewScheme()
	require.NoError(t, corev1.AddToScheme(s))
	require.NoError(t, v1alpha3.AddToScheme(s))

	return s
}

func testOperation(name string, kind v1alpha3.OperationKind) *v1alpha3.MachineOperation {
	return &v1alpha3.MachineOperation{
		ObjectMeta: metav1.ObjectMeta{Name: name, CreationTimestamp: fixedNow()},
		Spec:       v1alpha3.MachineOperationSpec{OperationKind: kind},
	}
}

func testBareMetalMachine(name, site string) *v1alpha3.Machine {
	return &v1alpha3.Machine{
		ObjectMeta: metav1.ObjectMeta{Name: name, Labels: map[string]string{siteLabel: site}},
		Spec: v1alpha3.MachineSpec{
			PXE: &v1alpha3.PXESpec{
				Image: "ghcr.io/test/host:v1",
				Redfish: &v1alpha3.RedfishSpec{
					URL:             "https://bmc.example.com",
					Username:        "admin",
					DeviceID:        "1",
					CertFingerprint: "fp",
					PasswordRef:     v1alpha3.RedfishPasswordSelector{Name: "redfish", Namespace: "unbounded-system", Key: "password"},
				},
			},
		},
		Status: v1alpha3.MachineStatus{Redfish: &v1alpha3.RedfishStatus{CertFingerprint: "fp"}},
	}
}

func httpBootLease() v1alpha3.DHCPLease {
	return v1alpha3.DHCPLease{
		MAC:        "aa:bb:cc:dd:ee:01",
		IPv4:       "10.0.0.20",
		SubnetMask: "255.255.255.0",
		Gateway:    "10.0.0.1",
		DNS:        []string{"10.0.0.53"},
	}
}

func testRedfishSecret() *corev1.Secret {
	return &corev1.Secret{
		ObjectMeta: metav1.ObjectMeta{Name: "redfish", Namespace: "unbounded-system"},
		Data:       map[string][]byte{"password": []byte("secret")},
	}
}

func markOperationCondition(t *testing.T, c client.Client, opName, conditionType string, status metav1.ConditionStatus, reason, message string) {
	t.Helper()

	var op v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: opName}, &op))
	apimeta.SetStatusCondition(&op.Status.Conditions, metav1.Condition{
		Type:               conditionType,
		Status:             status,
		Reason:             reason,
		Message:            message,
		ObservedGeneration: op.Generation,
	})
	require.NoError(t, c.Status().Update(context.Background(), &op))
}

func hostReplaceConditions(bootImage, cloudInit metav1.ConditionStatus) []metav1.Condition {
	return []metav1.Condition{
		{Type: v1alpha3.MachineOperationConditionBootLoaderDownloaded, Status: metav1.ConditionUnknown, Reason: "Pending"},
		{Type: v1alpha3.MachineOperationConditionBootImageWritten, Status: bootImage, Reason: reasonForConditionStatus(bootImage)},
		{Type: v1alpha3.MachineOperationConditionCloudInitDone, Status: cloudInit, Reason: reasonForConditionStatus(cloudInit), Message: messageForCloudInitStatus(cloudInit)},
	}
}

func reasonForConditionStatus(status metav1.ConditionStatus) string {
	if status == metav1.ConditionTrue {
		return "Succeeded"
	}

	if status == metav1.ConditionFalse {
		return "Failed"
	}

	return "Pending"
}

func messageForCloudInitStatus(status metav1.ConditionStatus) string {
	if status == metav1.ConditionFalse {
		return "Machine machine-1 first-boot cloud-init failed: modules-final failed"
	}

	return ""
}

func fixedNow() metav1.Time {
	return metav1.NewTime(time.Date(2026, 5, 14, 12, 0, 0, 0, time.UTC))
}

func ptrTo[T any](value T) *T {
	return &value
}

func targetNames(targets []v1alpha3.MachineOperationTargetStatus) []string {
	names := make([]string, 0, len(targets))
	for _, target := range targets {
		names = append(names, target.MachineRef)
	}

	return names
}

func TestReconcilerRebootClearsBootOverrideOnlyWhileOff(t *testing.T) {
	t.Parallel()

	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-reboot-order", v1alpha3.OperationHostHardReboot)
	op.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(testScheme(t)).WithObjects(machine, op).WithStatusSubresource(op).Build()
	power := &recordingPowerClient{states: map[string]redfish.PowerState{machine.Name: redfish.PowerOn}}
	r := testReconciler(c, power, "rack-a")
	req := ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}}

	for range 4 {
		_, err := r.Reconcile(t.Context(), req)
		require.NoError(t, err)
	}

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &updated))
	require.Equal(t, v1alpha3.OperationPhaseComplete, updated.Status.Phase)
	require.Equal(t, []string{"machine-1:ForceOff", "machine-1:DisableBootOverride", "machine-1:On"}, power.calls)
}

func TestReconcilerDoesNotChangeBootOverrideWhileHostBoots(t *testing.T) {
	t.Parallel()

	// Some BMCs, such as HPE iLO, reject boot override changes while the host
	// is in POST. Waiting for the host to come up must not touch the override.
	postErr := errors.New(`Redfish PATCH /redfish/v1/Systems/1 returned HTTP 400: {"MessageId":"iLO.2.32.UnableToModifyDuringSystemPOST"}`)

	for _, tc := range []struct {
		kind  v1alpha3.OperationKind
		state redfish.PowerState
		phase v1alpha3.OperationPhase
	}{
		{v1alpha3.OperationHostHardReboot, redfish.PowerOn, v1alpha3.OperationPhaseComplete},
		{v1alpha3.OperationHostHardReboot, redfish.PowerState("PoweringOn"), v1alpha3.OperationPhaseInProgress},
		{v1alpha3.OperationHostPowerOn, redfish.PowerOn, v1alpha3.OperationPhaseComplete},
		{v1alpha3.OperationHostPowerOn, redfish.PowerState("PoweringOn"), v1alpha3.OperationPhaseInProgress},
	} {
		t.Run(string(tc.kind)+"/"+string(tc.state), func(t *testing.T) {
			t.Parallel()

			machine := testBareMetalMachine("machine-1", "rack-a")
			op := testOperation("op-post", tc.kind)
			op.Spec.MachineRef = machine.Name
			op.Status.Targets = []v1alpha3.MachineOperationTargetStatus{{
				MachineRef:    machine.Name,
				Phase:         v1alpha3.OperationPhaseInProgress,
				Stage:         v1alpha3.OperationStageWaitingOn,
				Attempts:      2,
				LastAttemptAt: ptrTo(metav1.NewTime(fixedNow().Add(-30 * time.Second))),
				StartedAt:     ptrTo(fixedNow()),
			}}

			c := fake.NewClientBuilder().WithScheme(testScheme(t)).WithObjects(machine, op).WithStatusSubresource(op).Build()
			power := &recordingPowerClient{
				states:       map[string]redfish.PowerState{machine.Name: tc.state},
				methodErrors: map[string]error{"disable": postErr},
			}
			r := testReconciler(c, power, "rack-a")

			_, err := r.Reconcile(t.Context(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
			require.NoError(t, err)

			var updated v1alpha3.MachineOperation
			require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &updated))
			require.Equal(t, tc.phase, updated.Status.Phase)
			require.Equal(t, int32(2), updated.Status.Targets[0].Attempts)
			require.Empty(t, power.calls)
		})
	}
}

func TestReconcilerPowerOnClearsBootOverrideBeforeOn(t *testing.T) {
	t.Parallel()

	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-poweron-order", v1alpha3.OperationHostPowerOn)
	op.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(testScheme(t)).WithObjects(machine, op).WithStatusSubresource(op).Build()
	power := &recordingPowerClient{states: map[string]redfish.PowerState{machine.Name: redfish.PowerOff}}
	r := testReconciler(c, power, "rack-a")
	req := ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}}

	for range 2 {
		_, err := r.Reconcile(t.Context(), req)
		require.NoError(t, err)
	}

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &updated))
	require.Equal(t, v1alpha3.OperationPhaseComplete, updated.Status.Phase)
	require.Equal(t, []string{"machine-1:DisableBootOverride", "machine-1:On"}, power.calls)
}

func TestReconcilerHostClearPowerCapSuccess(t *testing.T) {
	t.Parallel()

	for _, tc := range []struct {
		name       string
		params     map[string]string
		wantCalled string
	}{
		{"defaultLimit", nil, "machine-1:ClearPowerCap:0"},
		{"explicitLimit", map[string]string{"limitWatts": "4000"}, "machine-1:ClearPowerCap:4000"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()

			machine := testBareMetalMachine("machine-1", "rack-a")
			machine.Generation = 4
			op := testOperation("op-clear-cap", v1alpha3.OperationHostClearPowerCap)
			op.Spec.MachineRef = machine.Name
			op.Spec.Parameters = tc.params

			c := fake.NewClientBuilder().WithScheme(testScheme(t)).WithObjects(machine, op).WithStatusSubresource(op).Build()
			power := &recordingPowerClient{}
			r := testReconciler(c, power, "rack-a")

			_, err := r.Reconcile(t.Context(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
			require.NoError(t, err)

			var updated v1alpha3.MachineOperation
			require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &updated))
			require.Equal(t, v1alpha3.OperationPhaseComplete, updated.Status.Phase)
			require.Equal(t, int64(4), updated.Status.ObservedMachineGeneration)
			require.Equal(t, []string{tc.wantCalled}, power.calls)
		})
	}
}

func TestReconcilerHostClearPowerCapFailsImmediately(t *testing.T) {
	t.Parallel()

	for _, tc := range []struct {
		name       string
		params     map[string]string
		err        error
		wantReason string
		wantCalls  int
	}{
		{
			name:       "unsupportedBMC",
			err:        fmt.Errorf("slot 7: %w", redfish.ErrUnsupported),
			wantReason: reasonUnsupportedTarget,
			wantCalls:  1,
		},
		{
			name:       "refusedByRack",
			err:        fmt.Errorf("%w: slot 7 power alert is active", redfish.ErrPowerCapRefused),
			wantReason: reasonPowerCapRefused,
			wantCalls:  1,
		},
		{
			name:       "invalidLimitNonInteger",
			params:     map[string]string{"limitWatts": "six-thousand"},
			wantReason: reasonInvalidParameters,
			wantCalls:  0,
		},
		{
			name:       "invalidLimitOutOfRange",
			params:     map[string]string{"limitWatts": "65535"},
			wantReason: reasonInvalidParameters,
			wantCalls:  0,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()

			machine := testBareMetalMachine("machine-1", "rack-a")
			op := testOperation("op-clear-cap-fail", v1alpha3.OperationHostClearPowerCap)
			op.Spec.MachineRef = machine.Name
			op.Spec.Parameters = tc.params

			c := fake.NewClientBuilder().WithScheme(testScheme(t)).WithObjects(machine, op).WithStatusSubresource(op).Build()

			power := &recordingPowerClient{}
			if tc.err != nil {
				power.clearPowerCapErrors = map[string]error{machine.Name: tc.err}
			}

			r := testReconciler(c, power, "rack-a")

			_, err := r.Reconcile(t.Context(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
			require.NoError(t, err)

			var updated v1alpha3.MachineOperation
			require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &updated))
			require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Phase)
			require.Len(t, updated.Status.Targets, 1)
			require.Contains(t, updated.Status.Targets[0].Message, tc.wantReason)
			require.Len(t, power.calls, tc.wantCalls)
		})
	}
}

func TestReconcilerHostClearPowerCapRetriesTransientAndNotReady(t *testing.T) {
	t.Parallel()

	machine := testBareMetalMachine("machine-1", "rack-a")
	op := testOperation("op-clear-cap-retry", v1alpha3.OperationHostClearPowerCap)
	op.Spec.MachineRef = machine.Name

	c := fake.NewClientBuilder().WithScheme(testScheme(t)).WithObjects(machine, op).WithStatusSubresource(op).Build()
	power := &recordingPowerClient{
		clearPowerCapErrors: map[string]error{
			machine.Name: fmt.Errorf("slot 7: %w", redfish.ErrNotReady),
		},
	}
	r := testReconciler(c, power, "rack-a")
	r.MaxAttempts = 2
	req := ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}}

	_, err := r.Reconcile(t.Context(), req)
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &updated))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.Zero(t, updated.Status.Targets[0].Attempts, "ErrNotReady must not consume attempts")

	power.mu.Lock()
	power.clearPowerCapErrors[machine.Name] = errors.New("temporary timeout")
	power.mu.Unlock()

	for range 2 {
		_, err = r.Reconcile(t.Context(), req)
		require.NoError(t, err)
	}

	require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &updated))
	require.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.Equal(t, int32(2), updated.Status.Targets[0].Attempts)

	_, err = r.Reconcile(t.Context(), req)
	require.NoError(t, err)

	require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(op), &updated))
	require.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Contains(t, updated.Status.Targets[0].Message, "temporary timeout")
}
