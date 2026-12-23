// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package daemon

import (
	"context"
	"errors"
	"log/slog"
	"testing"
	"testing/synctest"
	"time"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime/schema"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"
	"sigs.k8s.io/controller-runtime/pkg/manager"
)

const testAgentVersion = "unbounded-agent/v0.0.10"

type nodeFactsTestManager struct {
	ctrl.Manager
	client   client.Client
	runnable manager.Runnable
}

func (m *nodeFactsTestManager) GetClient() client.Client { return m.client }

func (m *nodeFactsTestManager) Add(r manager.Runnable) error {
	m.runnable = r

	return nil
}

func TestNodeFactsDoesNotRegisterWithNonpositiveInterval(t *testing.T) {
	mgr := &nodeFactsTestManager{}
	log := slog.New(slog.DiscardHandler)
	require.NoError(t, SetupNodeFacts(mgr, log, "local", NodeFactsOptions{}))
	require.Nil(t, mgr.runnable)

	opts := NodeFactsOptions{AgentVersion: testAgentVersion, ReportInterval: -time.Second}
	require.ErrorContains(t, SetupNodeFacts(mgr, log, "local", opts), "report interval must not be negative")
	require.Nil(t, mgr.runnable)
}

func TestNodeFactsReportAtStartupAndAfterNodeReplacement(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		const interval = 20 * time.Second

		node := &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: "local"}}
		mgr := &nodeFactsTestManager{client: fake.NewClientBuilder().WithObjects(node).Build()}
		require.NoError(t, SetupNodeFacts(mgr, slog.New(slog.DiscardHandler), node.Name, NodeFactsOptions{
			AgentVersion: testAgentVersion, ReportInterval: interval,
		}))

		ctx, cancel := context.WithCancel(t.Context())
		defer cancel()

		done := make(chan error, 1)
		go func() { done <- mgr.runnable.Start(ctx) }()

		synctest.Wait()

		var got corev1.Node

		key := client.ObjectKeyFromObject(node)
		require.NoError(t, mgr.client.Get(ctx, key, &got))
		require.Equal(t, testAgentVersion, got.Annotations[agentVersionAnnotation])

		require.NoError(t, mgr.client.Delete(ctx, &got))
		require.NoError(t, mgr.client.Create(ctx, &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: node.Name}}))
		time.Sleep(interval - time.Nanosecond)
		require.NoError(t, mgr.client.Get(ctx, key, &got))
		require.NotContains(t, got.Annotations, agentVersionAnnotation)

		time.Sleep(time.Nanosecond)
		synctest.Wait()
		require.NoError(t, mgr.client.Get(ctx, key, &got))
		require.Equal(t, testAgentVersion, got.Annotations[agentVersionAnnotation])
		cancel()
		require.NoError(t, <-done)
	})
}

func TestNodeFactsPatchOnlyChangedAnnotations(t *testing.T) {
	node := &corev1.Node{
		ObjectMeta: metav1.ObjectMeta{
			Name: "local",
			Annotations: map[string]string{
				hostOSImageAnnotation: "Red Hat Enterprise Linux 9.8 (Plow)",
				"example.com/keep":    "unchanged",
			},
		},
		Status: corev1.NodeStatus{NodeInfo: corev1.NodeSystemInfo{OSImage: "Ubuntu 24.04.4 LTS"}},
	}

	const image = "Red Hat Enterprise Linux 9.9 (Plow)"

	patches := 0
	c := fake.NewClientBuilder().WithObjects(node, &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: "other"}}).
		WithInterceptorFuncs(interceptor.Funcs{
			Patch: func(ctx context.Context, c client.WithWatch, obj client.Object, patch client.Patch, opts ...client.PatchOption) error {
				patches++

				require.Equal(t, node.Name, obj.GetName())
				body, err := patch.Data(obj)
				require.NoError(t, err)
				require.JSONEq(t, `{"metadata":{"resourceVersion":"`+obj.GetResourceVersion()+`","annotations":{"unbounded-cloud.io/host-os-image":"`+image+`","unbounded-cloud.io/agent-version":"`+testAgentVersion+`"}}}`, string(body))

				return c.Patch(ctx, obj, patch, opts...)
			},
		}).Build()
	p := nodeFactsPublisher{client: c, nodeName: node.Name, agentVersion: testAgentVersion, readOSRelease: func() (map[string]string, error) {
		return map[string]string{"PRETTY_NAME": image}, nil
	}}

	require.NoError(t, p.sync(t.Context()))
	require.NoError(t, p.sync(t.Context()))
	require.Equal(t, 1, patches)

	var got corev1.Node
	require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(node), &got))
	require.Equal(t, map[string]string{hostOSImageAnnotation: image, agentVersionAnnotation: testAgentVersion, "example.com/keep": "unchanged"}, got.Annotations)
	require.Equal(t, node.Status.NodeInfo, got.Status.NodeInfo)
}

func TestNodeFactsSkipsMissingNodeAndSurfacesPatchErrors(t *testing.T) {
	denied := apierrors.NewForbidden(schema.GroupResource{Resource: "nodes"}, "local", errors.New("patch denied"))
	for _, tt := range []struct {
		name string
		node *corev1.Node
		want error
	}{
		{name: "Node not created yet"},
		{name: "patch denied", node: &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: "local"}}, want: denied},
	} {
		t.Run(tt.name, func(t *testing.T) {
			b := fake.NewClientBuilder().WithInterceptorFuncs(interceptor.Funcs{
				Patch: func(context.Context, client.WithWatch, client.Object, client.Patch, ...client.PatchOption) error {
					return denied
				},
			})
			if tt.node != nil {
				b.WithObjects(tt.node)
			}

			p := nodeFactsPublisher{client: b.Build(), nodeName: "local", agentVersion: testAgentVersion, readOSRelease: func() (map[string]string, error) {
				return map[string]string{"PRETTY_NAME": "Microsoft Azure Linux 3.0"}, nil
			}}

			require.ErrorIs(t, p.sync(t.Context()), tt.want)
		})
	}
}

func TestNodeFactsReportsVersionWithoutHostOSImage(t *testing.T) {
	for _, readErr := range []error{nil, errors.New("read os-release")} {
		node := &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: "local", Annotations: map[string]string{hostOSImageAnnotation: "last reported image"}}}
		c := fake.NewClientBuilder().WithObjects(node).Build()
		p := nodeFactsPublisher{client: c, nodeName: node.Name, agentVersion: testAgentVersion, readOSRelease: func() (map[string]string, error) {
			return nil, readErr
		}}

		require.ErrorIs(t, p.sync(t.Context()), readErr)

		var got corev1.Node
		require.NoError(t, c.Get(t.Context(), client.ObjectKeyFromObject(node), &got))
		require.Equal(t, testAgentVersion, got.Annotations[agentVersionAnnotation])
		require.Equal(t, "last reported image", got.Annotations[hostOSImageAnnotation])
	}
}
