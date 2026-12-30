// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/json"
	"encoding/pem"
	"errors"
	"fmt"
	"math/big"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/tools/events"
	clocktesting "k8s.io/utils/clock/testing"
	"k8s.io/utils/ptr"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/contract"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/drain"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/identity"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/omaha"
)

// harness is one ACL node, acl-1, in Site edge, with a fake Nebraska, a fake
// drain, and the test playing the node's agent.
type harness struct {
	t        *testing.T
	client   client.Client
	clock    *clocktesting.FakePassiveClock
	nebraska *fakeNebraska
	drainer  *fakeDrainer
	r        *Reconciler
	// patchErr, when set, fails the patches it returns an error for, as the
	// API server or an admission policy would.
	patchErr func(client.Object) error
	// cached, when set, is the Machine List returns, as a cache that hasn't
	// seen the latest write would.
	cached *unboundedv1alpha3.Machine
}

func newHarness(t *testing.T) *harness {
	t.Helper()

	h := &harness{
		t:        t,
		clock:    clocktesting.NewFakePassiveClock(start),
		nebraska: &fakeNebraska{result: omaha.Result{Kind: omaha.Granted, Version: newer}},
		drainer:  &fakeDrainer{workloads: []drain.Workload{{Kind: "Deployment", Namespace: "apps", Name: "web", Available: 3}}},
	}
	h.client = testClientWith(t, interceptor.Funcs{
		Patch: func(ctx context.Context, c client.WithWatch, obj client.Object, patch client.Patch, opts ...client.PatchOption) error {
			if h.patchErr != nil {
				if err := h.patchErr(obj); err != nil {
					return err
				}
			}

			return c.Patch(ctx, obj, patch, opts...)
		},
		List: func(ctx context.Context, c client.WithWatch, list client.ObjectList, opts ...client.ListOption) error {
			if err := c.List(ctx, list, opts...); err != nil {
				return err
			}

			if machines, ok := list.(*unboundedv1alpha3.MachineList); ok && h.cached != nil {
				machines.Items = []unboundedv1alpha3.Machine{*h.cached.DeepCopy()}
			}

			return nil
		},
	}, testSite("edge", nil), testNode(t, "acl-1", "edge", running), testMachine(t, "acl-1", &State{Phase: PhaseChecking}))
	h.r = &Reconciler{
		Client: h.client, Reader: h.client, Namespace: "unbounded-system", Keys: Keys,
		Nebraska: h.nebraska, Drainer: h.drainer, Clock: h.clock, Recorder: events.NewFakeRecorder(100),
		Wake: NewWakeup(), Writes: &Writes{},
	}

	return h
}

// settings returns Site edge's settings.
func (h *harness) settings() Settings {
	h.t.Helper()

	var site unboundedv1alpha3.Site
	require.NoError(h.t, h.client.Get(h.t.Context(), client.ObjectKey{Name: "edge"}, &site))

	settings, ok := SettingsFor(&site)
	require.True(h.t, ok)

	return settings
}

// reconcile runs one pass, and returns the node's state after it.
func (h *harness) reconcile() State {
	h.t.Helper()

	require.NoError(h.t, h.tryReconcile())

	return stateOf(h.t, h.client, "acl-1")
}

func (h *harness) tryReconcile() error {
	_, err := h.r.Reconcile(h.t.Context(), reconcile.Request{NamespacedName: types.NamespacedName{Name: "acl-1"}})

	return err
}

// deleteNode deletes the node's Node, as a rebuild does.
func (h *harness) deleteNode() {
	h.t.Helper()

	require.NoError(h.t, h.client.Delete(h.t.Context(), h.node()))
}

// rebuildNode replaces the node's Node, if it exists, with a new one.
func (h *harness) rebuildNode() {
	h.t.Helper()

	var old corev1.Node
	if err := h.client.Get(h.t.Context(), client.ObjectKey{Name: "acl-1"}, &old); err == nil {
		require.NoError(h.t, h.client.Delete(h.t.Context(), &old))
	}

	node := testNode(h.t, "acl-1", "edge", running)
	node.UID = "acl-1-rebuilt"
	require.NoError(h.t, h.client.Create(h.t.Context(), node))
}

func (h *harness) node() *corev1.Node {
	h.t.Helper()

	return nodeOf(h.t, h.client, "acl-1")
}

func (h *harness) request() contract.Request {
	h.t.Helper()

	var request contract.Request
	require.NoError(h.t, json.Unmarshal([]byte(h.node().Annotations[h.r.Keys.Request]), &request))

	return request
}

func (h *harness) updateNode(change func(*corev1.Node)) {
	h.t.Helper()

	node := h.node()
	change(node)
	require.NoError(h.t, h.client.Update(h.t.Context(), node))
}

// agentAnswers writes the agent's status for its current request under key.
func (h *harness) agentAnswers(key string, code contract.Code) {
	h.t.Helper()

	h.agentAnswersTo(h.request(), key, code)
}

// agentAnswersTo writes the agent's status for request under key.
func (h *harness) agentAnswersTo(request contract.Request, key string, code contract.Code) {
	h.t.Helper()

	operation := request.Operation

	if strings.HasSuffix(key, "/update-commit-status") {
		operation = contract.OperationCommit
	}

	value, err := json.Marshal(contract.Status{
		SchemaVersion: contract.SchemaVersion, NodeUpdateID: request.NodeUpdateID, OperationID: request.OperationID,
		Operation: operation, Code: code, Message: string(code), StartedUTC: h.clock.Now(), LastUpdatedUTC: h.clock.Now(),
	})
	require.NoError(h.t, err)

	h.updateNode(func(node *corev1.Node) { node.Annotations[key] = string(value) })
}

// agentRestartsInto makes the agent restart the node into version, and report
// its commit with code.
func (h *harness) agentRestartsInto(version string, code contract.Code) {
	h.t.Helper()

	h.agentRestartsAfter(h.request(), version, code)
}

// agentRestartsAfter makes the agent restart the node into version after the
// finalize request, and report its commit with code.
func (h *harness) agentRestartsAfter(finalize contract.Request, version string, code contract.Code) {
	h.t.Helper()

	h.agentAnswersTo(finalize, h.r.Keys.CommitStatus, code)
	h.setVersion(version)
}

func (h *harness) setVersion(version string) {
	h.t.Helper()

	h.updateNode(func(node *corev1.Node) {
		node.Annotations[names.AgentInfoAnnotation] = testNode(h.t, "acl-1", "edge", version).Annotations[names.AgentInfoAnnotation]
	})
}

// replaceHost changes the Nebraska instance without replacing the Node.
func (h *harness) replaceHost() {
	h.t.Helper()

	info, err := identity.NewAgentInfo("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", running)
	require.NoError(h.t, err)
	value, err := info.Marshal()
	require.NoError(h.t, err)
	h.updateNode(func(node *corev1.Node) { node.Annotations[names.AgentInfoAnnotation] = value })
}

// recordCheck runs checking's first pass, which records the check without
// sending it.
func (h *harness) recordCheck() State {
	h.t.Helper()

	state := h.reconcile()
	require.Equal(h.t, PhaseChecking, state.Phase, state.Reason)
	require.NotNil(h.t, state.Grant, "the check is recorded")
	require.Empty(h.t, h.nebraska.checks, "and not sent yet")

	return state
}

// setUpdateTimeout changes the Site's Nebraska update timeout.
func (h *harness) setUpdateTimeout(timeout time.Duration) {
	h.t.Helper()

	var site unboundedv1alpha3.Site
	require.NoError(h.t, h.client.Get(h.t.Context(), client.ObjectKey{Name: "edge"}, &site))

	site.Spec.Components.CenterPivot.UpdateTimeout = &metav1.Duration{Duration: timeout}
	require.NoError(h.t, h.client.Update(h.t.Context(), &site))
}

func (h *harness) tainted() bool {
	h.t.Helper()

	return hasTaint(h.node())
}

func (h *harness) wait(d time.Duration) {
	h.clock.SetTime(h.clock.Now().Add(d))
}

// runTo takes the node through a successful update until it reaches phase.
func (h *harness) runTo(phase Phase) State {
	h.t.Helper()

	steps := []struct {
		phase Phase
		agent func()
	}{
		// Checking records its check, then sends it.
		{PhaseChecking, func() {}},
		{PhaseStaging, func() {}},
		{PhaseDraining, func() { h.agentAnswers(h.r.Keys.Status, contract.CodeSuccess) }},
		{PhaseFinalizing, func() {}},
		{PhaseRestarting, func() { h.agentAnswers(h.r.Keys.Status, contract.CodeSuccess) }},
		{PhaseRecovering, func() { h.agentRestartsInto(newer, contract.CodeSuccess) }},
	}

	// Start from the step after the node's phase. A node in Checking that
	// hasn't recorded its check starts at that step.
	current := stateOf(h.t, h.client, "acl-1")
	for i, step := range steps {
		if step.phase == current.Phase && (current.Phase != PhaseChecking || current.Grant != nil) {
			steps = steps[i+1:]

			break
		}
	}

	for _, step := range steps {
		step.agent()

		state := h.reconcile()
		require.Equal(h.t, step.phase, state.Phase, state.Reason)

		if step.phase == phase {
			return state
		}
	}

	h.t.Fatalf("no step reaches %s", phase)

	return State{}
}

func TestUpdateUsesOnlyTheConfiguredTridentAnnotations(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.r.Keys = contract.KeysFor("updates.example.com")
	h.updateNode(func(node *corev1.Node) { node.Annotations[Keys.Request] = "unrelated" })

	// Even a success with matching IDs under another prefix cannot authorize a drain or reboot.
	h.runTo(PhaseStaging)
	stage := h.request()
	h.agentAnswers(Keys.Status, contract.CodeSuccess)
	require.Equal(t, PhaseStaging, h.reconcile().Phase)

	stale := stage
	stale.NodeUpdateID = "550e8400-e29b-41d4-a716-446655440000"
	h.agentAnswersTo(stale, h.r.Keys.Status, contract.CodeSuccess)
	require.Equal(t, PhaseStaging, h.reconcile().Phase, "a reused operation ID cannot answer another update")
	assert.False(t, h.tainted())
	h.restart()
	assert.Equal(t, PhaseStaging, h.reconcile().Phase)
	assert.Equal(t, stage, h.request())
	h.runTo(PhaseFinalizing)
	finalize := h.request()
	assert.Equal(t, stage.NodeUpdateID, finalize.NodeUpdateID)
	assert.NotEqual(t, stage.OperationID, finalize.OperationID)
	assert.Equal(t, requestSource(&stage), requestSource(&finalize))
	assert.Equal(t, stage.TargetVersion, finalize.TargetVersion)
	h.agentAnswers(Keys.Status, contract.CodeSuccess)
	require.Equal(t, PhaseFinalizing, h.reconcile().Phase)
	h.runTo(PhaseRestarting)
	h.setVersion(newer)
	h.agentAnswersTo(stage, h.r.Keys.CommitStatus, contract.CodeSuccess)
	require.Equal(t, PhaseRestarting, h.reconcile().Phase, "a commit must refer to the finalize operation")
	h.agentAnswers(Keys.CommitStatus, contract.CodeSuccess)
	require.Equal(t, PhaseRestarting, h.reconcile().Phase)
	h.runTo(PhaseRecovering)
	h.drainer.recovered = true
	h.reconcile()
	h.wait(DefaultSettleTime)
	require.Equal(t, PhaseIdle, h.reconcile().Phase)
	annotations := h.node().Annotations
	assert.NotContains(t, annotations, h.r.Keys.Request)
	assert.Equal(t, "unrelated", annotations[Keys.Request])
	assert.Contains(t, annotations, names.AgentInfoAnnotation)
}

func TestUnrecognizedFinalizeResultKeepsTheNodeDrained(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.r.Keys = contract.KeysFor("updates.example.com")
	h.runTo(PhaseFinalizing)
	h.agentAnswers(h.r.Keys.Status, contract.Code("UnknownResult"))
	require.Equal(t, PhaseFinalizing, h.reconcile().Phase)
	assert.True(t, h.tainted())
	h.wait(h.settings().StatusDeadline)
	state := h.reconcile()
	require.Equal(t, PhaseHeld, state.Phase)
	assert.True(t, state.UsesSlot())
	assert.True(t, h.tainted())
	assert.NotContains(t, h.node().Annotations, h.r.Keys.Request)
	assert.NotNil(t, state.EndGrant)
}

func TestChangingPrefixCannotMoveAnOutstandingRequest(t *testing.T) {
	t.Parallel()

	other := contract.KeysFor("updates.example.com")

	for _, legacy := range []bool{true, false} {
		t.Run(fmt.Sprintf("legacy=%t", legacy), func(t *testing.T) {
			t.Parallel()

			original, replacement := other, Keys
			if legacy {
				original, replacement = Keys, other
			}

			h := newHarness(t)
			h.r.Keys = original

			state := h.runTo(PhaseFinalizing)
			if legacy {
				state.RequestKey = ""
				require.NoError(t, writeState(t.Context(), h.client, h.r.Writes, machineOf(t, h.client, "acl-1"), state))
			}

			h.restart()
			h.r.Keys = replacement
			require.ErrorContains(t, h.tryReconcile(), original.Request)
			assert.NotContains(t, h.node().Annotations, replacement.Request)
			assert.True(t, h.tainted())
			assert.Equal(t, state, stateOf(t, h.client, "acl-1"))
			h.r.Keys = original
			assert.Equal(t, *state.Request, h.request())
			h.runTo(PhaseRecovering)
		})
	}
}

func TestCleanupAfterLabelAndPrefixChange(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	other := contract.KeysFor("updates.example.com")
	h.r.Keys = other
	h.runTo(PhaseStaging)
	h.agentAnswers(other.Status, contract.CodeOperationFailed)
	h.patchErr = nodeConflict
	require.Equal(t, PhaseIdle, h.reconcile().Phase)
	require.Contains(t, h.node().Annotations, other.Request)
	h.patchErr = nil
	h.updateNode(func(n *corev1.Node) { delete(n.Labels, names.ManagedLabel) })
	h.restart()
	h.r.Keys = Keys
	require.ErrorContains(t, h.tryReconcile(), other.Request)
	assert.Nil(t, stateOf(t, h.client, "acl-1").EndGrant, "the prefix doesn't affect Nebraska cleanup")
	assert.Len(t, h.nebraska.failures, 1)
	assert.Contains(t, h.node().Annotations, other.Request)
	h.updateNode(func(n *corev1.Node) { n.Labels[names.ManagedLabel] = "true" })
	h.wait(24 * time.Hour)
	scheduler := &Scheduler{Client: h.client, Clock: h.clock}
	require.NoError(t, scheduler.Schedule(t.Context()))
	assert.Equal(t, PhaseIdle, stateOf(t, h.client, "acl-1").Phase)
	assert.Contains(t, machineOf(t, h.client, "acl-1").Finalizers, names.GrantFinalizer)
	h.updateNode(func(n *corev1.Node) { delete(n.Labels, names.ManagedLabel) })
	h.r.Keys = other
	h.reconcile()
	assert.NotContains(t, h.node().Annotations, other.Request)
	assert.NotContains(t, machineOf(t, h.client, "acl-1").Finalizers, names.GrantFinalizer)

	// A subsequent request under the same key belongs to the new owner.
	foreign := contract.NewRequest(contract.OperationStage, "", newer, contract.Source{Server: "https://example.com", AppID: "app", Track: "stable"})
	value, err := foreign.Marshal()
	require.NoError(t, err)
	h.updateNode(func(n *corev1.Node) { n.Annotations[other.Request] = value })
	h.reconcile()
	assert.Equal(t, value, h.node().Annotations[other.Request])
}

func TestUnenrolledNodeWithoutState(t *testing.T) {
	t.Parallel()

	for _, keys := range []contract.Keys{Keys, contract.KeysFor("updates.example.com")} {
		t.Run(keys.Request, func(t *testing.T) {
			t.Parallel()

			node := testNode(t, "acl-1", "edge", running)
			delete(node.Labels, names.ManagedLabel)
			node.Annotations[keys.Request] = "outstanding"
			c := testClient(t, testSite("edge", nil), node, testMachine(t, "acl-1", nil))
			r := &Reconciler{Client: c, Reader: c, Keys: keys, Clock: clocktesting.NewFakePassiveClock(start)}
			_, err := r.Reconcile(t.Context(), reconcile.Request{NamespacedName: types.NamespacedName{Name: node.Name}})
			require.NoError(t, err)
			_, remains := nodeOf(t, c, node.Name).Annotations[keys.Request]
			assert.Equal(t, keys != Keys, remains, "only the default request key belongs exclusively to centerpivot")
		})
	}
}

func TestAnUpdateFromCheckToIdle(t *testing.T) {
	t.Parallel()

	h := newHarness(t)

	state := h.runTo(PhaseStaging)
	assert.Equal(t, newer, state.TargetVersion)
	require.NotNil(t, state.Grant)
	assert.Equal(t, start, state.Grant.At)
	assert.Equal(t, contract.OperationStage, h.request().Operation)
	assert.Equal(t, newer, h.request().TargetVersion)
	assert.Equal(t, "stable", h.request().Track)
	assert.False(t, h.tainted(), "the node keeps running while it stages")

	require.Len(t, h.nebraska.checks, 1)
	assert.Equal(t, running, h.nebraska.checks[0].Version)
	assert.Equal(t, "ebb9a2bb-9365-d34e-133f-8da0664e7366", h.nebraska.checks[0].MachineID)

	stage := h.request()
	state = h.runTo(PhaseDraining)
	assert.Equal(t, h.drainer.workloads, state.Workloads, "the workloads are recorded before their pods move")
	assert.True(t, h.tainted())

	h.drainer.left = 2
	assert.Equal(t, PhaseDraining, h.reconcile().Phase, "pods left to move")

	h.drainer.left = 0

	h.runTo(PhaseFinalizing)
	assert.Equal(t, contract.OperationFinalize, h.request().Operation)
	assert.Equal(t, stage.NodeUpdateID, h.request().NodeUpdateID, "the finalize continues the staged update")
	assert.True(t, h.tainted())

	h.runTo(PhaseRestarting)

	// Back from the restart, the node waits for its version in agent-info.
	h.agentAnswers(Keys.CommitStatus, contract.CodeSuccess)
	assert.Equal(t, PhaseRestarting, h.reconcile().Phase)

	state = h.runTo(PhaseRecovering)
	assert.False(t, h.tainted(), "the taint goes before the workloads recover")
	assert.NotNil(t, state.Grant, "held until Nebraska is seen to have recorded the update's end")
	require.NotNil(t, state.Confirm, "the check that confirms it is recorded before it's sent")
	assert.Equal(t, newer, state.Confirm.Version, "as the node at the version it restarted into")
	assert.Len(t, h.nebraska.checks, 1)
	assert.Empty(t, h.r.Wake, "the node still uses its slot")

	state = h.reconcile()
	assert.Equal(t, PhaseRecovering, state.Phase, "the workloads haven't recovered")
	require.Len(t, h.nebraska.checks, 2)
	assert.Equal(t, newer, h.nebraska.checks[1].Version)
	assert.Nil(t, state.Grant, "Nebraska has no update in progress, and grants none")
	assert.Nil(t, state.Confirm)

	h.drainer.recovered = true
	state = h.reconcile()
	assert.Equal(t, PhaseRecovering, state.Phase, "the settle time hasn't passed")
	assert.Equal(t, start, state.RecoveredAt)

	h.wait(DefaultSettleTime)

	state = h.reconcile()
	assert.Equal(t, PhaseIdle, state.Phase)
	assert.Equal(t, start, state.LastCheck)
	assert.Zero(t, state.Attempts)
	assert.Nil(t, state.EndGrant)
	assert.Empty(t, h.nebraska.failures, "a finished update leaves no grant to end")
	assert.Empty(t, h.nebraska.successes, "the agent reported it finished")
	assert.NotContains(t, h.node().Annotations, Keys.Request, "an Idle node carries no request")
	assert.Len(t, h.r.Wake, 1, "the freed slot wakes the scheduler")
}

// TestConfirmingTheUpdatesEnd checks what the check after the restart does
// with each of Nebraska's answers: trident-acl-agent reports the update
// finished together with an update check of its own, which can take the
// node's next grant, and its report can fail to reach Nebraska.
func TestConfirmingTheUpdatesEnd(t *testing.T) {
	t.Parallel()

	const next = "202607.13.0"

	for name, result := range map[string]omaha.Result{
		"the agent's report took the next grant": {Kind: omaha.Granted, Version: next},
		// Nebraska granted it, then failed to describe its package.
		"the answer may hold the next grant without offering it": {Kind: omaha.Unusable, Status: "error-internal"},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.runTo(PhaseRecovering)

			// The channel moved during the update, or the node reached a floor.
			h.nebraska.result = result

			state := h.reconcile()
			assert.Equal(t, PhaseRecovering, state.Phase, "the workloads still recover")
			assert.Nil(t, state.Grant)
			assert.Nil(t, state.Confirm)
			require.NotNil(t, state.EndGrant, "the grant nothing would finish is ended")
			assert.Equal(t, newer, state.EndGrant.Version)

			assert.Nil(t, h.reconcile().EndGrant)
			require.Len(t, h.nebraska.failures, 1)
			assert.Equal(t, h.nebraska.checks[1], h.nebraska.failures[0], "the report repeats the check")
		})
	}

	t.Run("a rollout policy's refusal shows Nebraska recorded the end", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseRecovering)

		// Nebraska applies the policy only to a node with no update granted
		// or in progress. Trying again would take the next grant once the
		// limit lifts.
		h.nebraska.result = omaha.Result{Kind: omaha.Refused, Status: "error-maxConcurrentUpdatesLimitReached"}

		state := h.reconcile()
		assert.Nil(t, state.Grant)
		assert.Nil(t, state.Confirm)
		assert.Nil(t, state.EndGrant)

		h.reconcile()
		assert.Len(t, h.nebraska.checks, 2, "the confirmation isn't sent again")
		assert.Empty(t, h.nebraska.failures)
	})

	t.Run("a refusal before Nebraska looks at the node is tried again", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseRecovering)
		h.nebraska.result = omaha.Result{Kind: omaha.Refused, Status: "error-instanceRegistrationFailed"}

		state := h.reconcile()
		assert.NotNil(t, state.Grant)
		require.NotNil(t, state.Confirm, "the refusal shows nothing about the node")

		// The agent's report didn't reach Nebraska either.
		h.nebraska.result = omaha.Result{Kind: omaha.InProgress}

		state = h.reconcile()
		assert.Nil(t, state.Grant)
		assert.Nil(t, state.Confirm)
		assert.Nil(t, state.EndGrant)
		assert.Len(t, h.nebraska.successes, 1, "the update is reported finished")
	})

	t.Run("the agent's report didn't reach Nebraska", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseRecovering)
		h.nebraska.result = omaha.Result{Kind: omaha.InProgress}

		state := h.reconcile()
		assert.Nil(t, state.Grant)
		assert.Nil(t, state.Confirm)
		assert.Nil(t, state.EndGrant, "the update finished, so it isn't reported failed")
		require.Len(t, h.nebraska.successes, 1)
		assert.Equal(t, newer, h.nebraska.successes[0].Version)
		assert.Equal(t, []string{running}, h.nebraska.successFrom)
		assert.Empty(t, h.nebraska.failures)
	})

	t.Run("a finished update Nebraska doesn't acknowledge is reported again", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseRecovering)
		h.nebraska.result = omaha.Result{Kind: omaha.InProgress}
		h.nebraska.successErr = assert.AnError

		assert.NotNil(t, h.reconcile().Confirm)

		h.nebraska.successErr = nil
		assert.Nil(t, h.reconcile().Confirm)
		assert.Len(t, h.nebraska.successes, 2)
	})

	for name, fail := range map[string]func(*fakeNebraska){
		"Nebraska doesn't answer": func(n *fakeNebraska) { n.err = assert.AnError },
		"Nebraska refuses before looking at the node": func(n *fakeNebraska) {
			n.result = omaha.Result{Kind: omaha.Refused, Status: "error-unknownApplicationOrGroup"}
		},
	} {
		t.Run(name+" until the node is done recovering", func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.runTo(PhaseRecovering)
			fail(h.nebraska)

			state := h.reconcile()
			assert.NotNil(t, state.Confirm, "tried again at the next pass")

			h.drainer.recovered = true
			require.Equal(t, PhaseRecovering, h.reconcile().Phase)
			h.wait(DefaultSettleTime)

			state = h.reconcile()
			assert.Equal(t, PhaseIdle, state.Phase)
			require.NotNil(t, state.EndGrant, "a check that may have taken a grant is ended")
			assert.Equal(t, newer, state.EndGrant.Version)
		})
	}
}

func TestCheckingGivesTheSlotBack(t *testing.T) {
	t.Parallel()

	t.Run("a node that can't be drained isn't checked", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.drainer.blocked = assert.AnError

		state := h.reconcile()
		assert.Equal(t, PhaseIdle, state.Phase)
		assert.Contains(t, state.Reason, "can't be drained")
		assert.Equal(t, start, state.LastCheck)
		assert.Empty(t, h.nebraska.checks, "no grant was taken")
	})

	for name, result := range map[string]omaha.Result{
		"no update":       {Kind: omaha.NoUpdate},
		"a refused check": {Kind: omaha.Refused, Status: "error-rateLimited"},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.nebraska.result = result
			h.recordCheck()

			state := h.reconcile()
			assert.Equal(t, PhaseIdle, state.Phase)
			assert.Equal(t, start, state.LastCheck)
			assert.Nil(t, state.EndGrant, "Nebraska granted nothing")
			assert.NotContains(t, h.node().Annotations, Keys.Request)
		})
	}

	t.Run("a check whose answer is lost ends any grant it took", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.nebraska.err = assert.AnError
		h.recordCheck()

		state := h.reconcile()
		assert.Equal(t, PhaseIdle, state.Phase)
		assert.NotNil(t, state.EndGrant)
	})

	for name, err := range map[string]error{
		"a check that was never sent":                 fmt.Errorf("send request: %w: connection refused", omaha.ErrNotSent),
		"a check something other than Omaha answered": fmt.Errorf("HTTP 404: %w", omaha.ErrNotOmaha),
	} {
		t.Run(name+" took no grant", func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.nebraska.err = err
			h.recordCheck()

			state := h.reconcile()
			assert.Equal(t, PhaseIdle, state.Phase)
			assert.Contains(t, state.Reason, "didn't reach Nebraska")
			assert.Nil(t, state.EndGrant, "a wrong URL doesn't leave a grant to end that never could be")
			assert.Equal(t, start, state.LastCheck, "checked again a check interval later")
		})
	}

	t.Run("an update in progress is ended", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.nebraska.result = omaha.Result{Kind: omaha.InProgress}
		h.recordCheck()

		state := h.reconcile()
		assert.Equal(t, PhaseIdle, state.Phase)
		require.NotNil(t, state.EndGrant)

		assert.Nil(t, h.reconcile().EndGrant)
		require.Len(t, h.nebraska.failures, 1)
		assert.Equal(t, h.nebraska.checks[0], h.nebraska.failures[0], "the report repeats the check")
	})

	t.Run("an answer that may hold a grant without offering it ends it", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		// Nebraska granted the update, then failed to describe its package.
		h.nebraska.result = omaha.Result{Kind: omaha.Unusable, Status: "error-internal"}
		h.recordCheck()

		state := h.reconcile()
		assert.Equal(t, PhaseIdle, state.Phase)
		assert.Contains(t, state.Reason, "error-internal")
		require.NotNil(t, state.EndGrant, "even the check's first send may have taken it")
	})
}

func TestOnlyNewerVersionsAreStaged(t *testing.T) {
	t.Parallel()

	for name, offered := range map[string]string{
		"rollback":                "202606.9.0",
		"prerelease":              running + "-rc.1",
		"build metadata only":     running + "+build.2",
		"malformed":               "v" + newer,
		"running version changed": "202607.1.0",
	} {
		for _, path := range []string{"first check", "repeat check", "refused stage"} {
			t.Run(name+"/"+path, func(t *testing.T) {
				t.Parallel()

				h := newHarness(t)
				recorded := h.recordCheck()
				want := PhaseIdle

				switch path {
				case "repeat check":
					h.patchErr = machineConflict
					require.Error(t, h.tryReconcile())
					h.patchErr = nil
				case "refused stage":
					h.runTo(PhaseStaging)
					h.agentAnswers(Keys.Status, contract.CodeInvalidRequest)

					want = PhaseHeld
				}

				if name == "running version changed" {
					h.setVersion("202607.2.0")
				}

				h.nebraska.result.Version = offered
				state := h.reconcile()
				require.Equal(t, want, state.Phase)

				if want == PhaseHeld {
					assert.Contains(t, state.Reason, string(contract.CodeInvalidRequest), "keep the agent's message")
				}

				assert.NotContains(t, h.node().Annotations, Keys.Request)
				assert.Equal(t, recorded.Grant, state.EndGrant)
				assert.Nil(t, h.reconcile().EndGrant)
				assert.Equal(t, []omaha.Check{recorded.Grant.check()}, h.nebraska.failures)
			})
		}
	}

	t.Run("a newer prerelease keeps its build metadata", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.nebraska.result.Version = newer + "-rc.1+build.2"
		h.runTo(PhaseStaging)
		assert.Equal(t, h.nebraska.result.Version, h.request().TargetVersion)
	})
}

func TestFailures(t *testing.T) {
	t.Parallel()

	tests := []struct {
		name     string
		at       Phase
		fail     func(h *harness)
		want     Phase
		tainted  bool
		attempts int
		// endsGrant is set when the update stops holding a grant it
		// has to end.
		endsGrant bool
		// holdsApp is set when the hold stops the node's app.
		holdsApp bool
		// waitsForWorkloads is set when the update stopped after its drain
		// began, so the node keeps its slot until the moved workloads
		// recover.
		waitsForWorkloads bool
	}{
		{
			name: "stage fails",
			at:   PhaseStaging,
			fail: func(h *harness) { h.agentAnswers(Keys.Status, contract.CodeOperationFailed) },
			want: PhaseIdle, attempts: 1, endsGrant: true,
		},
		{
			name: "the workloads can't be listed by the stage deadline",
			at:   PhaseStaging,
			fail: func(h *harness) {
				h.agentAnswers(Keys.Status, contract.CodeSuccess)
				h.drainer.workloadsErr = assert.AnError
				require.Error(h.t, h.tryReconcile(), "tried again until the deadline")
				h.wait(h.settings().StageDeadline())
			},
			want: PhaseIdle, attempts: 1, endsGrant: true,
		},
		{
			name: "already at the target",
			at:   PhaseStaging,
			fail: func(h *harness) { h.setVersion(newer); h.agentAnswers(Keys.Status, contract.CodeAlreadyAtTarget) },
			want: PhaseIdle, endsGrant: true,
		},
		{
			name: "the drain misses its deadline",
			at:   PhaseDraining,
			fail: func(h *harness) { h.drainer.left = 1; h.wait(DefaultDrainDeadline + time.Second) },
			want: PhaseIdle, attempts: 1, endsGrant: true, waitsForWorkloads: true,
		},
		{
			name: "too little of the grant's time is left",
			at:   PhaseDraining,
			fail: func(h *harness) { h.setUpdateTimeout(DefaultRestartDeadline) },
			want: PhaseIdle, attempts: 1, endsGrant: true, waitsForWorkloads: true,
		},
		{
			name: "finalize fails",
			at:   PhaseFinalizing,
			fail: func(h *harness) { h.agentAnswers(Keys.Status, contract.CodeOperationFailed) },
			want: PhaseIdle, attempts: 1, endsGrant: true, waitsForWorkloads: true,
		},
		{
			name: "finalize fails inside the agent",
			at:   PhaseFinalizing,
			fail: func(h *harness) { h.agentAnswers(Keys.Status, contract.CodeAgentInternalError) },
			want: PhaseHeld, tainted: true, endsGrant: true, waitsForWorkloads: true,
		},
		{
			name: "finalize finds nothing staged",
			at:   PhaseFinalizing,
			fail: func(h *harness) { h.agentAnswers(Keys.Status, contract.CodeNotStaged) },
			want: PhaseIdle, attempts: 1, endsGrant: true, waitsForWorkloads: true,
		},
		{
			name: "finalize finds the node already at the target",
			at:   PhaseFinalizing,
			fail: func(h *harness) { h.setVersion(newer); h.agentAnswers(Keys.Status, contract.CodeAlreadyAtTarget) },
			want: PhaseRecovering, endsGrant: true,
		},
		{
			name: "the new version doesn't boot",
			at:   PhaseRestarting,
			fail: func(h *harness) { h.agentRestartsInto(running, contract.CodeTargetBootFailed) },
			want: PhaseHeld, endsGrant: true, holdsApp: true, waitsForWorkloads: true,
		},
		{
			// The agent reports the finalize a success, then replaces it
			// when the restart fails.
			name: "the restart after the finalize fails",
			at:   PhaseRestarting,
			fail: func(h *harness) { h.agentAnswers(Keys.Status, contract.CodeAgentInternalError) },
			want: PhaseHeld, tainted: true, endsGrant: true, waitsForWorkloads: true,
		},
		{
			name: "the node doesn't come back Ready",
			at:   PhaseRestarting,
			fail: func(h *harness) {
				h.agentRestartsInto(newer, contract.CodeSuccess)
				node := h.node()
				node.Status.Conditions[0].Status = corev1.ConditionFalse
				require.NoError(h.t, h.client.Status().Update(h.t.Context(), node))
				h.wait(DefaultRestartDeadline + time.Second)
				grace := h.reconcile()
				require.Equal(h.t, PhaseRestarting, grace.Phase)
				h.wait(grace.VerificationUntil.Sub(h.clock.Now()))
			},
			want: PhaseHeld, endsGrant: true, holdsApp: true, waitsForWorkloads: true,
		},
		{
			name: "the workloads don't recover",
			at:   PhaseRecovering,
			fail: func(h *harness) { h.wait(DefaultRecoveryDeadline + time.Second) },
			want: PhaseHeld, holdsApp: true,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			before := h.runTo(tt.at)

			tt.fail(h)

			state := h.reconcile()
			assert.Equal(t, tt.want, state.Phase, state.Reason)
			assert.Equal(t, tt.tainted, h.tainted(), "tainted")
			assert.Equal(t, tt.attempts, state.Attempts, "attempts")

			if tt.holdsApp {
				assert.Equal(t, aclApp, state.HeldApp)
			} else {
				assert.Empty(t, state.HeldApp, "only the node is held")
			}

			if state.Phase == PhaseIdle || state.Phase == PhaseHeld {
				assert.Equal(t, tt.waitsForWorkloads, state.UsesSlot(), "keeps its slot for the moved workloads")
			}

			if tt.waitsForWorkloads {
				assert.Equal(t, before.Workloads, state.Workloads, "measured before the drain")
			}

			if !tt.endsGrant {
				assert.Nil(t, state.EndGrant)

				return
			}

			require.NotNil(t, state.EndGrant)
			assert.Nil(t, state.Grant)
			assert.Equal(t, before.Grant, state.EndGrant)

			if state.Phase == PhaseIdle || state.Phase == PhaseHeld {
				assert.NotContains(t, h.node().Annotations, Keys.Request, "an agent that starts late finds no request")
			}

			assert.Nil(t, h.reconcile().EndGrant)
			require.Len(t, h.nebraska.failures, 1)
			assert.Equal(t, before.Grant.check(), h.nebraska.failures[0])
		})
	}
}

func TestThreeFailedAttemptsHoldTheNode(t *testing.T) {
	t.Parallel()

	h := newHarness(t)

	for attempt := 1; attempt <= maxAttempts; attempt++ {
		h.runTo(PhaseStaging)
		h.agentAnswers(Keys.Status, contract.CodeOperationFailed)

		state := h.reconcile()
		assert.Equal(t, attempt, state.Attempts)

		if attempt < maxAttempts {
			require.Equal(t, PhaseIdle, state.Phase)

			// The scheduler gives the node a slot again.
			state.Phase = PhaseChecking
			require.NoError(t, writeState(t.Context(), h.client, nil, machineOf(t, h.client, "acl-1"), state))
		} else {
			assert.Equal(t, PhaseHeld, state.Phase)
			assert.Contains(t, state.Reason, "3 attempts at "+newer)
		}
	}
}

func TestStatusDeadlines(t *testing.T) {
	t.Parallel()

	tests := []struct {
		name string
		at   Phase
		// inProgress has the agent answer InProgress.
		inProgress bool
		deadline   func(Settings) time.Duration
		reason     string
		tainted    bool
	}{
		{
			name:     "no answer to the stage",
			at:       PhaseStaging,
			deadline: func(s Settings) time.Duration { return s.StatusDeadline },
			reason:   "didn't answer the stage request",
		},
		{
			name: "a slow stage", at: PhaseStaging, inProgress: true,
			deadline: Settings.StageDeadline,
			reason:   "didn't finish the stage request",
		},
		{
			name:     "no answer to the finalize",
			at:       PhaseFinalizing,
			deadline: func(s Settings) time.Duration { return s.StatusDeadline },
			reason:   "didn't answer the finalize request",
			tainted:  true,
		},
		{
			name: "a slow finalize", at: PhaseFinalizing, inProgress: true,
			deadline: Settings.FinalizeDeadline,
			reason:   "didn't finish the finalize request",
			tainted:  true,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.runTo(tt.at)

			if tt.inProgress {
				h.agentAnswers(Keys.Status, contract.CodeInProgress)
				require.True(t, h.reconcile().Acknowledged)
			}

			deadline := tt.deadline(h.settings())
			assert.Greater(t, deadline, h.settings().StatusDeadline-time.Second)

			h.wait(deadline - time.Second)
			require.Equal(t, tt.at, h.reconcile().Phase, "the agent has until the deadline")

			h.wait(time.Second)

			state := h.reconcile()
			assert.Equal(t, PhaseHeld, state.Phase)
			assert.Contains(t, state.Reason, tt.reason)
			assert.Empty(t, state.HeldApp, "only the node is held")
			assert.NotNil(t, state.EndGrant)
			assert.Equal(t, tt.tainted, h.tainted())
		})
	}
}

func TestEndingAGrantIsTriedUntilNebraskaAcknowledgesIt(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.runTo(PhaseStaging)
	h.agentAnswers(Keys.Status, contract.CodeOperationFailed)

	state := h.reconcile()
	require.NotNil(t, state.EndGrant)
	assert.Equal(t, start, state.EndingSince)

	h.nebraska.reportErr = assert.AnError
	h.wait(time.Minute)
	require.Error(t, h.tryReconcile())

	state = stateOf(t, h.client, "acl-1")
	assert.NotNil(t, state.EndGrant)
	assert.Equal(t, start, state.EndingSince, "when the service began trying")

	h.nebraska.reportErr = nil
	state = h.reconcile()
	assert.Nil(t, state.EndGrant)
	assert.Zero(t, state.EndingSince)
	assert.Len(t, h.nebraska.failures, 2)
}

// TestAGrantThatCantBeEndedIsLetGo checks that a grant Nebraska never
// acknowledges ending, as on a server that's gone, is let go once it's older
// than the Site's updateTimeout, so it doesn't keep the node from updating for
// good.
func TestAGrantThatCantBeEndedIsLetGo(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.runTo(PhaseStaging)
	h.agentAnswers(Keys.Status, contract.CodeOperationFailed)
	require.NotNil(t, h.reconcile().EndGrant)

	h.nebraska.reportErr = assert.AnError
	h.wait(DefaultUpdateTimeout)
	require.Error(t, h.tryReconcile(), "not yet timed out")

	h.wait(time.Second)
	state := h.reconcile()
	assert.Nil(t, state.EndGrant)
	assert.Zero(t, state.EndingSince)
}

func TestRecordedCheckBelongsToOneNode(t *testing.T) {
	t.Parallel()

	for name, change := range map[string]func(*harness){
		"gone":         (*harness).deleteNode,
		"rebuilt":      (*harness).rebuildNode,
		"host changed": (*harness).replaceHost,
	} {
		t.Run(name+" before first send", func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.recordCheck()
			change(h)
			state := h.reconcile()
			require.Equal(t, PhaseIdle, state.Phase)
			assert.Nil(t, state.EndGrant)
			assert.NotContains(t, machineOf(t, h.client, "acl-1").Finalizers, names.GrantFinalizer)
			h.reconcile()
			assert.Empty(t, h.nebraska.checks)
			assert.Empty(t, h.nebraska.failures)
		})
	}

	for _, scenario := range []string{"rebuilt before send", "rebuilt after lost result", "legacy check without UID", "host changed"} {
		t.Run(scenario, func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			state := h.recordCheck()
			assert.Equal(t, h.node().UID, state.NodeUID)

			switch scenario {
			case "rebuilt before send":
				h.rebuildNode()
			case "host changed":
				h.replaceHost()
			case "rebuilt after lost result":
				h.patchErr = machineConflict
				require.Error(t, h.tryReconcile())
				h.patchErr = nil
				require.Len(t, h.nebraska.checks, 1)
				h.rebuildNode()
			case "legacy check without UID":
				state.NodeUID = ""
				require.NoError(t, writeState(t.Context(), h.client, nil, machineOf(t, h.client, "acl-1"), state))
			}

			h.restart()
			sent := len(h.nebraska.checks)
			stopped := h.reconcile()
			require.Equal(t, PhaseIdle, stopped.Phase)
			assert.Len(t, h.nebraska.checks, sent)
			assert.NotContains(t, h.node().Annotations, Keys.Request)
			assert.Equal(t, state.Grant, stopped.EndGrant)
			assert.Contains(t, machineOf(t, h.client, "acl-1").Finalizers, names.GrantFinalizer)
			assert.Nil(t, h.reconcile().EndGrant)
			assert.Equal(t, []omaha.Check{state.Grant.check()}, h.nebraska.failures)
			assert.NotContains(t, machineOf(t, h.client, "acl-1").Finalizers, names.GrantFinalizer)
		})
	}
}

func TestRebuilds(t *testing.T) {
	t.Parallel()

	t.Run("a Node rebuilt during the stage ends the update", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseStaging)

		h.deleteNode()
		assert.Equal(t, PhaseStaging, h.reconcile().Phase, "waiting for the Node")

		h.rebuildNode()

		state := h.reconcile()
		assert.Equal(t, PhaseIdle, state.Phase)
		assert.Contains(t, state.Reason, "rebuilt")
		assert.NotNil(t, state.EndGrant)
	})

	t.Run("a Node that doesn't come back holds the node", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseDraining)

		h.deleteNode()
		h.wait(DefaultRestartDeadline + time.Second)

		state := h.reconcile()
		assert.Equal(t, PhaseHeld, state.Phase)
		assert.Empty(t, state.HeldApp)

		assert.Nil(t, h.reconcile().EndGrant, "a grant is ended without the Node")
		assert.Len(t, h.nebraska.failures, 1)
	})

	// Machines bootstrapped by earlier versions of kubectl-unbounded have no
	// site label, so only the Node's label names the Site, until it's gone.
	t.Run("a Node gone from a Machine without a site label", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)

		machine := machineOf(t, h.client, "acl-1")
		delete(machine.Labels, unboundedv1alpha3.MachineSiteLabelKey)
		require.NoError(t, h.client.Update(t.Context(), machine))
		require.NoError(t, writeState(t.Context(), h.client, nil, machineOf(t, h.client, "acl-1"),
			State{Phase: PhaseChecking, Site: "edge"}))

		h.runTo(PhaseDraining)
		h.deleteNode()
		h.wait(DefaultRestartDeadline + time.Second)

		state := h.reconcile()
		assert.Equal(t, PhaseHeld, state.Phase, "the update's Site is the one whose slot it took")

		assert.Nil(t, h.reconcile().EndGrant)
		assert.Len(t, h.nebraska.failures, 1)
	})

	t.Run("a commit on the rebuilt Node continues the update", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseFinalizing)
		finalize := h.request()

		h.deleteNode()
		h.wait(h.settings().RestartDeadline - time.Second)
		require.Equal(t, PhaseFinalizing, h.reconcile().Phase)
		h.rebuildNode()
		assert.Equal(t, PhaseFinalizing, h.reconcile().Phase, "waiting for a commit on the new Node")
		assert.NotContains(t, h.node().Annotations, Keys.Request, "the new Node, never drained, isn't asked to finalize")
		assert.True(t, h.tainted(), "the host may still restart into the new version")

		h.agentRestartsAfter(finalize, newer, contract.CodeSuccess)

		assert.Equal(t, PhaseRestarting, h.reconcile().Phase)
		assert.Equal(t, PhaseRecovering, h.reconcile().Phase)
	})

	t.Run("a final boot failure on the rebuilt Node stops the app", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		before := h.runTo(PhaseFinalizing)
		h.rebuildNode()
		h.wait(h.settings().FinalizeDeadline() + h.settings().RestartDeadline)
		h.agentRestartsAfter(*before.Request, running, contract.CodeTargetBootFailed)
		require.Equal(t, PhaseRestarting, h.reconcile().Phase)
		state := h.reconcile()
		require.Equal(t, PhaseHeld, state.Phase)
		assert.Equal(t, aclApp, state.HeldApp)
		assert.False(t, h.tainted())
		assert.Nil(t, state.LateReport)
		assert.Equal(t, before.Grant, state.EndGrant)
	})
}

func TestStageAfterNodeConflict(t *testing.T) {
	t.Parallel()

	for name, tt := range map[string]struct {
		change  func(*harness, State)
		publish bool
	}{
		"still an upgrade":         {publish: true},
		"running version advanced": {change: func(h *harness, _ State) { h.setVersion(newer) }},
		"different request and host": {change: func(h *harness, _ State) {
			h.replaceHost()
			h.updateNode(func(node *corev1.Node) { node.Annotations[Keys.Request] = "{}" })
		}},
		"old controller recorded a rollback": {change: func(h *harness, s State) {
			s.TargetVersion = "202606.9.0"
			s.Request.TargetVersion = s.TargetVersion
			require.NoError(h.t, writeState(h.t.Context(), h.client, nil, machineOf(h.t, h.client, "acl-1"), s))
		}},
		"agent already started": {publish: true, change: func(h *harness, s State) {
			h.agentAnswersTo(*s.Request, Keys.Status, contract.CodeInProgress)
			h.replaceHost()
		}},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.recordCheck()
			h.patchErr = nodeConflict
			before := h.runTo(PhaseStaging)
			h.patchErr = nil
			require.NotContains(t, h.node().Annotations, Keys.Request)

			if tt.change != nil {
				tt.change(h, before)
			}

			state := h.reconcile()
			if tt.publish {
				require.Equal(t, PhaseStaging, state.Phase)
				assert.Equal(t, *before.Request, h.request())
				assert.Nil(t, state.EndGrant)

				return
			}

			assert.Equal(t, PhaseIdle, state.Phase)
			assert.NotContains(t, h.node().Annotations, Keys.Request)
			assert.Equal(t, before.Grant, state.EndGrant)
			h.reconcile()
			assert.Equal(t, []omaha.Check{before.Grant.check()}, h.nebraska.failures)
		})
	}
}

func TestARefusedStageChecksNebraskaAgain(t *testing.T) {
	t.Parallel()

	t.Run("a different host can't take the grant", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		before := h.runTo(PhaseStaging)
		h.replaceHost()
		require.Equal(t, PhaseStaging, h.reconcile().Phase, "a matching request was already issued")
		h.nebraska.result.Version = "202607.13.0"
		h.agentAnswers(Keys.Status, contract.CodeInvalidRequest)
		state := h.reconcile()
		require.Equal(t, PhaseHeld, state.Phase)
		assert.Len(t, h.nebraska.checks, 1, "no recheck as the previous host")
		assert.Equal(t, before.Grant, state.EndGrant)
		assert.NotContains(t, h.node().Annotations, Keys.Request)
	})

	t.Run("the channel moved", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseStaging)
		h.wait(time.Minute)

		h.nebraska.result = omaha.Result{Kind: omaha.Granted, Version: "202607.13.0"}
		h.agentAnswers(Keys.Status, contract.CodeInvalidRequest)

		state := h.reconcile()
		assert.Equal(t, PhaseStaging, state.Phase)
		assert.Equal(t, "202607.13.0", state.TargetVersion)
		assert.Equal(t, "202607.13.0", h.request().TargetVersion)
		assert.Equal(t, start, state.Grant.At, "a repeat check doesn't restart Nebraska's clock for the grant")
	})

	t.Run("a node relabeled since repeats its grant's check", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseStaging)
		h.updateNode(func(node *corev1.Node) { node.Labels[names.TrackLabel] = "beta" })

		h.nebraska.result = omaha.Result{Kind: omaha.Granted, Version: "202607.13.0"}
		h.agentAnswers(Keys.Status, contract.CodeInvalidRequest)

		assert.Equal(t, PhaseStaging, h.reconcile().Phase)
		require.Len(t, h.nebraska.checks, 2)
		assert.Equal(t, h.nebraska.checks[0], h.nebraska.checks[1], "a check for another track would take a second grant")
		assert.Equal(t, "stable", h.request().Track)
	})

	t.Run("the request is wrong", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseStaging)
		h.agentAnswers(Keys.Status, contract.CodeInvalidRequest)

		state := h.reconcile()
		assert.Equal(t, PhaseHeld, state.Phase)
		assert.Contains(t, state.Reason, "refused the stage request")
		assert.NotNil(t, state.EndGrant)
	})
}

func TestClearingAHoldRemovesTheTaint(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.runTo(PhaseFinalizing)
	h.agentAnswers(Keys.Status, contract.CodeAgentInternalError)
	require.Equal(t, PhaseHeld, h.reconcile().Phase)
	require.True(t, h.tainted())

	machine := machineOf(t, h.client, "acl-1")
	delete(machine.Annotations, names.StateAnnotation)
	require.NoError(t, h.client.Update(t.Context(), machine))

	assert.Equal(t, PhaseIdle, h.reconcile().Phase)
	assert.False(t, h.tainted())
}

func TestANodeNeverGivenASlotKeepsNoState(t *testing.T) {
	t.Parallel()

	c := testClient(t, testSite("edge", nil), testNode(t, "acl-1", "edge", running), testMachine(t, "acl-1", nil))
	r := &Reconciler{Client: c, Reader: c, Keys: Keys, Nebraska: &fakeNebraska{}, Drainer: &fakeDrainer{}, Clock: clocktesting.NewFakePassiveClock(start)}

	_, err := r.Reconcile(t.Context(), reconcile.Request{NamespacedName: types.NamespacedName{Name: "acl-1"}})
	require.NoError(t, err)
	assert.NotContains(t, machineOf(t, c, "acl-1").Annotations, names.StateAnnotation)
}

func TestTheNodesAppLabelChoosesItsApp(t *testing.T) {
	t.Parallel()

	site := testSite("edge", nil)
	site.Spec.Components.CenterPivot.Apps = append(site.Spec.Components.CenterPivot.Apps,
		unboundedv1alpha3.CenterPivotApp{Name: "acl-nvidia", AppID: nvidiaApp, DefaultTrack: "gpu-stable"})

	gpu := testNode(t, "gpu-1", "edge", running)
	gpu.Labels[names.AppLabel] = "acl-nvidia"

	c := testClient(t, site,
		gpu, testMachine(t, "gpu-1", &State{Phase: PhaseChecking}),
		testNode(t, "unlabeled", "edge", running), testMachine(t, "unlabeled", &State{Phase: PhaseChecking}))
	nebraska := &fakeNebraska{result: omaha.Result{Kind: omaha.Granted, Version: newer}}
	r := &Reconciler{Client: c, Reader: c, Keys: Keys, Nebraska: nebraska, Drainer: &fakeDrainer{}, Clock: clocktesting.NewFakePassiveClock(start)}

	// Checking records the check, then sends it.
	for _, name := range []string{"gpu-1", "gpu-1", "unlabeled"} {
		_, err := r.Reconcile(t.Context(), reconcile.Request{NamespacedName: types.NamespacedName{Name: name}})
		require.NoError(t, err)
	}

	require.Len(t, nebraska.checks, 1, "only the labeled node is checked")
	assert.Equal(t, nvidiaApp, nebraska.checks[0].AppID)
	assert.Equal(t, "gpu-stable", nebraska.checks[0].Track, "the app's default track")

	var request contract.Request
	require.NoError(t, json.Unmarshal([]byte(nodeOf(t, c, "gpu-1").Annotations[Keys.Request]), &request))
	assert.Equal(t, nvidiaApp, request.AppID)

	state := stateOf(t, c, "unlabeled")
	assert.Equal(t, PhaseIdle, state.Phase)
	assert.Contains(t, state.Reason, "the policy has 2 apps")
}

func nodeOf(t *testing.T, c client.Client, name string) *corev1.Node {
	t.Helper()

	var node corev1.Node
	require.NoError(t, c.Get(t.Context(), client.ObjectKey{Name: name}, &node))

	return &node
}

// TestAMachineDeletedDuringItsUpdate checks that a Machine deleted while its
// state records a Nebraska grant is kept until the grant is ended, since the
// record goes with it, and then let go.
func TestAMachineDeletedDuringItsUpdate(t *testing.T) {
	t.Parallel()

	deleted := func(t *testing.T, h *harness) bool {
		t.Helper()

		err := h.client.Get(t.Context(), client.ObjectKey{Name: "acl-1"}, &unboundedv1alpha3.Machine{})
		if apierrors.IsNotFound(err) {
			return true
		}

		require.NoError(t, err)

		return false
	}

	t.Run("its grant is ended, then it goes", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseDraining)
		require.Contains(t, machineOf(t, h.client, "acl-1").Finalizers, names.GrantFinalizer)
		require.NoError(t, h.client.Delete(t.Context(), machineOf(t, h.client, "acl-1")))

		state := h.reconcile()
		assert.Equal(t, PhaseIdle, state.Phase)
		assert.Contains(t, state.Reason, "being deleted")
		assert.Empty(t, state.Workloads, "the node is going, so nothing waits for them")
		require.NotNil(t, state.EndGrant)
		assert.Contains(t, machineOf(t, h.client, "acl-1").Finalizers, names.GrantFinalizer, "kept until the grant is ended")
		assert.False(t, h.tainted())
		assert.NotContains(t, h.node().Annotations, Keys.Request)

		require.NoError(t, h.tryReconcile())
		assert.Len(t, h.nebraska.failures, 1)
		assert.True(t, deleted(t, h))
	})

	t.Run("deletion during a prefix change waits for the live request, not just Nebraska", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseFinalizing)
		require.NoError(t, h.client.Delete(t.Context(), machineOf(t, h.client, "acl-1")))
		h.restart()
		h.r.Keys = contract.KeysFor("updates.example.com")
		require.ErrorContains(t, h.tryReconcile(), Keys.Request)
		require.ErrorContains(t, h.tryReconcile(), Keys.Request)
		require.Len(t, h.nebraska.failures, 1)
		require.False(t, deleted(t, h))
		assert.Nil(t, stateOf(t, h.client, "acl-1").EndGrant)
		assert.Contains(t, h.node().Annotations, Keys.Request)
		assert.NotContains(t, h.node().Annotations, h.r.Keys.Request)

		h.r.Keys = Keys
		require.NoError(t, h.tryReconcile())
		assert.NotContains(t, h.node().Annotations, Keys.Request)
		assert.True(t, deleted(t, h))
		assert.Len(t, h.nebraska.failures, 1)
	})

	t.Run("a grant that can't be ended lets it go once Nebraska has timed it out", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseDraining)
		require.NoError(t, h.client.Delete(t.Context(), machineOf(t, h.client, "acl-1")))
		h.nebraska.reportErr = assert.AnError

		require.NoError(t, h.tryReconcile())
		require.Error(t, h.tryReconcile())
		assert.False(t, deleted(t, h))

		h.wait(DefaultUpdateTimeout + time.Second)
		require.NoError(t, h.tryReconcile())
		assert.True(t, deleted(t, h))
	})

	t.Run("a Site that no longer enables centerpivot lets it go", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseDraining)
		require.NoError(t, h.client.Delete(t.Context(), machineOf(t, h.client, "acl-1")))

		var site unboundedv1alpha3.Site
		require.NoError(t, h.client.Get(t.Context(), client.ObjectKey{Name: "edge"}, &site))
		site.Spec.Components.CenterPivot.Enabled = ptr.To(false)
		require.NoError(t, h.client.Update(t.Context(), &site))

		// Even a prefix change must not strand the finalizer on a disabled Site.
		h.restart()
		h.r.Keys = contract.KeysFor("updates.example.com")
		require.NoError(t, h.tryReconcile())
		assert.True(t, deleted(t, h))
	})
}

func TestTheMachineKeepsAFinalizerWhileItsStateRecordsAGrant(t *testing.T) {
	t.Parallel()

	finalized := func(h *harness) bool {
		return slices.Contains(machineOf(t, h.client, "acl-1").Finalizers, names.GrantFinalizer)
	}

	h := newHarness(t)
	assert.False(t, finalized(h), "a slot takes no grant")

	h.recordCheck()
	assert.True(t, finalized(h), "from before the check is sent")

	h.runTo(PhaseRecovering)
	assert.True(t, finalized(h), "until Nebraska is seen to have recorded the update's end")

	require.Nil(t, h.reconcile().Grant)
	assert.False(t, finalized(h))
}

// TestAutoscalersLeaveANodeAloneWhileItUpdates checks that a node carries the
// annotations that keep Karpenter and the Cluster Autoscaler from removing it
// while it updates, since a drained node is empty, which both look for, and
// after, while it uses its slot or is held, since removing it would take the
// hold with it; and that the service removes only the ones it set, each on its
// own.
func TestAutoscalersLeaveANodeAloneWhileItUpdates(t *testing.T) {
	t.Parallel()

	// protected reports whether the node carries every autoscaler's annotation,
	// with the service's marker.
	protected := func(h *harness) bool {
		annotations := h.node().Annotations
		for _, p := range autoscalerProtections {
			if annotations[p.annotation] != "true" || annotations[p.marker] != "true" {
				return false
			}
		}

		return true
	}

	// unprotected reports whether the node carries none of them, nor a marker.
	unprotected := func(h *harness) bool {
		annotations := h.node().Annotations
		for _, p := range autoscalerProtections {
			if _, ok := annotations[p.annotation]; ok {
				return false
			}

			if _, ok := annotations[p.marker]; ok {
				return false
			}
		}

		return true
	}

	// finish takes a node that's recovering to Idle.
	finish := func(h *harness) {
		h.runTo(PhaseRecovering)
		h.drainer.recovered = true
		h.reconcile()
		h.wait(DefaultSettleTime)
		require.Equal(t, PhaseIdle, h.reconcile().Phase)
	}

	for name, tt := range map[string]struct {
		phase   Phase
		fail    func(*harness)
		tainted bool
	}{
		"a node held with its taint": {
			phase: PhaseFinalizing, fail: func(h *harness) { h.agentAnswers(Keys.Status, contract.CodeAgentInternalError) }, tainted: true,
		},
		"a node holding its app, without its taint": {
			phase: PhaseRestarting, fail: func(h *harness) { h.agentRestartsInto(running, contract.CodeTargetBootFailed) },
		},
	} {
		t.Run(name+" keeps them until the hold is cleared", func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.runTo(tt.phase)
			tt.fail(h)
			require.Equal(t, PhaseHeld, h.reconcile().Phase)
			require.Equal(t, tt.tainted, h.tainted())
			assert.True(t, protected(h), "once held")

			// Nebraska acknowledges the grant's end, and the workloads the
			// drain moved recover.
			h.drainer.recovered = true
			require.Nil(t, h.reconcile().EndGrant)
			h.wait(DefaultSettleTime)
			require.Empty(t, h.reconcile().Workloads)
			assert.True(t, protected(h), "while it's held")

			machine := machineOf(t, h.client, "acl-1")
			delete(machine.Annotations, names.StateAnnotation)
			require.NoError(t, h.client.Update(t.Context(), machine))
			require.Equal(t, PhaseIdle, h.reconcile().Phase)
			assert.True(t, unprotected(h), "once a person clears the hold")
		})
	}

	t.Run("kept while a stopped update's workloads recover", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseDraining)
		h.wait(h.settings().DrainDeadline + time.Second)

		state := h.reconcile()
		require.Equal(t, PhaseIdle, state.Phase)
		require.NotEmpty(t, state.Workloads)
		assert.True(t, protected(h), "it still uses its slot")

		h.drainer.recovered = true
		h.reconcile()
		h.wait(DefaultSettleTime)
		require.Empty(t, h.reconcile().Workloads)
		assert.True(t, unprotected(h))
	})

	t.Run("set while it updates", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseStaging)
		assert.True(t, protected(h))

		finish(h)
		assert.True(t, unprotected(h))
	})

	for _, p := range autoscalerProtections {
		t.Run(p.annotation+" set again where something else removed it", func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.runTo(PhaseStaging)
			h.updateNode(func(node *corev1.Node) { delete(node.Annotations, p.annotation) })
			h.reconcile()
			assert.True(t, protected(h))
		})

		t.Run(p.annotation+" something else set stays", func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.updateNode(func(node *corev1.Node) { node.Annotations[p.annotation] = "true" })
			h.nebraska.result = omaha.Result{Kind: omaha.NoUpdate}
			h.recordCheck()
			require.Equal(t, PhaseIdle, h.reconcile().Phase)
			assert.Equal(t, "true", h.node().Annotations[p.annotation])
			assert.NotContains(t, h.node().Annotations, p.marker)
		})

		t.Run(p.annotation+" something else set stays through an update", func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.updateNode(func(node *corev1.Node) { node.Annotations[p.annotation] = "true" })
			h.runTo(PhaseStaging)

			// The service sets the other autoscaler's, and leaves this one.
			annotations := h.node().Annotations
			assert.Equal(t, "true", annotations[p.annotation])
			assert.NotContains(t, annotations, p.marker)

			for _, other := range autoscalerProtections {
				if other != p {
					assert.Equal(t, "true", annotations[other.annotation])
					assert.Equal(t, "true", annotations[other.marker])
				}
			}

			finish(h)

			annotations = h.node().Annotations
			assert.Equal(t, "true", annotations[p.annotation], "it isn't the service's to remove")
			assert.NotContains(t, annotations, p.marker)

			for _, other := range autoscalerProtections {
				if other != p {
					assert.NotContains(t, annotations, other.annotation)
					assert.NotContains(t, annotations, other.marker)
				}
			}
		})
	}
}

func TestTimeoutWithoutFinalCommitKeepsTheTaintAndSlot(t *testing.T) {
	t.Parallel()

	for name, tt := range map[string]struct {
		phase                     Phase
		gone, rebuilt, inProgress bool
	}{
		"missing commit":                  {phase: PhaseRestarting},
		"commit in progress":              {phase: PhaseRestarting, inProgress: true},
		"gone during restart":             {phase: PhaseRestarting, gone: true},
		"gone during finalize":            {phase: PhaseFinalizing, gone: true},
		"rebuilt during finalize":         {phase: PhaseFinalizing, rebuilt: true},
		"rebuilt with commit in progress": {phase: PhaseFinalizing, rebuilt: true, inProgress: true},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			before := h.runTo(tt.phase)
			finalize := h.request()

			deadline := h.settings().RestartDeadline
			if tt.gone {
				h.deleteNode()
			}

			if tt.rebuilt {
				h.rebuildNode()
				deadline += h.settings().FinalizeDeadline()
			}

			if tt.inProgress {
				h.agentAnswersTo(finalize, Keys.CommitStatus, contract.CodeInProgress)
			}

			h.wait(deadline - time.Second)
			require.Equal(t, tt.phase, h.reconcile().Phase)

			if tt.rebuilt {
				assert.NotContains(t, h.node().Annotations, Keys.Request)
			}

			h.wait(2 * time.Second)
			state := h.reconcile()
			require.Equal(t, PhaseHeld, state.Phase)

			if tt.phase == PhaseRestarting || tt.inProgress {
				assert.Equal(t, aclApp, state.HeldApp)
			} else {
				assert.Empty(t, state.HeldApp)
			}

			assert.True(t, state.KeepTaint)
			assert.Equal(t, before.Grant, state.EndGrant)
			require.NotNil(t, state.LateReport)

			h.restart()
			h.drainer.recovered = true
			require.Nil(t, h.reconcile().EndGrant)

			if tt.gone {
				h.rebuildNode()
			}

			h.wait(h.settings().SettleTime)
			state = h.reconcile()
			assert.Empty(t, state.Workloads)
			assert.True(t, state.UsesSlot())
			assert.True(t, h.tainted())
			assert.NotContains(t, h.node().Annotations, Keys.Request)

			h.agentRestartsAfter(finalize, newer, contract.CodeSuccess)
			require.NotNil(t, h.reconcile().EndGrant)
			state = h.reconcile()
			assert.Equal(t, PhaseHeld, state.Phase)
			assert.True(t, state.UsesSlot())
			assert.True(t, h.tainted())
			require.Len(t, h.nebraska.failures, 2)
			assert.Equal(t, newer, h.nebraska.failures[1].Version)
		})
	}
}

// TestALateRestartEndsTheGrantTheAgentsReportTook checks that a node held
// after its finalize was requested, which restarts into the new version
// anyway, has the grant its agent's report of the update's end may take ended,
// once, with an event rather than a check, while it stays held.
func TestALateRestartEndsTheGrantTheAgentsReportTook(t *testing.T) {
	t.Parallel()

	for name, tt := range map[string]struct {
		phase Phase
		hold  func(*harness)
	}{
		"held at the restart deadline": {
			phase: PhaseRestarting, hold: func(h *harness) { h.wait(h.settings().RestartDeadline + time.Second) },
		},
		"held before the finalize was seen to finish": {
			phase: PhaseFinalizing, hold: func(h *harness) { h.wait(h.settings().StatusDeadline) },
		},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.runTo(tt.phase)
			finalize := h.request()

			tt.hold(h)
			require.Equal(t, PhaseHeld, h.reconcile().Phase)
			require.Nil(t, h.reconcile().EndGrant, "the update's grant is ended")
			require.Len(t, h.nebraska.failures, 1)

			// The node restarts into the new version anyway, and the agent's
			// report of the update's end may take a grant of the next.
			h.wait(time.Hour)
			h.agentRestartsAfter(finalize, newer, contract.CodeSuccess)

			state := h.reconcile()
			assert.Equal(t, PhaseHeld, state.Phase, "the hold stays until a person clears it")
			require.NotNil(t, state.EndGrant)
			assert.Equal(t, newer, state.EndGrant.Version, "as the node at the version it runs")
			assert.True(t, state.EndGrant.At.Equal(h.clock.Now()), "with the Site's whole update timeout to be acknowledged")

			assert.Nil(t, h.reconcile().EndGrant)
			h.reconcile()
			require.Len(t, h.nebraska.failures, 2, "once")
			assert.Equal(t, newer, h.nebraska.failures[1].Version)
			assert.Len(t, h.nebraska.checks, 1, "no update check, which could take another grant")
		})
	}
}

// TestANodeHeldAfterItsRestartHasNoLateReport checks that a node held once it
// runs the new version, as when its moved workloads don't recover, isn't
// treated as one that might restart into it later: its confirmation, left to
// end, deals with any grant the agent's report took.
func TestANodeHeldAfterItsRestartHasNoLateReport(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.runTo(PhaseRecovering)

	// The check after the restart goes unanswered until the recovery deadline.
	h.nebraska.err = assert.AnError
	h.wait(DefaultRecoveryDeadline + time.Second)

	state := h.reconcile()
	require.Equal(t, PhaseHeld, state.Phase)
	assert.Nil(t, state.LateReport)
	require.NotNil(t, state.EndGrant, "the confirmation is left to end")
	assert.Equal(t, newer, state.EndGrant.Version)

	h.reconcile()
	assert.NotContains(t, h.events(), "LateUpdateEnded")
}

// TestACheckWhoseResultIsLostIsRepeated checks that a check sent in a pass
// whose result wasn't written is sent again unchanged, as a repeat Nebraska
// answers with the same grant, and keeps the time recorded before the first.
func TestACheckWhoseResultIsLostIsRepeated(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.recordCheck()
	h.wait(time.Minute)

	h.patchErr = machineConflict
	require.Error(t, h.tryReconcile())
	assert.Equal(t, PhaseChecking, stateOf(t, h.client, "acl-1").Phase)

	// The drain is blocked now, but the check may already hold a grant.
	h.patchErr = nil
	h.drainer.blocked = assert.AnError

	state := h.reconcile()
	assert.Equal(t, PhaseStaging, state.Phase)
	assert.Equal(t, start, state.Grant.At, "the time recorded before the first check")
	require.Len(t, h.nebraska.checks, 2)
	assert.Equal(t, h.nebraska.checks[0], h.nebraska.checks[1])
}

// machineConflict fails every Machine patch with a conflict, as when another
// writer changed it first.
func machineConflict(obj client.Object) error {
	if _, ok := obj.(*unboundedv1alpha3.Machine); ok {
		return apierrors.NewConflict(schema.GroupResource{Group: "unbounded-cloud.io", Resource: "machines"}, obj.GetName(), errors.New("changed"))
	}

	return nil
}

// restart replaces the reconciler with a new one, as after a leader change,
// which remembers nothing of the last one's.
func (h *harness) restart() {
	h.r = &Reconciler{
		Client: h.r.Client, Reader: h.r.Reader, Namespace: h.r.Namespace, Keys: h.r.Keys,
		Nebraska: h.r.Nebraska, Drainer: h.r.Drainer, Clock: h.r.Clock, Recorder: h.r.Recorder,
		Wake: h.r.Wake, Writes: &Writes{},
	}
}

// TestACheckSentAgainKeepsAGrantASendBeforeMayHaveTaken checks that a check
// that may have been sent before, by a pass whose result wasn't written, or by
// an earlier leader, leaves its grant to end unless Nebraska's answer shows it
// has none open for the node: the earlier send may have taken one.
func TestACheckSentAgainKeepsAGrantASendBeforeMayHaveTaken(t *testing.T) {
	t.Parallel()

	for name, tt := range map[string]struct {
		result omaha.Result
		err    error
		ended  bool
	}{
		"never sent":                      {err: fmt.Errorf("send request: %w: connection refused", omaha.ErrNotSent), ended: true},
		"answered by something not Omaha": {err: fmt.Errorf("HTTP 404: %w", omaha.ErrNotOmaha), ended: true},
		"refused before Nebraska looked":  {result: omaha.Result{Kind: omaha.Refused, Status: "error-instanceRegistrationFailed"}, ended: true},
		"refused by the rollout policy":   {result: omaha.Result{Kind: omaha.Refused, Status: "error-maxConcurrentUpdatesLimitReached"}},
		"no update":                       {result: omaha.Result{Kind: omaha.NoUpdate}},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.recordCheck()

			// Nebraska grants the first send, but its result isn't written.
			h.patchErr = machineConflict
			require.Error(t, h.tryReconcile())
			h.patchErr = nil

			h.nebraska.result, h.nebraska.err = tt.result, tt.err

			state := h.reconcile()
			assert.Equal(t, PhaseIdle, state.Phase)
			require.Len(t, h.nebraska.checks, 2)

			if !tt.ended {
				assert.Nil(t, state.EndGrant, "Nebraska has no grant open for the node")

				return
			}

			require.NotNil(t, state.EndGrant, "the first send's grant is ended")
			assert.Equal(t, start, state.EndGrant.At)
		})
	}

	t.Run("a check an earlier leader recorded", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.recordCheck()
		h.restart()
		h.nebraska.err = fmt.Errorf("send request: %w: connection refused", omaha.ErrNotSent)

		state := h.reconcile()
		assert.Equal(t, PhaseIdle, state.Phase)
		assert.NotNil(t, state.EndGrant, "the earlier leader may have sent it")
	})
}

// TestARequestTheNodeRefusesIsHeldAtItsDeadline checks that a Node patch that
// keeps failing, as when the admission policy refuses a request after its
// Site's Nebraska source changed, doesn't stop the node's deadlines: the
// update is held, and its grant ended, as when the agent doesn't answer.
func TestARequestTheNodeRefusesIsHeldAtItsDeadline(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.runTo(PhaseDraining)

	h.patchErr = func(obj client.Object) error {
		if _, ok := obj.(*corev1.Node); ok {
			return apierrors.NewForbidden(schema.GroupResource{Resource: "nodes"}, obj.GetName(), errors.New("denied by centerpivot-node-restriction"))
		}

		return nil
	}
	require.Error(t, h.tryReconcile())
	require.Equal(t, PhaseFinalizing, stateOf(t, h.client, "acl-1").Phase)

	h.wait(h.settings().StatusDeadline)
	require.Error(t, h.tryReconcile(), "the held node's request can't be removed yet")

	state := stateOf(t, h.client, "acl-1")
	assert.Equal(t, PhaseHeld, state.Phase)
	assert.Contains(t, state.Reason, "didn't answer the finalize request")
	require.NotNil(t, state.EndGrant)

	h.patchErr = nil
	assert.Nil(t, h.reconcile().EndGrant)
	assert.NotContains(t, h.node().Annotations, Keys.Request)
	assert.True(t, h.tainted(), "the node may restart into the new version")
}

// TestAStepPastItsDeadlineIsntRequested checks that a request recorded by a
// pass whose Node patch failed isn't written by a later pass once its
// deadline has passed, before that pass holds the node: the agent could see
// it, and start a step the service has given up on.
func TestAStepPastItsDeadlineIsntRequested(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.runTo(PhaseDraining)

	h.patchErr = func(obj client.Object) error {
		if _, ok := obj.(*corev1.Node); ok {
			return apierrors.NewServiceUnavailable("the API server is overloaded")
		}

		return nil
	}
	require.Error(t, h.tryReconcile())
	require.Equal(t, PhaseFinalizing, stateOf(t, h.client, "acl-1").Phase)
	require.Equal(t, contract.OperationStage, h.request().Operation, "the finalize never reached the Node")

	// The Node can be written again only after the finalize's deadline.
	h.wait(h.settings().StatusDeadline)

	var requests []string

	h.patchErr = func(obj client.Object) error {
		if node, ok := obj.(*corev1.Node); ok {
			requests = append(requests, node.Annotations[Keys.Request])
		}

		return nil
	}

	state := h.reconcile()
	assert.Equal(t, PhaseHeld, state.Phase)
	assert.Contains(t, state.Reason, "didn't answer the finalize request")
	assert.True(t, h.tainted(), "it may restart into the new version")

	for _, request := range requests {
		assert.NotContains(t, request, `"operation":"finalize"`)
	}

	assert.NotContains(t, h.node().Annotations, Keys.Request)
}

// TestANodeThatChangedDuringAPassIsWrittenByTheNext checks that a Node patch
// refused because the Node changed since the pass read it, which happens often,
// isn't reported as an error: the pass asks to run again soon, and the next one
// writes the Node. An error ending a grant in the same pass still is.
func TestANodeThatChangedDuringAPassIsWrittenByTheNext(t *testing.T) {
	t.Parallel()

	t.Run("the next pass writes the Node", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseDraining)

		h.patchErr = nodeConflict
		result, err := h.r.Reconcile(t.Context(), reconcile.Request{NamespacedName: types.NamespacedName{Name: "acl-1"}})
		require.NoError(t, err)
		assert.Equal(t, conflictRetry, result.RequeueAfter)
		require.Equal(t, PhaseFinalizing, stateOf(t, h.client, "acl-1").Phase)
		require.Equal(t, contract.OperationStage, h.request().Operation, "the finalize hasn't reached the Node")

		h.patchErr = nil
		assert.Equal(t, PhaseFinalizing, h.reconcile().Phase)
		assert.Equal(t, contract.OperationFinalize, h.request().Operation)
	})

	t.Run("a grant that couldn't be ended is still an error", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.runTo(PhaseStaging)
		h.agentAnswers(Keys.Status, contract.CodeOperationFailed)

		state := h.reconcile()
		require.NotNil(t, state.EndGrant)
		require.NotContains(t, h.node().Annotations, Keys.Request)

		// A request the update left behind, which the pass removes.
		h.updateNode(func(node *corev1.Node) { node.Annotations[Keys.Request] = "{}" })
		h.nebraska.reportErr = assert.AnError
		h.patchErr = nodeConflict
		h.wait(time.Minute)
		require.ErrorIs(t, h.tryReconcile(), assert.AnError)

		h.nebraska.reportErr = nil
		h.patchErr = nil
		assert.Nil(t, h.reconcile().EndGrant)
		assert.NotContains(t, h.node().Annotations, Keys.Request)
	})
}

// nodeConflict fails every Node patch with a conflict, as when the Node
// changed after the pass read it.
func nodeConflict(obj client.Object) error {
	if _, ok := obj.(*corev1.Node); ok {
		return apierrors.NewConflict(schema.GroupResource{Resource: "nodes"}, obj.GetName(), errors.New("changed"))
	}

	return nil
}

// TestAPassDoesntActOnAStateFromBeforeItsWrite checks that a pass that reads a
// Machine from before the service's last write of it, as when a Node's
// update brings it before the cache has the Machine's, does nothing, rather
// than take the Node back to the state the write replaced: here, removing
// the taint from a node that has started to drain.
func TestAPassDoesntActOnAStateFromBeforeItsWrite(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.runTo(PhaseStaging)
	h.agentAnswers(Keys.Status, contract.CodeSuccess)

	staging := machineOf(t, h.client, "acl-1")
	require.Equal(t, PhaseDraining, h.reconcile().Phase)
	require.True(t, h.tainted())

	h.cached = staging

	result, err := h.r.Reconcile(t.Context(), reconcile.Request{NamespacedName: types.NamespacedName{Name: "acl-1"}})
	require.NoError(t, err)
	assert.Equal(t, staleRetry, result.RequeueAfter, "tried again once the cache has the write")
	assert.True(t, h.tainted(), "the Node isn't taken back to Staging")

	h.cached = nil
	h.drainer.left = 1
	assert.Equal(t, PhaseDraining, h.reconcile().Phase)
	assert.True(t, h.tainted())
}

// TestAStoppedUpdateKeepsItsSlotUntilItsWorkloadsRecover checks that an
// update that stops after its drain began gives its slot back only once the
// workloads it moved have recovered and the settle time has passed, as one
// that finishes does, so the next node's drain doesn't add to theirs. A node
// held with its taint keeps its slot after that too.
func TestAStoppedUpdateKeepsItsSlotUntilItsWorkloadsRecover(t *testing.T) {
	t.Parallel()

	for name, tt := range map[string]struct {
		code contract.Code
		// attempts are the failed attempts before this one.
		attempts int
		// keepsSlot is set when the node keeps its slot once the workloads
		// have recovered.
		keepsSlot bool
	}{
		"back to Idle":            {code: contract.CodeOperationFailed},
		"held, keeping its taint": {code: contract.CodeAgentInternalError, keepsSlot: true},
		"held after its third attempt, without its taint": {code: contract.CodeOperationFailed, attempts: maxAttempts - 1},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.runTo(PhaseFinalizing)

			if tt.attempts > 0 {
				state := stateOf(t, h.client, "acl-1")
				state.Attempts = tt.attempts
				require.NoError(t, writeState(t.Context(), h.client, nil, machineOf(t, h.client, "acl-1"), state))
			}

			h.agentAnswers(Keys.Status, tt.code)

			state := h.reconcile()
			require.True(t, state.UsesSlot(), state.Phase)
			require.NotNil(t, state.EndGrant)

			state = h.reconcile()
			assert.Nil(t, state.EndGrant, "the grant ends without waiting for the workloads")
			assert.True(t, state.UsesSlot(), "the workloads haven't recovered")
			assert.Empty(t, h.r.Wake)

			h.drainer.recovered = true
			assert.True(t, h.reconcile().UsesSlot(), "the settle time hasn't passed")

			h.wait(DefaultSettleTime)

			state = h.reconcile()
			assert.Empty(t, state.Workloads)
			assert.Equal(t, tt.keepsSlot, state.UsesSlot())

			if tt.keepsSlot {
				assert.Empty(t, h.r.Wake, "until a person clears the hold")
			} else {
				assert.Len(t, h.r.Wake, 1, "the freed slot wakes the scheduler")
			}
		})
	}
}

func TestAStoppedUpdateGivesItsSlotBackWhenItsWorkloadsDontRecover(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.runTo(PhaseFinalizing)
	h.agentAnswers(Keys.Status, contract.CodeOperationFailed)
	require.True(t, h.reconcile().UsesSlot())

	h.wait(DefaultRecoveryDeadline + time.Second)

	state := h.reconcile()
	assert.Equal(t, PhaseIdle, state.Phase, "the update didn't finish, so its version isn't held")
	assert.Empty(t, state.HeldApp)
	assert.False(t, state.UsesSlot())
	assert.Contains(t, h.events(), "giving its update slot back")
}

// TestANodeHeldWithItsTaintKeepsItsSlotWhenItsWorkloadsDontRecover checks
// that the Event for workloads that didn't recover doesn't say a node held
// with its taint gave its slot back: it keeps it until the hold is cleared.
func TestANodeHeldWithItsTaintKeepsItsSlotWhenItsWorkloadsDontRecover(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.runTo(PhaseFinalizing)
	h.agentAnswers(Keys.Status, contract.CodeAgentInternalError)
	require.Equal(t, PhaseHeld, h.reconcile().Phase)

	h.wait(DefaultRecoveryDeadline + time.Second)

	state := h.reconcile()
	assert.Empty(t, state.Workloads)
	assert.True(t, state.UsesSlot())

	events := h.events()
	assert.Contains(t, events, "it keeps its update slot while it keeps its taint")
	assert.NotContains(t, events, "giving its update slot back")
}

// events returns the Events recorded so far, one per line.
func (h *harness) events() string {
	h.t.Helper()

	recorder, ok := h.r.Recorder.(*events.FakeRecorder)
	require.True(h.t, ok)

	var got []string

	for {
		select {
		case event := <-recorder.Events:
			got = append(got, event)
		default:
			return strings.Join(got, "\n")
		}
	}
}

func TestADipAfterTheWorkloadsRecoverIsntTheUpdates(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.runTo(PhaseRecovering)

	h.wait(DefaultRecoveryDeadline - time.Minute)

	h.drainer.recovered = true
	require.Equal(t, PhaseRecovering, h.reconcile().Phase)

	// Past the recovery deadline, during the settle time.
	h.drainer.recovered = false
	h.wait(2 * time.Minute)
	assert.Equal(t, PhaseRecovering, h.reconcile().Phase, "the workloads recovered once")

	h.wait(DefaultSettleTime)
	assert.Equal(t, PhaseIdle, h.reconcile().Phase)
}

// TestAWorkloadThatArrivesDuringTheDrainIsRecordedFirst checks that the drain
// records a workload whose pods came after the stage, at its availability
// then, before it evicts any pod, and only once that's written.
func TestAWorkloadThatArrivesDuringTheDrainIsRecordedFirst(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.drainer.left = 1
	h.runTo(PhaseDraining)
	require.Equal(t, PhaseDraining, h.reconcile().Phase)

	evictions := h.drainer.evictions
	late := drain.Workload{Kind: "StatefulSet", Namespace: "apps", Name: "db", Available: 2}
	h.drainer.workloads = []drain.Workload{{Kind: "Deployment", Namespace: "apps", Name: "web", Available: 1}, late}

	// The pass that finds it can't write it: nothing may move.
	h.patchErr = func(obj client.Object) error {
		if _, ok := obj.(*unboundedv1alpha3.Machine); ok {
			return apierrors.NewConflict(schema.GroupResource{Group: "unbounded-cloud.io", Resource: "machines"}, obj.GetName(), errors.New("changed"))
		}

		return nil
	}
	require.Error(t, h.tryReconcile())
	assert.Equal(t, evictions, h.drainer.evictions, "nothing moves before the record is written")

	h.patchErr = nil
	state := h.reconcile()
	assert.Equal(t, evictions, h.drainer.evictions, "the pass that records it evicts nothing")
	assert.Equal(t, []drain.Workload{{Kind: "Deployment", Namespace: "apps", Name: "web", Available: 3}, late}, state.Workloads,
		"a workload already recorded keeps its availability from before the drain")

	h.reconcile()
	assert.Equal(t, evictions+1, h.drainer.evictions, "then the drain goes on")
}

// TestTheDrainWaitsForTheTaint checks that no pod is evicted from a node
// without the taint, which would let it be scheduled straight back, while
// the drain deadline still applies.
func TestTheDrainWaitsForTheTaint(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.runTo(PhaseStaging)
	h.agentAnswers(Keys.Status, contract.CodeSuccess)

	h.patchErr = func(obj client.Object) error {
		if _, ok := obj.(*corev1.Node); ok {
			return apierrors.NewForbidden(schema.GroupResource{Resource: "nodes"}, obj.GetName(), errors.New("denied"))
		}

		return nil
	}
	require.Error(t, h.tryReconcile(), "the taint can't be written")
	require.Equal(t, PhaseDraining, stateOf(t, h.client, "acl-1").Phase)
	require.False(t, h.tainted())

	require.Error(t, h.tryReconcile())
	assert.Zero(t, h.drainer.evictions)
	assert.Equal(t, "waiting for the node's taint", stateOf(t, h.client, "acl-1").Reason)

	h.wait(DefaultDrainDeadline + time.Second)
	_ = h.tryReconcile() //nolint:errcheck // The Node still refuses the patch.
	assert.Equal(t, PhaseIdle, stateOf(t, h.client, "acl-1").Phase, "the drain deadline still applies")
	assert.Zero(t, h.drainer.evictions)
}

// testCA returns a self-signed certificate, in PEM.
func testCA(t *testing.T) string {
	t.Helper()

	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	require.NoError(t, err)

	template := &x509.Certificate{
		SerialNumber: big.NewInt(1), Subject: pkix.Name{CommonName: "nebraska-ca"},
		NotBefore: start, NotAfter: start.Add(time.Hour), IsCA: true, BasicConstraintsValid: true,
	}

	der, err := x509.CreateCertificate(rand.Reader, template, template, &key.PublicKey, key)
	require.NoError(t, err)

	return string(pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}))
}

// useCA has Site edge name the CA ConfigMap nebraska-ca, which holds data,
// or, when data is nil, doesn't exist.
func (h *harness) useCA(data map[string]string) {
	h.t.Helper()

	var site unboundedv1alpha3.Site
	require.NoError(h.t, h.client.Get(h.t.Context(), client.ObjectKey{Name: "edge"}, &site))

	site.Spec.Components.CenterPivot.CAConfigMap = "nebraska-ca"
	require.NoError(h.t, h.client.Update(h.t.Context(), &site))

	if data != nil {
		require.NoError(h.t, h.client.Create(h.t.Context(), &corev1.ConfigMap{
			ObjectMeta: metav1.ObjectMeta{Namespace: h.r.Namespace, Name: "nebraska-ca"}, Data: data,
		}))
	}
}

func TestACheckNeedsTheSitesCA(t *testing.T) {
	t.Parallel()

	for name, tt := range map[string]struct {
		data   map[string]string
		reason string
	}{
		"the ConfigMap doesn't exist": {reason: "get CA ConfigMap unbounded-system/nebraska-ca"},
		"no ca.crt":                   {data: map[string]string{"other": "x"}, reason: "holds no PEM certificate"},
		"not a certificate":           {data: map[string]string{"ca.crt": "not PEM"}, reason: "holds no PEM certificate"},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.useCA(tt.data)

			state := h.reconcile()
			assert.Equal(t, PhaseIdle, state.Phase)
			assert.Contains(t, state.Reason, tt.reason)
			assert.Nil(t, state.Grant, "no check is recorded")
			assert.Nil(t, state.EndGrant, "nothing was sent, so there's no grant to end")
			assert.Empty(t, h.nebraska.checks)
		})
	}

	t.Run("a CA that works", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.useCA(map[string]string{"ca.crt": testCA(t)})

		h.recordCheck()
		assert.Equal(t, PhaseStaging, h.reconcile().Phase)
	})

	t.Run("a CA gone before the check's first send", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.useCA(map[string]string{"ca.crt": testCA(t)})
		h.recordCheck()

		require.NoError(t, h.client.Delete(t.Context(), &corev1.ConfigMap{
			ObjectMeta: metav1.ObjectMeta{Namespace: h.r.Namespace, Name: "nebraska-ca"},
		}))

		state := h.reconcile()
		assert.Equal(t, PhaseIdle, state.Phase)
		assert.Nil(t, state.EndGrant, "the check was never sent, so there's no grant to end")
		assert.Empty(t, h.nebraska.checks)
	})

	t.Run("a CA gone once the check is recorded", func(t *testing.T) {
		t.Parallel()

		h := newHarness(t)
		h.useCA(map[string]string{"ca.crt": testCA(t)})
		h.recordCheck()

		// The check may have been sent by a pass whose result was lost.
		h.patchErr = machineConflict
		require.Error(t, h.tryReconcile())
		h.patchErr = nil

		require.NoError(t, h.client.Delete(t.Context(), &corev1.ConfigMap{
			ObjectMeta: metav1.ObjectMeta{Namespace: h.r.Namespace, Name: "nebraska-ca"},
		}))

		state := h.reconcile()
		assert.Equal(t, PhaseIdle, state.Phase)
		assert.NotNil(t, state.EndGrant, "a recorded check's grant is still ended")
	})
}
