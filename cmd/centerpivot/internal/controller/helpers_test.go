// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"encoding/json"
	"slices"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/apimachinery/pkg/util/intstr"
	clientgoscheme "k8s.io/client-go/kubernetes/scheme"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/drain"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/identity"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/omaha"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/rollout"
)

const (
	running = "202606.15.0"
	newer   = "202606.29.0"

	aclApp    = "11111111-2222-3333-4444-555555555555"
	nvidiaApp = "22222222-2222-3333-4444-555555555555"
)

var start = time.Date(2026, 11, 18, 10, 0, 0, 0, time.UTC)

func testScheme(t *testing.T) *runtime.Scheme {
	t.Helper()

	scheme := runtime.NewScheme()
	require.NoError(t, clientgoscheme.AddToScheme(scheme))
	require.NoError(t, unboundedv1alpha3.AddToScheme(scheme))

	return scheme
}

func testClient(t *testing.T, objects ...client.Object) client.Client {
	t.Helper()

	return testClientWith(t, interceptor.Funcs{}, objects...)
}

// testClientWith returns a fake client whose calls go through funcs.
func testClientWith(t *testing.T, funcs interceptor.Funcs, objects ...client.Object) client.Client {
	t.Helper()

	var doc *rollout.Document

	for _, obj := range objects {
		if cm, ok := obj.(*corev1.ConfigMap); ok && cm.Name == rollout.PolicyConfigMap {
			var err error

			doc, err = rollout.Decode([]byte(cm.Data[rollout.PolicyKey]))
			require.NoError(t, err)

			sources, _ := doc.Sources()
			objects = append(objects, testControl(t, true, sources))
		}
	}

	for _, obj := range objects {
		m, ok := obj.(*unboundedv1alpha3.Machine)
		if !ok || doc == nil {
			continue
		}

		state := StateOf(m)
		if !state.outstanding() || state.Admission != nil || state.unreadable {
			continue
		}

		if state.Policy == "" {
			state.Policy = m.Labels[names.PolicyLabel]
		}

		if entry := doc.Policies[state.Policy]; entry != nil {
			state.Admission = &admission{Revision: entry.Revision, Drain: entry.Settings.Drain, CAConfigMap: entry.Settings.CAConfigMap, App: "acl"}
			state.Timing = timingFor(entry.Settings)
			value, err := state.Marshal()
			require.NoError(t, err)

			m.Annotations[names.StateAnnotation] = value
		}
	}

	return fake.NewClientBuilder().
		WithScheme(testScheme(t)).
		WithObjects(objects...).
		WithIndex(&unboundedv1alpha3.Machine{}, MachineNodeIndex, IndexMachineNode).
		WithIndex(&unboundedv1alpha3.Machine{}, HeldAppIndex, IndexHeldApp).
		WithInterceptorFuncs(funcs).
		Build()
}

const testNamespace = "unbounded-system"

func testStore(c client.Reader) *Policies {
	return &Policies{Reader: c, Namespace: testNamespace, MachineOperations: true}
}

func testPolicy(name string, limit *intstr.IntOrString) rollout.Spec {
	return rollout.Spec{Name: name, NebraskaURL: "https://nebraska.example.com/v1/update", Apps: []App{{Name: "acl", AppID: aclApp, DefaultTrack: "stable"}}, MaxUnavailable: limit}
}

func policyConfig(t testing.TB, specs ...rollout.Spec) *corev1.ConfigMap {
	t.Helper()

	data, err := json.Marshal(map[string]any{"policies": specs})
	require.NoError(t, err)

	return &corev1.ConfigMap{ObjectMeta: metav1.ObjectMeta{Name: rollout.PolicyConfigMap, Namespace: testNamespace}, Data: map[string]string{rollout.PolicyKey: string(data)}}
}

func testControl(t testing.TB, enabled bool, sources []rollout.Source) *corev1.ConfigMap {
	t.Helper()

	raw, err := json.Marshal(rollout.Control{Enabled: enabled, Allowed: sources})
	require.NoError(t, err)

	return &corev1.ConfigMap{ObjectMeta: metav1.ObjectMeta{Name: rollout.Installation, Namespace: testNamespace}, Data: map[string]string{rollout.ControlKey: string(raw)}}
}

func (h *harness) setControl(enabled bool, sources []rollout.Source) {
	h.t.Helper()
	cm := testControl(h.t, enabled, sources)

	var old corev1.ConfigMap
	require.NoError(h.t, h.client.Get(h.t.Context(), client.ObjectKeyFromObject(cm), &old))
	cm.ResourceVersion = old.ResourceVersion
	require.NoError(h.t, h.client.Update(h.t.Context(), cm))
}

func (h *harness) setPolicy(spec rollout.Spec) {
	h.t.Helper()
	cm := policyConfig(h.t, spec)

	var old corev1.ConfigMap
	require.NoError(h.t, h.client.Get(h.t.Context(), client.ObjectKeyFromObject(cm), &old))
	cm.ResourceVersion = old.ResourceVersion
	require.NoError(h.t, h.client.Update(h.t.Context(), cm))
	doc, err := rollout.Decode([]byte(cm.Data[rollout.PolicyKey]))
	require.NoError(h.t, err)

	sources, _ := doc.Sources()
	h.setControl(true, sources)
	// A fixture changed before the first pass models a fresh reservation.
	m := machineOf(h.t, h.client, "acl-1")

	s := StateOf(m)
	if s.Phase == PhaseChecking && s.Grant == nil {
		s.Admission = &admission{Revision: doc.Policies[spec.Name].Revision, Drain: spec.Settings().Drain, CAConfigMap: spec.CAConfigMap, App: spec.Apps[0].Name}
		s.Timing = timingFor(spec.Settings())
		require.NoError(h.t, writeState(h.t.Context(), h.client, nil, m, s))
	}
}

func enrolled(m *unboundedv1alpha3.Machine, policy string) *unboundedv1alpha3.Machine {
	if policy == "" {
		delete(m.Labels, names.PolicyLabel)
	} else {
		m.Labels[names.PolicyLabel] = policy
	}

	return m
}

// testNode returns a Ready managed ACL node in the policy, whose agent reports
// version.
func testNode(t *testing.T, name, site, version string) *corev1.Node {
	t.Helper()

	info, err := identity.NewAgentInfo("34a267d412544d6a9e97b5ba6762f6e7", version)
	require.NoError(t, err)

	value, err := info.Marshal()
	require.NoError(t, err)

	return &corev1.Node{
		ObjectMeta: metav1.ObjectMeta{
			Name: name,
			UID:  types.UID(name + "-uid"),
			Labels: map[string]string{
				names.ManagedLabel:                    "true",
				unboundedv1alpha3.MachineSiteLabelKey: site,
				corev1.LabelArchStable:                "amd64",
			},
			Annotations: map[string]string{names.AgentInfoAnnotation: value},
		},
		Status: corev1.NodeStatus{Conditions: []corev1.NodeCondition{{Type: corev1.NodeReady, Status: corev1.ConditionTrue}}},
	}
}

// testMachine returns the Machine of a managed node in policy edge.
func testMachine(t *testing.T, name string, state *State) *unboundedv1alpha3.Machine {
	t.Helper()

	machine := &unboundedv1alpha3.Machine{
		ObjectMeta: metav1.ObjectMeta{Name: name, Labels: map[string]string{names.PolicyLabel: "edge"}},
		Spec: unboundedv1alpha3.MachineSpec{Kubernetes: &unboundedv1alpha3.KubernetesSpec{
			NodeLabels: map[string]string{names.ManagedLabel: "true"},
		}},
	}

	if state != nil {
		value, err := state.Marshal()
		require.NoError(t, err)

		machine.Annotations = map[string]string{names.StateAnnotation: value}
	}

	return machine
}

func machineOf(t *testing.T, c client.Client, name string) *unboundedv1alpha3.Machine {
	t.Helper()

	var machine unboundedv1alpha3.Machine
	require.NoError(t, c.Get(t.Context(), client.ObjectKey{Name: name}, &machine))

	return &machine
}

func stateOf(t *testing.T, c client.Client, name string) State {
	t.Helper()

	return StateOf(machineOf(t, c, name))
}

// fakeNebraska answers every update check with result, as Nebraska would: a
// grant of the version the node already runs is no update. It answers every
// report of a failed update with reportErr, and of a finished one with
// successErr.
type fakeNebraska struct {
	result     omaha.Result
	err        error
	checks     []omaha.Check
	reportErr  error
	failures   []omaha.Check
	successErr error
	// successes are the reports of finished updates, and successFrom the
	// version each reports the node updated from.
	successes   []omaha.Check
	successFrom []string
}

func (f *fakeNebraska) UpdateCheck(_ context.Context, _ string, check omaha.Check) (omaha.Result, error) {
	f.checks = append(f.checks, check)

	if f.err == nil && f.result.Kind == omaha.Granted && f.result.Version == check.Version {
		return omaha.Result{Kind: omaha.NoUpdate}, nil
	}

	return f.result, f.err
}

func (f *fakeNebraska) ReportFailure(_ context.Context, _ string, check omaha.Check) error {
	f.failures = append(f.failures, check)

	return f.reportErr
}

func (f *fakeNebraska) ReportSuccess(_ context.Context, _ string, check omaha.Check, from string) error {
	f.successes = append(f.successes, check)
	f.successFrom = append(f.successFrom, from)

	return f.successErr
}

// fakeDrainer drains as told: its node's pods belong to workloads, and
// left of them are still there after each eviction.
type fakeDrainer struct {
	blocked      error
	left         int
	workloads    []drain.Workload
	workloadsErr error
	recovered    bool
	recoveredErr error
	// evictions counts the calls to Evict.
	evictions int
}

func (f *fakeDrainer) Check(context.Context, string, drain.Options) error { return f.blocked }

func (f *fakeDrainer) Pods(context.Context, string, drain.Options) (*drain.Pods, error) {
	if f.workloadsErr != nil {
		return nil, f.workloadsErr
	}

	return &drain.Pods{Workloads: slices.Clone(f.workloads)}, nil
}

func (f *fakeDrainer) Evict(context.Context, *drain.Pods) (int, error) {
	f.evictions++

	return f.left, nil
}

func (f *fakeDrainer) Recovered(context.Context, []drain.Workload) (bool, error) {
	return f.recovered, f.recoveredErr
}
