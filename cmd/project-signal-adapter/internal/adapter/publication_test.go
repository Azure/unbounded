// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package adapter

import (
	"errors"
	"strings"
	"testing"

	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	dynamicfake "k8s.io/client-go/dynamic/fake"
	kubernetesfake "k8s.io/client-go/kubernetes/fake"
	k8stesting "k8s.io/client-go/testing"

	signalv1 "github.com/Azure/unbounded/api/signal/v1alpha1"
)

func TestPublicationClaimRejectsStaleOwnerPodLateWrite(t *testing.T) {
	t.Parallel()

	namespace := "project-signal"
	run := publicationRun(t, namespace)
	workflow := testWorkflow("run-a1", "workflow-uid")
	workflow.SetNamespace(namespace)
	oldPod := &corev1.Pod{
		ObjectMeta: metav1.ObjectMeta{Name: "adapter-old", Namespace: namespace, UID: "old-pod-uid"},
		Status:     corev1.PodStatus{Phase: corev1.PodFailed},
	}
	newPod := &corev1.Pod{
		ObjectMeta: metav1.ObjectMeta{Name: "adapter-new", Namespace: namespace, UID: "new-pod-uid"},
		Status:     corev1.PodStatus{Phase: corev1.PodRunning},
	}
	kube := kubernetesfake.NewSimpleClientset(oldPod, newPod)
	dynamic := dynamicfake.NewSimpleDynamicClient(runtime.NewScheme(), run, workflow)

	oldRunner := &Runner{Dynamic: dynamic, Kubernetes: kube}
	if err := oldRunner.AcquirePublicationClaim(
		t.Context(),
		namespace,
		"stage-result",
		workflow.GetName(),
		run.GetName(),
		oldPod.Name,
		oldPod.UID,
	); err != nil {
		t.Fatalf("acquire old claim: %v", err)
	}

	newRunner := &Runner{Dynamic: dynamic, Kubernetes: kube}
	if err := newRunner.AcquirePublicationClaim(
		t.Context(),
		namespace,
		"stage-result",
		workflow.GetName(),
		run.GetName(),
		newPod.Name,
		newPod.UID,
	); err != nil {
		t.Fatalf("take over publication claim: %v", err)
	}

	if err := oldRunner.verifyPublicationClaim(t.Context()); err == nil ||
		!strings.Contains(err.Error(), "stale publication owner Pod") {
		t.Fatalf("stale owner verification error = %v", err)
	}

	if err := newRunner.verifyPublicationClaim(t.Context()); err != nil {
		t.Fatalf("new owner verification: %v", err)
	}
}

func TestCreateOrVerifyResultConfigMapIsRetryIdempotent(t *testing.T) {
	t.Parallel()

	immutable := true
	result := &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{
			Name:        "stage-result",
			Namespace:   "project-signal",
			Labels:      map[string]string{"run": "run"},
			Annotations: map[string]string{"digest": "sha256:value"},
		},
		Immutable:  &immutable,
		BinaryData: map[string][]byte{"result.json": []byte(`{"verdict":"Pass"}`)},
	}
	runner := &Runner{Kubernetes: kubernetesfake.NewSimpleClientset()}

	if err := runner.createOrVerifyResultConfigMap(t.Context(), result); err != nil {
		t.Fatal(err)
	}

	if err := runner.createOrVerifyResultConfigMap(t.Context(), result.DeepCopy()); err != nil {
		t.Fatalf("identical retry error = %v", err)
	}

	changed := result.DeepCopy()

	changed.BinaryData["result.json"] = []byte(`{"verdict":"Fail"}`)
	if err := runner.createOrVerifyResultConfigMap(t.Context(), changed); err == nil ||
		!strings.Contains(err.Error(), "does not match") {
		t.Fatalf("conflicting retry error = %v", err)
	}
}

func TestCreateOrVerifyResultConfigMapReplacesStaleClaimResult(t *testing.T) {
	t.Parallel()

	const namespace = "project-signal"

	immutable := true
	claim := &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{
			Name:            publicationClaimName("stage-result"),
			Namespace:       namespace,
			ResourceVersion: "42",
			Annotations: map[string]string{
				publicationOwnerPodNameAnnotation:       "adapter-new",
				publicationOwnerPodUIDAnnotation:        "new-pod-uid",
				publicationRunUIDAnnotation:             "run-uid",
				publicationRunGenerationAnnotation:      "3",
				publicationRunResourceVersionAnnotation: "17",
				publicationWorkflowUIDAnnotation:        "workflow-uid",
			},
		},
	}
	stale := &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{
			Name:      "stage-result",
			Namespace: namespace,
			Annotations: map[string]string{
				publicationRunUIDAnnotation:               "run-uid",
				publicationWorkflowUIDAnnotation:          "workflow-uid",
				publicationClaimResourceVersionAnnotation: "41",
			},
		},
		Immutable:  &immutable,
		BinaryData: map[string][]byte{"result.json": []byte(`{"verdict":"Fail"}`)},
	}
	current := stale.DeepCopy()
	current.Annotations = map[string]string{
		publicationOwnerPodNameAnnotation:         "adapter-new",
		publicationOwnerPodUIDAnnotation:          "new-pod-uid",
		publicationRunUIDAnnotation:               "run-uid",
		publicationRunGenerationAnnotation:        "3",
		publicationRunResourceVersionAnnotation:   "17",
		publicationWorkflowUIDAnnotation:          "workflow-uid",
		publicationClaimResourceVersionAnnotation: "42",
	}
	current.BinaryData["result.json"] = []byte(`{"verdict":"Pass"}`)

	kube := kubernetesfake.NewSimpleClientset(claim, stale)
	runner := &Runner{
		Kubernetes: kube,
		Publication: &PublicationClaim{
			Namespace:          namespace,
			Name:               claim.Name,
			PodName:            "adapter-new",
			PodUID:             "new-pod-uid",
			RunUID:             "run-uid",
			RunGeneration:      3,
			RunResourceVersion: "17",
			WorkflowUID:        "workflow-uid",
			ResourceVersion:    "42",
		},
	}

	if err := runner.createOrVerifyResultConfigMap(t.Context(), current); err != nil {
		t.Fatalf("replace stale result: %v", err)
	}

	replaced, err := kube.CoreV1().ConfigMaps(namespace).
		Get(t.Context(), current.Name, metav1.GetOptions{})
	if err != nil {
		t.Fatal(err)
	}

	if string(replaced.BinaryData["result.json"]) != `{"verdict":"Pass"}` ||
		replaced.Annotations[publicationClaimResourceVersionAnnotation] != "42" {
		t.Fatalf("replacement result = %#v", replaced)
	}
}

func TestPublicationClaimPreservesGenerationProvenance(t *testing.T) {
	t.Parallel()

	namespace := "project-signal"
	run := publicationRun(t, namespace)
	workflow := testWorkflow("run-a1", "workflow-uid")
	workflow.SetNamespace(namespace)
	oldPod := &corev1.Pod{
		ObjectMeta: metav1.ObjectMeta{Name: "adapter-old", Namespace: namespace, UID: "old-pod-uid"},
		Status:     corev1.PodStatus{Phase: corev1.PodFailed},
	}
	newPod := &corev1.Pod{
		ObjectMeta: metav1.ObjectMeta{Name: "adapter-new", Namespace: namespace, UID: "new-pod-uid"},
		Status:     corev1.PodStatus{Phase: corev1.PodRunning},
	}
	kube := kubernetesfake.NewSimpleClientset(oldPod, newPod)
	dynamic := dynamicfake.NewSimpleDynamicClient(runtime.NewScheme(), run, workflow)

	runner := &Runner{Dynamic: dynamic, Kubernetes: kube}
	if err := runner.AcquirePublicationClaim(
		t.Context(),
		namespace,
		"stage-result",
		workflow.GetName(),
		run.GetName(),
		oldPod.Name,
		oldPod.UID,
	); err != nil {
		t.Fatal(err)
	}

	claim, err := kube.CoreV1().ConfigMaps(namespace).Get(
		t.Context(),
		publicationClaimName("stage-result"),
		metav1.GetOptions{},
	)
	if err != nil {
		t.Fatal(err)
	}

	claim.Annotations[publicationRunGenerationAnnotation] = "99"
	if _, err := kube.CoreV1().ConfigMaps(namespace).Update(
		t.Context(),
		claim,
		metav1.UpdateOptions{},
	); err != nil {
		t.Fatal(err)
	}

	retryRunner := &Runner{Dynamic: dynamic, Kubernetes: kube}

	err = retryRunner.AcquirePublicationClaim(
		t.Context(),
		namespace,
		"stage-result",
		workflow.GetName(),
		run.GetName(),
		newPod.Name,
		newPod.UID,
	)
	if err == nil || !strings.Contains(err.Error(), "provenance changed") {
		t.Fatalf("generation provenance error = %v", err)
	}
}

func TestPublicationClaimPreservesFirstRunResourceVersionForSameOwner(t *testing.T) {
	t.Parallel()

	namespace := "project-signal"
	run := publicationRun(t, namespace)
	workflow := testWorkflow("run-a1", "workflow-uid")
	workflow.SetNamespace(namespace)
	pod := &corev1.Pod{
		ObjectMeta: metav1.ObjectMeta{Name: "adapter", Namespace: namespace, UID: "pod-uid"},
		Status:     corev1.PodStatus{Phase: corev1.PodRunning},
	}
	kube := kubernetesfake.NewSimpleClientset(pod)
	dynamic := dynamicfake.NewSimpleDynamicClient(runtime.NewScheme(), run, workflow)

	first := &Runner{Dynamic: dynamic, Kubernetes: kube}
	if err := first.AcquirePublicationClaim(
		t.Context(),
		namespace,
		"stage-result",
		workflow.GetName(),
		run.GetName(),
		pod.Name,
		pod.UID,
	); err != nil {
		t.Fatal(err)
	}

	currentRun, err := dynamic.Resource(certificationRunGVR).Namespace(namespace).
		Get(t.Context(), run.GetName(), metav1.GetOptions{})
	if err != nil {
		t.Fatal(err)
	}

	currentRun.SetResourceVersion("18")

	if _, err := dynamic.Resource(certificationRunGVR).Namespace(namespace).
		Update(t.Context(), currentRun, metav1.UpdateOptions{}); err != nil {
		t.Fatal(err)
	}

	retryRunner := &Runner{Dynamic: dynamic, Kubernetes: kube}
	if err := retryRunner.AcquirePublicationClaim(
		t.Context(),
		namespace,
		"stage-result",
		workflow.GetName(),
		run.GetName(),
		pod.Name,
		pod.UID,
	); err != nil {
		t.Fatal(err)
	}

	if got := retryRunner.publicationAnnotations()[publicationRunResourceVersionAnnotation]; got != "17" {
		t.Fatalf("retry Run resourceVersion = %q, want first claimed version 17", got)
	}
}

func TestPublicationClaimRejectsActiveOwnerTakeover(t *testing.T) {
	t.Parallel()

	namespace := "project-signal"
	run := publicationRun(t, namespace)
	workflow := testWorkflow("run-a1", "workflow-uid")
	workflow.SetNamespace(namespace)
	oldPod := &corev1.Pod{
		ObjectMeta: metav1.ObjectMeta{Name: "adapter-old", Namespace: namespace, UID: "old-pod-uid"},
		Status:     corev1.PodStatus{Phase: corev1.PodRunning},
	}
	newPod := &corev1.Pod{
		ObjectMeta: metav1.ObjectMeta{Name: "adapter-new", Namespace: namespace, UID: "new-pod-uid"},
		Status:     corev1.PodStatus{Phase: corev1.PodRunning},
	}
	kube := kubernetesfake.NewSimpleClientset(oldPod, newPod)
	dynamic := dynamicfake.NewSimpleDynamicClient(runtime.NewScheme(), run, workflow)

	owner := &Runner{Dynamic: dynamic, Kubernetes: kube}
	if err := owner.AcquirePublicationClaim(
		t.Context(),
		namespace,
		"stage-result",
		workflow.GetName(),
		run.GetName(),
		oldPod.Name,
		oldPod.UID,
	); err != nil {
		t.Fatal(err)
	}

	retryRunner := &Runner{Dynamic: dynamic, Kubernetes: kube}

	err := retryRunner.AcquirePublicationClaim(
		t.Context(),
		namespace,
		"stage-result",
		workflow.GetName(),
		run.GetName(),
		newPod.Name,
		newPod.UID,
	)
	if err == nil || !strings.Contains(err.Error(), "owned by active Pod") {
		t.Fatalf("active owner takeover error = %v", err)
	}
}

func TestPublicationClaimFailsClosedWhenOwnerLookupFails(t *testing.T) {
	t.Parallel()

	namespace := "project-signal"
	run := publicationRun(t, namespace)
	workflow := testWorkflow("run-a1", "workflow-uid")
	workflow.SetNamespace(namespace)
	oldPod := &corev1.Pod{
		ObjectMeta: metav1.ObjectMeta{Name: "adapter-old", Namespace: namespace, UID: "old-pod-uid"},
		Status:     corev1.PodStatus{Phase: corev1.PodRunning},
	}
	newPod := &corev1.Pod{
		ObjectMeta: metav1.ObjectMeta{Name: "adapter-new", Namespace: namespace, UID: "new-pod-uid"},
		Status:     corev1.PodStatus{Phase: corev1.PodRunning},
	}
	kube := kubernetesfake.NewSimpleClientset(oldPod, newPod)
	dynamic := dynamicfake.NewSimpleDynamicClient(runtime.NewScheme(), run, workflow)

	owner := &Runner{Dynamic: dynamic, Kubernetes: kube}
	if err := owner.AcquirePublicationClaim(
		t.Context(),
		namespace,
		"stage-result",
		workflow.GetName(),
		run.GetName(),
		oldPod.Name,
		oldPod.UID,
	); err != nil {
		t.Fatal(err)
	}

	kube.PrependReactor(
		"get",
		"pods",
		func(k8stesting.Action) (bool, runtime.Object, error) {
			return true, nil, errors.New("temporary Pod API failure")
		},
	)

	retryRunner := &Runner{Dynamic: dynamic, Kubernetes: kube}

	err := retryRunner.AcquirePublicationClaim(
		t.Context(),
		namespace,
		"stage-result",
		workflow.GetName(),
		run.GetName(),
		newPod.Name,
		newPod.UID,
	)
	if err == nil || !strings.Contains(err.Error(), "temporary Pod API failure") {
		t.Fatalf("owner lookup error = %v", err)
	}
}

func publicationRun(t *testing.T, namespace string) *unstructured.Unstructured {
	t.Helper()

	run := &signalv1.CertificationRun{
		TypeMeta: metav1.TypeMeta{
			APIVersion: signalv1.GroupVersion.String(),
			Kind:       "CertificationRun",
		},
		ObjectMeta: metav1.ObjectMeta{
			Name:            "run",
			Namespace:       namespace,
			UID:             types.UID("run-uid"),
			Generation:      3,
			ResourceVersion: "17",
		},
	}

	object, err := runtime.DefaultUnstructuredConverter.ToUnstructured(run)
	if err != nil {
		t.Fatal(err)
	}

	return &unstructured.Unstructured{Object: object}
}
