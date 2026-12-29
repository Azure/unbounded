// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package centerpivot

import (
	"bytes"
	"context"
	"fmt"
	"slices"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	appsv1 "k8s.io/api/apps/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/utils/ptr"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"
	"sigs.k8s.io/controller-runtime/pkg/log"
	"sigs.k8s.io/controller-runtime/pkg/log/zap"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/operatorapi"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
)

const (
	server = "https://nebraska.example.com/v1/update"
	appID  = "11111111-2222-3333-4444-555555555555"
)

func site(name string, enabled bool) unboundedv1alpha3.Site {
	return unboundedv1alpha3.Site{
		ObjectMeta: metav1.ObjectMeta{Name: name},
		Spec: unboundedv1alpha3.SiteSpec{Components: unboundedv1alpha3.SiteComponents{
			CenterPivot: &unboundedv1alpha3.CenterPivotComponentSpec{
				SiteComponentSpec: unboundedv1alpha3.SiteComponentSpec{Enabled: ptr.To(enabled)},
				NebraskaURL:       server,
				Apps:              []unboundedv1alpha3.CenterPivotApp{{Name: "acl", AppID: appID}},
			},
		}},
	}
}

func testEnv(t *testing.T, objects ...client.Object) *component.Env {
	t.Helper()

	scheme := runtime.NewScheme()
	require.NoError(t, unboundedv1alpha3.AddToScheme(scheme))

	return &component.Env{
		Client:    fake.NewClientBuilder().WithScheme(scheme).WithObjects(objects...).Build(),
		Scheme:    scheme,
		Namespace: component.DefaultNamespace,
		Config:    component.Config{ImageRegistry: "ghcr.io/azure", ImageTag: "v1.2.3"},
	}
}

func TestEnabledFor(t *testing.T) {
	t.Parallel()

	assert.False(t, EnabledFor(&unboundedv1alpha3.Site{}), "off unless enabled")
	assert.True(t, EnabledFor(ptr.To(site("edge", true))))
	assert.False(t, EnabledFor(ptr.To(site("edge", false))))
}

func TestPlanInstallsTheServiceAndNodeInfo(t *testing.T) {
	t.Parallel()

	plan, result, err := (Component{}).Plan(t.Context(), testEnv(t), []unboundedv1alpha3.Site{site("edge", true), site("core", false)})
	require.NoError(t, err)
	assert.True(t, result.Ready, result.Message)

	var refs []string

	for _, op := range plan.Operations {
		refs = append(refs, op.Ref().String())

		switch op.Object.GetKind() {
		case "Deployment", "DaemonSet":
			assert.True(t, op.Overridable, op.Ref().String())

			containers, _, _ := unstructured.NestedSlice(op.Object.Object, "spec", "template", "spec", "containers")
			assert.Equal(t, "ghcr.io/azure/centerpivot:v1.2.3", containers[0].(map[string]any)["image"], op.Ref().String()) //nolint:errcheck
		}
	}

	for _, want := range []string{
		"Deployment/unbounded-system/centerpivot",
		"DaemonSet/unbounded-system/centerpivot-node-info",
		"ClusterRole/centerpivot",
		"ClusterRole/centerpivot-node-info",
		"ValidatingAdmissionPolicy/centerpivot-node-restriction",
		"ValidatingAdmissionPolicy/centerpivot-machine-restriction",
		"ValidatingAdmissionPolicy/centerpivot-machine-state-protection",
		"ValidatingAdmissionPolicy/centerpivot-node-info-restriction",
	} {
		assert.Contains(t, refs, want)
	}
}

func TestPlanRemovesEverythingWhenNoSiteEnablesIt(t *testing.T) {
	t.Parallel()

	plan, result, err := (Component{}).Plan(t.Context(), testEnv(t), []unboundedv1alpha3.Site{site("edge", false), {}})
	require.NoError(t, err)
	assert.Equal(t, component.ReasonDisabled, result.Reason)

	installed, _, err := (Component{}).Plan(t.Context(), testEnv(t), []unboundedv1alpha3.Site{site("edge", true)})
	require.NoError(t, err)

	var applied, deleted []string
	for _, op := range installed.Operations {
		applied = append(applied, op.Ref().String())
	}

	for _, op := range plan.Operations {
		assert.Equal(t, component.OpDelete, op.Kind)

		deleted = append(deleted, op.Ref().String())
	}

	slices.Sort(applied)
	slices.Sort(deleted)
	assert.Equal(t, applied, deleted, "cleanup deletes exactly what install applies")
}

func TestPlanWarnsOnDisable(t *testing.T) {
	t.Parallel()

	scheme := runtime.NewScheme()
	require.NoError(t, unboundedv1alpha3.AddToScheme(scheme))
	require.NoError(t, appsv1.AddToScheme(scheme))

	deployment := &appsv1.Deployment{ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: component.DefaultNamespace}}
	deleting := deployment.DeepCopy()
	deleting.DeletionTimestamp = ptr.To(metav1.Now())
	deleting.Finalizers = []string{"example.com/cleanup"}
	grant := &unboundedv1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{
		Name: "acl-2", Finalizers: []string{operatorapi.GrantFinalizer},
		Annotations: map[string]string{operatorapi.StateAnnotation: `{"phase":"Staging","grant":{"server":"https://example.com/secret"}}`},
	}}
	held := &unboundedv1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{
		Name: "acl-1", Annotations: map[string]string{operatorapi.StateAnnotation: `{"phase":"Held","reason":"secret"}`},
	}}
	idle := &unboundedv1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{
		Name: "acl-0", Finalizers: []string{"example.com/grant"},
		Annotations: map[string]string{operatorapi.StateAnnotation: `{"phase":"Idle"}`},
	}}
	withoutFinalizer := func(name, state string) client.Object {
		return &unboundedv1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{
			Name: name, Annotations: map[string]string{operatorapi.StateAnnotation: state},
		}}
	}

	for _, tt := range []struct {
		name    string
		objects []client.Object
		noSites bool
		getErr  error
		listErr error
		lists   int
		want    []string
	}{
		{name: "already off", objects: []client.Object{grant, held}},
		{name: "already removing", objects: []client.Object{deleting, grant}},
		{name: "nothing stranded", objects: []client.Object{deployment, idle}, lists: 1},
		{
			name: "last Site disabled", objects: []client.Object{deployment, grant, idle, held}, lists: 1,
			want: []string{
				`"grantFinalizers":1`, `"holds":1`, `"firstMachine":"acl-1"`,
				"update requests, taints or autoscaler protections", "before manual cleanup",
			},
		},
		{
			name: "last Site deleted with a finalizer alone", noSites: true, lists: 1,
			objects: []client.Object{deployment, &unboundedv1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{
				Name: "acl-2", Finalizers: []string{"centerpivot.unbounded-cloud.io/grant"},
			}}},
			want: []string{`"grantFinalizers":1`, `"holds":0`, `"firstMachine":"acl-2"`},
		},
		{
			name: "unfinished work without grants", lists: 1,
			objects: []client.Object{
				deployment, idle,
				withoutFinalizer("acl-3", `{"phase":"Checking"}`),
				withoutFinalizer("acl-4", `{"phase":"Recovering"}`),
				withoutFinalizer("acl-5", `{"phase":"Idle","workloads":[{"name":"web"}]}`),
			},
			want: []string{`"unfinished":3`, `"grantFinalizers":0`, `"holds":0`, `"firstMachine":"acl-3"`},
		},
		{
			name: "pending report without finalizer", lists: 1,
			objects: []client.Object{deployment, withoutFinalizer("acl-6", `{"phase":"Idle","endGrant":{"server":"https://example.com/secret"}}`)},
			want:    []string{`"unfinished":1`, `"grantFinalizers":0`},
		},
		{
			name: "unreadable state", lists: 1,
			objects: []client.Object{deployment, withoutFinalizer("acl-6", `{`), withoutFinalizer("acl-7", `{}`)},
			want:    []string{`"holds":2`},
		},
		{
			name: "hold alone", objects: []client.Object{deployment, held}, lists: 1,
			want: []string{`"grantFinalizers":0`, `"holds":1`},
		},
		{
			name: "deployment cache read failed", getErr: assert.AnError,
			want: []string{"couldn't read the Deployment"},
		},
		{
			name: "machine cache read failed", objects: []client.Object{deployment}, lists: 1, listErr: assert.AnError,
			want: []string{"without checking"},
		},
	} {
		t.Run(tt.name, func(t *testing.T) {
			var logs bytes.Buffer

			ctx := log.IntoContext(t.Context(), zap.New(zap.WriteTo(&logs)))
			lists := 0
			cl := fake.NewClientBuilder().WithScheme(scheme).WithObjects(tt.objects...).WithInterceptorFuncs(interceptor.Funcs{
				Get: func(ctx context.Context, c client.WithWatch, key client.ObjectKey, obj client.Object, opts ...client.GetOption) error {
					if tt.getErr != nil {
						return tt.getErr
					}

					return c.Get(ctx, key, obj, opts...)
				},
				List: func(ctx context.Context, c client.WithWatch, list client.ObjectList, opts ...client.ListOption) error {
					lists++

					require.IsType(t, &metav1.PartialObjectMetadataList{}, list)

					if tt.listErr != nil {
						return tt.listErr
					}

					return c.List(ctx, list, opts...)
				},
			}).Build()

			var sites []unboundedv1alpha3.Site
			if !tt.noSites {
				sites = append(sites, site("edge", false))
			}

			env := &component.Env{Client: cl, Namespace: component.DefaultNamespace}
			plan, result, err := (Component{}).Plan(ctx, env, sites)
			require.NoError(t, err)
			assert.Equal(t, cleanupPlan(env.Namespace), plan)
			assert.Equal(t, component.Disabled("no Site enables centerpivot"), result)
			assert.Equal(t, tt.lists, lists)
			assert.NotContains(t, logs.String(), "secret")
			assert.Equal(t, len(tt.want) > 0, logs.Len() > 0, logs.String())

			for _, want := range tt.want {
				assert.Contains(t, logs.String(), want)
			}
		})
	}
}

func TestPlanReportsHolds(t *testing.T) {
	t.Parallel()

	// centerpivot writes these states; operatorapi's tests check that
	// StatusOf reads them as centerpivot does.
	tests := []struct {
		name      string
		state     string
		site      string
		wantReady bool
		want      []string
	}{
		{
			name:  "a hold on the app",
			state: `{"phase":"Held","heldApp":"acl-app","reason":"the node didn't boot 3.0.20261106"}`,
			site:  "edge",
			want:  []string{"no update of app acl-app starts", "acl-1", "didn't boot"},
		},
		{
			name:      "a hold on the node only",
			state:     `{"phase":"Held","reason":"3 attempts failed"}`,
			site:      "edge",
			wantReady: true,
			want:      []string{"Machine acl-1 isn't updated", "3 attempts failed"},
		},
		{
			name:      "a hold that keeps the node's taint",
			state:     `{"phase":"Held","keepTaint":true,"reason":"the agent didn't answer the finalize request"}`,
			site:      "edge",
			wantReady: true,
			want:      []string{"Machine acl-1 isn't updated", "keeps its taint, and its Site's update slot, until the hold is cleared"},
		},
		{
			name:      "a hold whose grant is still being ended",
			state:     `{"phase":"Held","endGrant":{"server":"https://nebraska.example.com/v1/update"},"reason":"3 attempts failed"}`,
			site:      "edge",
			wantReady: true,
			want:      []string{"Machine acl-1 isn't updated", "Once its Nebraska grant is ended, remove"},
		},
		{
			name: "a hold whose grant is ended while its workloads recover",
			state: `{"phase":"Held","endGrant":{"server":"https://nebraska.example.com/v1/update"},` +
				`"workloads":[{"kind":"Deployment","namespace":"apps","name":"web","available":3}],"reason":"finalizing failed"}`,
			site:      "edge",
			wantReady: true,
			want:      []string{"Once its Nebraska grant is ended and the workloads it moved recover, remove"},
		},
		{
			name:      "a state that can't be read",
			state:     `{`,
			site:      "edge",
			wantReady: true,
			want:      []string{"Machine acl-1 isn't updated", "its state can't be read"},
		},
		{
			name:      "an update in progress",
			state:     `{"phase":"Draining"}`,
			site:      "edge",
			wantReady: true,
			want:      []string{"component reconciled"},
		},
		{
			name:      "a hold in a Site without centerpivot",
			state:     `{"phase":"Held","heldApp":"acl-app","reason":"the node didn't boot"}`,
			site:      "core",
			wantReady: true,
			want:      []string{"component reconciled"},
		},
		{
			// Machines bootstrapped by earlier versions of kubectl-unbounded
			// have no site label; the state names the Site.
			name:  "a hold on a Machine without a site label",
			state: `{"phase":"Held","site":"edge","heldApp":"acl-app","reason":"the node didn't boot"}`,
			want:  []string{"no update of app acl-app starts", "acl-1"},
		},
		{
			name:      "a state that can't be read, on a Machine without a site label",
			state:     `{`,
			wantReady: true,
			want:      []string{"Machine acl-1 isn't updated", "its state can't be read"},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			machine := &unboundedv1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{
				Name:        "acl-1",
				Labels:      map[string]string{},
				Annotations: map[string]string{operatorapi.StateAnnotation: tt.state},
			}}
			if tt.site != "" {
				machine.Labels[unboundedv1alpha3.MachineSiteLabelKey] = tt.site
			}

			_, result, err := (Component{}).Plan(t.Context(), testEnv(t, machine), []unboundedv1alpha3.Site{site("edge", true), site("core", false)})
			require.NoError(t, err)
			assert.Equal(t, tt.wantReady, result.Ready)

			if !tt.wantReady {
				assert.Equal(t, ReasonUpdatesHeld, result.Reason)
			}

			for _, want := range tt.want {
				assert.Contains(t, result.Message, want)
			}
		})
	}
}

// TestPlanReportsGrantsNotEnded checks that a grant centerpivot hasn't been
// able to end for a while makes the condition false, naming the Machine and
// the server's host, but not its URL, which may carry Nebraska's secret, and
// that one still being ended is looked at again when it would have taken too
// long.
func TestPlanReportsGrantsNotEnded(t *testing.T) {
	t.Parallel()

	now := time.Date(2026, 11, 18, 10, 0, 0, 0, time.UTC)
	ending := func(since time.Time) string {
		return fmt.Sprintf(`{"phase":"Idle","endGrant":{"server":"https://nebraska.example.com/v1/update?secret=s"},"endingSince":%q}`,
			since.Format(time.RFC3339))
	}

	tests := []struct {
		name        string
		state       string
		wantReady   bool
		wantReason  string
		want        []string
		wantRecheck time.Duration
	}{
		{
			name:       "not ended for a while",
			state:      ending(now.Add(-15 * time.Minute)),
			wantReason: ReasonGrantsNotEnded,
			want: []string{
				"Machine acl-1's Nebraska grant on nebraska.example.com since 2026-11-18T09:45:00Z",
				"may block updates", "correct the duplicate mapping", "can't report the grant or remove the finalizer",
			},
		},
		{
			name:        "being ended",
			state:       ending(now.Add(-time.Minute)),
			wantReady:   true,
			wantReason:  component.ReasonReconciled,
			wantRecheck: 9 * time.Minute,
		},
		{
			name:       "a hold that stops an app comes first",
			state:      `{"phase":"Held","heldApp":"acl-app","reason":"the node didn't boot","endGrant":{"server":"https://n.example.com/u"},"endingSince":"2026-11-18T09:00:00Z"}`,
			wantReason: ReasonUpdatesHeld,
			want:       []string{"no update of app acl-app starts"},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			machine := &unboundedv1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{
				Name:        "acl-1",
				Labels:      map[string]string{unboundedv1alpha3.MachineSiteLabelKey: "edge"},
				Annotations: map[string]string{operatorapi.StateAnnotation: tt.state},
			}}

			c := Component{now: func() time.Time { return now }}

			_, result, err := c.Plan(t.Context(), testEnv(t, machine), []unboundedv1alpha3.Site{site("edge", true)})
			require.NoError(t, err)
			assert.Equal(t, tt.wantReady, result.Ready)
			assert.Equal(t, tt.wantReason, result.Reason)
			assert.Equal(t, tt.wantRecheck, result.RequeueAfter)
			assert.NotContains(t, result.Message, "secret")

			for _, want := range tt.want {
				assert.Contains(t, result.Message, want)
			}
		})
	}
}

// TestPlanAllowsTheEnabledSitesSources checks that the node policy lets update
// requests name the Nebraska URL and apps of each Site that enables
// centerpivot, and of no other Site.
func TestPlanAllowsTheEnabledSitesSources(t *testing.T) {
	t.Parallel()

	edge := site("edge", true)
	edge.Spec.Components.CenterPivot.Apps = append(edge.Spec.Components.CenterPivot.Apps,
		unboundedv1alpha3.CenterPivotApp{Name: "acl-nvidia", AppID: "22222222-2222-3333-4444-555555555555"})

	core := site("core", false)
	core.Spec.Components.CenterPivot.NebraskaURL = "https://core.example.com/v1/update"

	plan, _, err := (Component{}).Plan(t.Context(), testEnv(t), []unboundedv1alpha3.Site{edge, core})
	require.NoError(t, err)

	var policy *unstructured.Unstructured

	for _, op := range plan.Operations {
		if op.Object.GetKind() == "ValidatingAdmissionPolicy" && op.Object.GetName() == operatorapi.NodePolicyName {
			policy = op.Object
		}
	}

	require.NotNil(t, policy)

	want := policy.DeepCopy()
	require.NoError(t, operatorapi.SetAllowedSources(want, []operatorapi.Source{
		{NebraskaURL: server, AppID: appID},
		{NebraskaURL: server, AppID: "22222222-2222-3333-4444-555555555555"},
	}))
	assert.Equal(t, want.Object, policy.Object)
}
