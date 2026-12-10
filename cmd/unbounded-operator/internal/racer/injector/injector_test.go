// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package injector

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"reflect"
	"strings"
	"testing"

	jsonpatch "github.com/evanphx/json-patch/v5"
	admissionv1 "k8s.io/api/admission/v1"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"sigs.k8s.io/controller-runtime/pkg/webhook/admission"

	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/racer/workload"
)

const (
	image     = "example.com/racer-object:v1"
	cache     = "test-cache"
	clientDir = "/run/racer/test-cache/client"
)

// obj is a JSON object under construction.
type obj = map[string]any

// anyCache finds every cache, with no node selector, and fails on a Node lookup.
func anyCache(t *testing.T) Lookups {
	return Lookups{
		Cache: func(context.Context, string) (*metav1.LabelSelector, bool, error) { return nil, true, nil },
		Node: func(_ context.Context, n string) (map[string]string, bool, error) {
			t.Errorf("unexpected Node lookup %s", n)
			return nil, false, errors.New("unexpected")
		},
	}
}

// withSelector finds every cache with sel.
func withSelector(t *testing.T, sel *metav1.LabelSelector) Lookups {
	l := anyCache(t)
	l.Cache = func(context.Context, string) (*metav1.LabelSelector, bool, error) { return sel, true, nil }

	return l
}

// sidecarPod is opted into the sidecar and names cache. A nil annotation
// value removes the key.
func sidecarPod(anno map[string]any) obj {
	return podWith(obj{EnabledLabel: EnabledValue}, merge(obj{CacheAnnotation: cache}, anno),
		obj{"containers": []any{obj{"name": "app", "image": "app"}}})
}

// clientPod is opted into the client socket only.
func clientPod(anno map[string]any) obj {
	return podWith(obj{ClientSocketLabel: EnabledValue}, merge(obj{ClientCacheAnnotation: cache}, anno), obj{
		"initContainers": []any{obj{"name": "setup", "image": "app"}},
		"containers":     []any{obj{"name": "app", "image": "app"}, obj{"name": "helper", "image": "app"}},
	})
}

func podWith(labels, annotations, spec obj) obj {
	return obj{
		"apiVersion": "v1",
		"kind":       "Pod",
		"metadata":   obj{"name": "p", "namespace": "ns", "labels": labels, "annotations": annotations},
		"spec":       spec,
	}
}

func merge(base, extra map[string]any) obj {
	for k, v := range extra {
		if v == nil {
			delete(base, k)
		} else {
			base[k] = v
		}
	}

	return base
}

func metadata(p obj) obj { return p["metadata"].(obj) }
func spec(p obj) obj     { return p["spec"].(obj) }

func encode(t *testing.T, v any) []byte {
	t.Helper()

	b, err := json.Marshal(v)
	if err != nil {
		t.Fatal(err)
	}

	return b
}

func request(t *testing.T, op admissionv1.Operation, kind metav1.GroupVersionKind, raw []byte) admission.Request {
	return admission.Request{AdmissionRequest: admissionv1.AdmissionRequest{
		UID:       "uid-1",
		Kind:      kind,
		Resource:  metav1.GroupVersionResource{Version: "v1", Resource: "pods"},
		Operation: op,
		Object:    runtime.RawExtension{Raw: raw},
	}}
}

var podKind = metav1.GroupVersionKind{Version: "v1", Kind: "Pod"}

func handle(t *testing.T, p any, lookups Lookups) admission.Response {
	t.Helper()

	return NewHandler(image, lookups).Handle(context.Background(), request(t, admissionv1.Create, podKind, encode(t, p)))
}

// patched applies the response's patch to p and returns the result as a
// typed pod.
func patched(t *testing.T, p any, resp admission.Response) *corev1.Pod {
	t.Helper()

	if !resp.Allowed {
		t.Fatalf("denied: %+v", resp.Result)
	}

	raw := encode(t, p)

	if len(resp.Patches) != 0 {
		if resp.PatchType == nil || *resp.PatchType != admissionv1.PatchTypeJSONPatch {
			t.Fatalf("patch type %v", resp.PatchType)
		}

		patch, err := jsonpatch.DecodePatch(encode(t, resp.Patches))
		if err != nil {
			t.Fatal(err)
		}

		raw, err = patch.Apply(raw)
		if err != nil {
			t.Fatal(err)
		}
	}

	out := &corev1.Pod{}
	if err := json.Unmarshal(raw, out); err != nil {
		t.Fatal(err)
	}

	return out
}

func run(t *testing.T, p any) *corev1.Pod {
	t.Helper()
	return patched(t, p, handle(t, p, anyCache(t)))
}

func typed(t *testing.T, p any) *corev1.Pod {
	t.Helper()

	out := &corev1.Pod{}
	if err := json.Unmarshal(encode(t, p), out); err != nil {
		t.Fatal(err)
	}

	return out
}

// unchanged checks that p is allowed with no patch.
func unchanged(t *testing.T, p any, lookups Lookups) {
	t.Helper()

	resp := handle(t, p, lookups)
	if !resp.Allowed || len(resp.Patches) != 0 || resp.PatchType != nil {
		t.Fatalf("want allowed without patch, got %+v %v", resp.Result, resp.Patches)
	}
}

func rejected(t *testing.T, resp admission.Response, code int32, want string) {
	t.Helper()

	if resp.Allowed || len(resp.Patches) != 0 {
		t.Fatalf("want rejection, got allowed")
	}

	if resp.Result == nil || resp.Result.Code != code {
		t.Fatalf("want code %d, got %+v", code, resp.Result)
	}

	if !strings.Contains(resp.Result.Message, want) {
		t.Fatalf("message %q lacks %q", resp.Result.Message, want)
	}
}

func denied(t *testing.T, p any, want string) {
	t.Helper()

	resp := handle(t, p, anyCache(t))
	rejected(t, resp, http.StatusForbidden, want)

	if resp.Result.Reason != metav1.StatusReasonForbidden {
		t.Fatalf("reason %q", resp.Result.Reason)
	}
}

func excl() corev1.NodeSelectorRequirement {
	return corev1.NodeSelectorRequirement{Key: workload.ExclusionLabel, Operator: corev1.NodeSelectorOpDoesNotExist}
}

func in(key string, values ...string) corev1.NodeSelectorRequirement {
	return corev1.NodeSelectorRequirement{Key: key, Operator: corev1.NodeSelectorOpIn, Values: values}
}

func required(p *corev1.Pod) *corev1.NodeSelector {
	if p.Spec.Affinity == nil || p.Spec.Affinity.NodeAffinity == nil {
		return nil
	}

	return p.Spec.Affinity.NodeAffinity.RequiredDuringSchedulingIgnoredDuringExecution
}

func terms(p *corev1.Pod) []corev1.NodeSelectorTerm {
	if r := required(p); r != nil {
		return r.NodeSelectorTerms
	}

	return nil
}

func onlyExclusion() []corev1.NodeSelectorTerm {
	return []corev1.NodeSelectorTerm{{MatchExpressions: []corev1.NodeSelectorRequirement{excl()}}}
}

func equal(t *testing.T, got, want any) {
	t.Helper()

	if !reflect.DeepEqual(got, want) {
		t.Fatalf("got %+v\nwant %+v", got, want)
	}
}

func TestSidecarSuccess(t *testing.T) {
	for _, tc := range []struct {
		anno  obj
		args  []string
		cache string
	}{
		{obj{}, []string{"sidecar", "--cache=test-cache"}, cache},
		{obj{CacheAnnotation: "shared"}, []string{"sidecar", "--cache=shared"}, "shared"},
		{
			obj{CacheAnnotation: "my.cache", APIAnnotation: "s3", ListenAnnotation: "127.0.0.1:9000"},
			[]string{"sidecar", "--cache=my.cache", "--api=s3", "--listen=127.0.0.1:9000"},
			"my.cache",
		},
		{
			obj{APIAnnotation: "azure", ListenAnnotation: "[::1]:8081"},
			[]string{"sidecar", "--cache=test-cache", "--api=azure", "--listen=[::1]:8081"},
			cache,
		},
	} {
		out := run(t, sidecarPod(tc.anno))
		if len(out.Spec.InitContainers) != 1 {
			t.Fatalf("init containers %+v", out.Spec.InitContainers)
		}

		dir := "/run/racer/" + tc.cache + "/client"
		c := out.Spec.InitContainers[0]
		always := corev1.ContainerRestartPolicyAlways
		uid, yes, no := SidecarUID, true, false
		equal(t, c, corev1.Container{
			Name:          ContainerName,
			Image:         image,
			Args:          tc.args,
			RestartPolicy: &always,
			VolumeMounts:  []corev1.VolumeMount{{Name: VolumeName, MountPath: dir, ReadOnly: true}},
			SecurityContext: &corev1.SecurityContext{
				RunAsUser: &uid, RunAsGroup: &uid, RunAsNonRoot: &yes,
				AllowPrivilegeEscalation: &no, ReadOnlyRootFilesystem: &yes,
				Capabilities:   &corev1.Capabilities{Drop: []corev1.Capability{"ALL"}},
				SeccompProfile: &corev1.SeccompProfile{Type: corev1.SeccompProfileTypeRuntimeDefault},
			},
		})
		equal(t, out.Spec.Volumes, []corev1.Volume{hostPathVolume(VolumeName, dir)})
		equal(t, out.Spec.NodeSelector, map[string]string{osLabel: "linux"})
		equal(t, terms(out), onlyExclusion())
		equal(t, out.Annotations[InjectedAnnotation], image)
		equal(t, out.Spec.Containers, typed(t, sidecarPod(obj{})).Spec.Containers)
	}
}

func TestSidecarDenials(t *testing.T) {
	removedNS := "racer.unbounded-cloud.io/object-namespace"
	removedBuckets := "racer.unbounded-cloud.io/object-buckets"

	for _, tc := range []struct {
		anno obj
		want string
	}{
		{obj{removedNS: "store"}, removedNS},
		{obj{removedNS: ""}, removedNS},
		{obj{removedBuckets: "one"}, removedBuckets},
		{obj{APIAnnotation: "gcs"}, APIAnnotation},
		{obj{APIAnnotation: ""}, APIAnnotation},
		{obj{ListenAnnotation: "0.0.0.0:8080"}, ListenAnnotation},
		{obj{ListenAnnotation: "localhost:8080"}, ListenAnnotation},
		{obj{ListenAnnotation: "127.0.0.1"}, ListenAnnotation},
		{obj{ListenAnnotation: "127.0.0.1:70000"}, ListenAnnotation},
		{obj{CacheAnnotation: "../x"}, CacheAnnotation},
		{obj{CacheAnnotation: "a/b"}, CacheAnnotation},
		{obj{CacheAnnotation: "Abc"}, CacheAnnotation},
		{obj{CacheAnnotation: ""}, CacheAnnotation},
		{obj{CacheAnnotation: "a$b"}, CacheAnnotation},
		{obj{CacheAnnotation: nil}, CacheAnnotation},
		{obj{CacheAnnotation: nil, APIAnnotation: "s3"}, CacheAnnotation},
	} {
		denied(t, sidecarPod(tc.anno), tc.want)
	}

	p := sidecarPod(obj{})
	spec(p)["volumes"] = []any{obj{"name": VolumeName, "emptyDir": obj{}}}
	denied(t, p, VolumeName)

	p = sidecarPod(obj{})
	spec(p)["nodeSelector"] = obj{osLabel: "windows"}
	denied(t, p, osLabel)
}

func TestPodOS(t *testing.T) {
	for _, tc := range []struct {
		os       obj
		selector string
		want     string
	}{
		{nil, "", ""},
		{obj{"name": "linux"}, "", ""},
		{obj{"name": "windows"}, "", "spec.os.name"},
		{obj{"name": "plan9"}, "", "spec.os.name"},
		{obj{}, "", "spec.os.name"},
		{obj{"name": "linux"}, "windows", osLabel},
		{obj{"name": "windows"}, "linux", "spec.os.name"},
	} {
		p := sidecarPod(obj{})
		if tc.os != nil {
			spec(p)["os"] = tc.os
		}

		if tc.selector != "" {
			spec(p)["nodeSelector"] = obj{osLabel: tc.selector}
		}

		if tc.want == "" {
			equal(t, run(t, p).Spec.InitContainers[0].Name, ContainerName)
		} else {
			denied(t, p, tc.want)
		}
	}
}

func TestHostNetwork(t *testing.T) {
	p := sidecarPod(obj{})
	spec(p)["hostNetwork"] = false
	equal(t, run(t, p).Spec.InitContainers[0].Name, ContainerName)

	spec(p)["hostNetwork"] = true
	denied(t, p, "spec.hostNetwork")

	// Skipped pods are not checked.
	metadata(p)["labels"] = obj{}
	unchanged(t, p, anyCache(t))

	p = sidecarPod(obj{})
	spec(p)["hostNetwork"] = true
	spec(p)["containers"] = append(spec(p)["containers"].([]any), obj{"name": ContainerName})
	unchanged(t, p, anyCache(t))
}

// kubeletExpand applies kubelet's $(VAR) expansion rules for container args.
func kubeletExpand(input string, env map[string]string) string {
	var out strings.Builder

	for i := 0; i < len(input); {
		if input[i] != '$' || i+1 >= len(input) {
			out.WriteByte(input[i])
			i++

			continue
		}

		switch input[i+1] {
		case '$':
			out.WriteByte('$')

			i += 2
		case '(':
			end := strings.IndexByte(input[i+2:], ')')
			if end < 0 {
				out.WriteString("$(")

				i += 2

				continue
			}

			name := input[i+2 : i+2+end]
			if v, ok := env[name]; ok {
				out.WriteString(v)
			} else {
				out.WriteString("$(" + name + ")")
			}

			i += 3 + end
		default:
			out.WriteByte('$')

			i++
		}
	}

	return out.String()
}

func TestKubeletExpandRules(t *testing.T) {
	env := map[string]string{"HOST": "10.0.0.1"}
	for in, want := range map[string]string{
		"a$(HOST)b": "a10.0.0.1b",
		"$(NOPE)":   "$(NOPE)",
		"$$(HOST)":  "$(HOST)",
		"$$$$":      "$$",
		"a$b$":      "a$b$",
		"$(open":    "$(open",
	} {
		equal(t, kubeletExpand(in, env), want)
	}
}

func TestArgsSurviveKubeletExpansion(t *testing.T) {
	env := map[string]string{"KUBERNETES_SERVICE_HOST": "10.0.0.1", "X": "y"}

	for _, anno := range []obj{{}, {CacheAnnotation: "a-b.c0", APIAnnotation: "azure", ListenAnnotation: "[::1]:8081"}} {
		for _, arg := range run(t, sidecarPod(anno)).Spec.InitContainers[0].Args {
			equal(t, kubeletExpand(arg, env), arg)
		}
	}
}

func TestResources(t *testing.T) {
	for _, tc := range []struct {
		anno obj
		want string
	}{
		{obj{CPURequestAnnotation: "100m"}, `{"requests":{"cpu":"100m"}}`},
		{obj{CPULimitAnnotation: "1"}, `{"limits":{"cpu":"1"}}`},
		{obj{MemoryRequestAnnotation: "64Mi"}, `{"requests":{"memory":"64Mi"}}`},
		{obj{MemoryLimitAnnotation: " 1Gi "}, `{"limits":{"memory":"1Gi"}}`},
		{
			obj{CPURequestAnnotation: "100m", CPULimitAnnotation: "100m", MemoryRequestAnnotation: "64Mi", MemoryLimitAnnotation: "1Gi"},
			`{"limits":{"cpu":"100m","memory":"1Gi"},"requests":{"cpu":"100m","memory":"64Mi"}}`,
		},
		{obj{CPURequestAnnotation: "1000m", CPULimitAnnotation: "1"}, `{"limits":{"cpu":"1"},"requests":{"cpu":"1"}}`},
	} {
		equal(t, string(encode(t, run(t, sidecarPod(tc.anno)).Spec.InitContainers[0].Resources)), tc.want)
	}

	for _, tc := range []struct {
		anno obj
		want string
	}{
		{obj{CPURequestAnnotation: "lots"}, CPURequestAnnotation},
		{obj{MemoryLimitAnnotation: "0"}, MemoryLimitAnnotation},
		{obj{CPULimitAnnotation: "-1"}, CPULimitAnnotation},
		{obj{MemoryRequestAnnotation: ""}, MemoryRequestAnnotation},
		{obj{CPURequestAnnotation: "2", CPULimitAnnotation: "1"}, CPURequestAnnotation},
		{obj{MemoryRequestAnnotation: "2Gi", MemoryLimitAnnotation: "1Gi"}, MemoryRequestAnnotation},
		{obj{MemoryRequestAnnotation: "1Gi", MemoryLimitAnnotation: "1G"}, MemoryRequestAnnotation},
	} {
		denied(t, sidecarPod(tc.anno), tc.want)
	}
}

func TestPlacementAndOrdering(t *testing.T) {
	p := sidecarPod(obj{})
	exists := obj{"key": "a", "operator": "Exists"}
	field := obj{"key": "metadata.name", "operator": "In", "values": []any{"n"}}
	exclusion := obj{"key": workload.ExclusionLabel, "operator": "DoesNotExist"}
	pref := []any{obj{"weight": 1, "preference": obj{"matchExpressions": []any{obj{"key": "x", "operator": "Exists"}}}}}
	anti := obj{"preferredDuringSchedulingIgnoredDuringExecution": []any{obj{"weight": 2, "podAffinityTerm": obj{"topologyKey": "t"}}}}
	spec(p)["initContainers"] = []any{obj{"name": "first"}, obj{"name": "second"}}
	spec(p)["nodeSelector"] = obj{"zone": "a", osLabel: "linux"}
	spec(p)["volumes"] = []any{obj{"name": "data", "emptyDir": obj{}}}
	spec(p)["affinity"] = obj{
		"nodeAffinity": obj{
			"requiredDuringSchedulingIgnoredDuringExecution": obj{"nodeSelectorTerms": []any{
				obj{"matchExpressions": []any{exists}},
				obj{"matchFields": []any{field}},
				obj{"matchExpressions": []any{exclusion}},
			}},
			"preferredDuringSchedulingIgnoredDuringExecution": pref,
		},
		"podAntiAffinity": anti,
	}
	before := typed(t, p)

	out := run(t, p)

	var names []string
	for _, c := range out.Spec.InitContainers {
		names = append(names, c.Name)
	}

	equal(t, names, []string{ContainerName, "first", "second"})
	equal(t, out.Spec.NodeSelector, map[string]string{"zone": "a", osLabel: "linux"})
	equal(t, []string{out.Spec.Volumes[0].Name, out.Spec.Volumes[1].Name}, []string{"data", VolumeName})
	equal(t, terms(out), []corev1.NodeSelectorTerm{
		{MatchExpressions: []corev1.NodeSelectorRequirement{{Key: "a", Operator: corev1.NodeSelectorOpExists}, excl()}},
		{
			MatchFields:      []corev1.NodeSelectorRequirement{{Key: "metadata.name", Operator: corev1.NodeSelectorOpIn, Values: []string{"n"}}},
			MatchExpressions: []corev1.NodeSelectorRequirement{excl()},
		},
		{MatchExpressions: []corev1.NodeSelectorRequirement{excl()}},
	})
	equal(t, out.Spec.Affinity.NodeAffinity.PreferredDuringSchedulingIgnoredDuringExecution, before.Spec.Affinity.NodeAffinity.PreferredDuringSchedulingIgnoredDuringExecution)
	equal(t, out.Spec.Affinity.PodAntiAffinity, before.Spec.Affinity.PodAntiAffinity)
}

func TestExclusionAffinity(t *testing.T) {
	field := obj{"key": "metadata.name", "operator": "In", "values": []any{"n1"}}
	user := func(k string) obj { return obj{"key": k, "operator": "In", "values": []any{"a"}} }
	userReq := func(k string) corev1.NodeSelectorRequirement { return in(k, "a") }
	req := func(sel obj) obj {
		return obj{"nodeAffinity": obj{"requiredDuringSchedulingIgnoredDuringExecution": sel}}
	}
	withValues := corev1.NodeSelectorRequirement{Key: workload.ExclusionLabel, Operator: corev1.NodeSelectorOpDoesNotExist, Values: []string{"x"}}

	for _, tc := range []struct {
		affinity obj
		want     *corev1.NodeSelector
	}{
		{nil, &corev1.NodeSelector{NodeSelectorTerms: onlyExclusion()}},
		{obj{"nodeAffinity": obj{}}, &corev1.NodeSelector{NodeSelectorTerms: onlyExclusion()}},
		{obj{"nodeAffinity": nil}, &corev1.NodeSelector{NodeSelectorTerms: onlyExclusion()}},
		{req(obj{}), &corev1.NodeSelector{}},
		{req(obj{"nodeSelectorTerms": []any{}}), &corev1.NodeSelector{NodeSelectorTerms: []corev1.NodeSelectorTerm{}}},
		{req(obj{"nodeSelectorTerms": []any{obj{}}}), &corev1.NodeSelector{NodeSelectorTerms: []corev1.NodeSelectorTerm{{}}}},
		{
			req(obj{"nodeSelectorTerms": []any{obj{}, obj{"matchExpressions": []any{user("zone")}}}}),
			&corev1.NodeSelector{NodeSelectorTerms: []corev1.NodeSelectorTerm{{}, {MatchExpressions: []corev1.NodeSelectorRequirement{userReq("zone"), excl()}}}},
		},
		{
			req(obj{"nodeSelectorTerms": []any{obj{"matchFields": []any{field}}}}),
			&corev1.NodeSelector{NodeSelectorTerms: []corev1.NodeSelectorTerm{{
				MatchFields:      []corev1.NodeSelectorRequirement{in("metadata.name", "n1")},
				MatchExpressions: []corev1.NodeSelectorRequirement{excl()},
			}}},
		},
		{
			req(obj{"nodeSelectorTerms": []any{
				obj{"matchExpressions": []any{user("zone")}},
				obj{"matchExpressions": []any{user("rack"), obj{"key": workload.ExclusionLabel, "operator": "DoesNotExist"}}},
			}}),
			&corev1.NodeSelector{NodeSelectorTerms: []corev1.NodeSelectorTerm{
				{MatchExpressions: []corev1.NodeSelectorRequirement{userReq("zone"), excl()}},
				{MatchExpressions: []corev1.NodeSelectorRequirement{userReq("rack"), excl()}},
			}},
		},
		{
			// An exclusion with values is not the same requirement.
			req(obj{"nodeSelectorTerms": []any{obj{"matchExpressions": []any{
				obj{"key": workload.ExclusionLabel, "operator": "DoesNotExist", "values": []any{"x"}},
			}}}}),
			&corev1.NodeSelector{NodeSelectorTerms: []corev1.NodeSelectorTerm{{MatchExpressions: []corev1.NodeSelectorRequirement{withValues, excl()}}}},
		},
	} {
		p := sidecarPod(obj{})
		if tc.affinity != nil {
			spec(p)["affinity"] = tc.affinity
		}

		equal(t, required(run(t, p)), tc.want)
	}
}

func TestNoopCases(t *testing.T) {
	for _, modify := range []func(obj){
		func(p obj) { metadata(p)["labels"] = nil },
		func(p obj) { delete(metadata(p), "labels") },
		func(p obj) { metadata(p)["labels"].(obj)[EnabledLabel] = "disabled" },
		func(p obj) { spec(p)["initContainers"] = []any{obj{"name": ContainerName}} },
		func(p obj) {
			spec(p)["containers"] = append(spec(p)["containers"].([]any), obj{"name": ContainerName})
		},
		func(p obj) { metadata(p)["labels"], metadata(p)["annotations"] = nil, nil },
		func(p obj) {
			metadata(p)["annotations"] = nil
			spec(p)["initContainers"] = []any{obj{"name": ContainerName}}
		},
	} {
		p := sidecarPod(obj{})
		modify(p)
		unchanged(t, p, anyCache(t))
	}
}

func TestIdempotent(t *testing.T) {
	once := run(t, sidecarPod(obj{APIAnnotation: "s3"}))
	unchanged(t, once, anyCache(t))
}

func TestMissingContainersAndMaps(t *testing.T) {
	p := obj{"metadata": obj{"labels": obj{EnabledLabel: EnabledValue}, "annotations": obj{CacheAnnotation: cache}}, "spec": obj{}}
	out := run(t, p)
	equal(t, out.Spec.InitContainers[0].Name, ContainerName)
	equal(t, out.Spec.Volumes[0].Name, VolumeName)

	p = obj{
		"metadata": obj{"labels": obj{EnabledLabel: EnabledValue}, "annotations": obj{CacheAnnotation: cache}},
		"spec":     obj{"initContainers": nil, "volumes": nil, "nodeSelector": nil, "affinity": nil},
	}
	out = run(t, p)
	equal(t, len(out.Spec.Volumes), 1)
	equal(t, out.Spec.NodeSelector, map[string]string{osLabel: "linux"})

	// Annotation keys with "/" and "~" are escaped in the patch path.
	p = sidecarPod(obj{"other": "x", "a/b~c": "y"})
	out = run(t, p)
	equal(t, out.Annotations["other"], "x")
	equal(t, out.Annotations["a/b~c"], "y")
	equal(t, out.Annotations[InjectedAnnotation], image)

	// No annotations and no spec: the patch creates both.
	p = obj{"metadata": obj{"labels": obj{EnabledLabel: EnabledValue, "a/b~c": "x"}}}
	denied(t, p, CacheAnnotation)

	p = obj{"metadata": obj{"labels": obj{EnabledLabel: EnabledValue}, "annotations": obj{CacheAnnotation: cache, "a/b~c": "x"}}}
	out = run(t, p)
	equal(t, out.Annotations["a/b~c"], "x")
	equal(t, out.Spec.Volumes[0].Name, VolumeName)
}

func TestListenRules(t *testing.T) {
	for _, ok := range []string{
		"127.0.0.1:1", "127.0.0.1:65535", "127.1.2.3:80", "[::1]:80", "[127.0.0.1]:80",
		"[::ffff:127.0.0.1]:80", "127.0.0.1:0080",
	} {
		if !validListen(ok) {
			t.Errorf("%s rejected", ok)
		}
	}

	for _, bad := range []string{
		"127.0.0.1:0", "127.0.0.1:", "127.0.0.1:65536", "127.0.0.1:+80", "::1:80", "[::1]80",
		"[::1%lo]:80", "[::1]:80:1", "10.0.0.1:80", "[::]:80", "127.0.0.01:80", ":80",
		"127.0.0.1:99999999999999999999", "[[::1]]:80",
	} {
		if validListen(bad) {
			t.Errorf("%s accepted", bad)
		}
	}
}

func TestCacheRules(t *testing.T) {
	long := strings.Repeat("a", 63)
	for name, want := range map[string]bool{
		"a":        true,
		"a-b.c0":   true,
		long:       true,
		long + "x": false,
		"-a":       false,
		"a-":       false,
		"a..b":     false,
		// Fits the label limit but not the socket path limit.
		long + "." + strings.Repeat("b", 30): false,
	} {
		equal(t, validCache(name), want)
	}
}

func TestBlankImageDeniesPodCreate(t *testing.T) {
	for _, blank := range []string{"", "  "} {
		h := NewHandler(blank, anyCache(t))
		resp := h.Handle(context.Background(), request(t, admissionv1.Create, podKind, encode(t, sidecarPod(obj{}))))
		rejected(t, resp, http.StatusForbidden, "image")
	}
}

func TestSkippedRequests(t *testing.T) {
	raw := encode(t, sidecarPod(obj{}))
	h := NewHandler(image, anyCache(t))

	for _, op := range []admissionv1.Operation{admissionv1.Update, admissionv1.Delete, admissionv1.Connect} {
		resp := h.Handle(context.Background(), request(t, op, podKind, raw))
		if !resp.Allowed || len(resp.Patches) != 0 {
			t.Fatalf("%s: %+v", op, resp)
		}
	}

	for _, kind := range []metav1.GroupVersionKind{
		{Group: "apps", Version: "v1", Kind: "Deployment"},
		{Version: "v2", Kind: "Pod"},
		{Group: "x", Version: "v1", Kind: "Pod"},
	} {
		resp := h.Handle(context.Background(), request(t, admissionv1.Create, kind, raw))
		if !resp.Allowed || len(resp.Patches) != 0 {
			t.Fatalf("%v: %+v", kind, resp)
		}
	}
}

func TestDryRunMatchesNormal(t *testing.T) {
	h := NewHandler(image, anyCache(t))
	r := request(t, admissionv1.Create, podKind, encode(t, sidecarPod(obj{})))
	normal := patched(t, sidecarPod(obj{}), h.Handle(context.Background(), r))
	dry := true
	r.DryRun = &dry
	equal(t, patched(t, sidecarPod(obj{}), h.Handle(context.Background(), r)), normal)
}

func TestBadPodObjectIs400(t *testing.T) {
	var cases [][]byte

	for _, raw := range []string{"null", `"x"`, "[]", ""} {
		cases = append(cases, []byte(raw))
	}

	for _, modify := range []func(obj){
		func(p obj) { metadata(p)["labels"] = []any{} },
		func(p obj) { metadata(p)["annotations"].(obj)[CacheAnnotation] = 1 },
		func(p obj) { spec(p)["hostNetwork"] = "true" },
		func(p obj) { spec(p)["containers"] = obj{} },
		func(p obj) {
			spec(p)["affinity"] = obj{"nodeAffinity": obj{"requiredDuringSchedulingIgnoredDuringExecution": obj{"nodeSelectorTerms": []any{1}}}}
		},
	} {
		p := sidecarPod(obj{})
		modify(p)
		cases = append(cases, encode(t, p))
	}

	for _, field := range []string{"volumeMounts", "env"} {
		p := clientPod(obj{})
		spec(p)["containers"].([]any)[0].(obj)[field] = "x"
		cases = append(cases, encode(t, p))
	}

	h := NewHandler(image, anyCache(t))
	for _, raw := range cases {
		resp := h.Handle(context.Background(), request(t, admissionv1.Create, podKind, raw))
		rejected(t, resp, http.StatusBadRequest, "")
	}
}

func socketMounted(c corev1.Container, volume string) bool {
	mounted, env := false, false

	for _, m := range c.VolumeMounts {
		mounted = mounted || reflect.DeepEqual(m, corev1.VolumeMount{Name: volume, MountPath: clientDir, ReadOnly: true})
	}

	for _, e := range c.Env {
		env = env || reflect.DeepEqual(e, corev1.EnvVar{Name: SocketEnv, Value: clientDir + "/socket"})
	}

	return mounted && env
}

func TestClientSocketAllContainers(t *testing.T) {
	p := clientPod(obj{})
	out := run(t, p)

	for _, c := range out.Spec.Containers {
		if !socketMounted(c, ClientVolumeName) {
			t.Fatalf("%+v", c)
		}
	}

	if len(out.Spec.InitContainers) != 1 || !socketMounted(out.Spec.InitContainers[0], ClientVolumeName) {
		t.Fatalf("init containers %+v", out.Spec.InitContainers)
	}

	equal(t, out.Spec.Volumes, []corev1.Volume{hostPathVolume(ClientVolumeName, clientDir)})
	equal(t, out.Spec.NodeSelector[osLabel], "linux")
	equal(t, terms(out), onlyExclusion())
	equal(t, out.Annotations[ClientSocketInjectedAnnotation], cache)

	if _, ok := out.Annotations[InjectedAnnotation]; ok {
		t.Fatal("sidecar annotation set")
	}

	// A second admission pass changes nothing.
	unchanged(t, out, anyCache(t))
}

func TestClientSocketSelectedContainers(t *testing.T) {
	out := run(t, clientPod(obj{ClientContainersAnnotation: " helper "}))
	equal(t, socketMounted(out.Spec.Containers[0], ClientVolumeName), false)
	equal(t, socketMounted(out.Spec.Containers[1], ClientVolumeName), true)

	out = run(t, clientPod(obj{ClientContainersAnnotation: "setup, helper"}))
	equal(t, socketMounted(out.Spec.InitContainers[0], ClientVolumeName), true)
	equal(t, socketMounted(out.Spec.Containers[0], ClientVolumeName), false)
	equal(t, socketMounted(out.Spec.Containers[1], ClientVolumeName), true)
}

func TestClientSocketNativeSidecarInitContainer(t *testing.T) {
	p := clientPod(obj{})
	spec(p)["initContainers"] = []any{
		obj{"name": "setup", "image": "app"},
		obj{"name": "agent", "image": "app", "restartPolicy": "Always"},
	}

	for _, c := range run(t, p).Spec.InitContainers {
		if !socketMounted(c, ClientVolumeName) || c.Image != "app" {
			t.Fatalf("%+v", c)
		}
	}
}

// bothPod opts into both paths. The client socket names client.
func bothPod(client string) obj {
	p := sidecarPod(obj{ClientCacheAnnotation: client})
	metadata(p)["labels"].(obj)[ClientSocketLabel] = EnabledValue

	return p
}

func TestClientSocketSkipsObjectSidecarAndSharesItsVolume(t *testing.T) {
	out := run(t, bothPod(cache))
	sidecar := out.Spec.InitContainers[0]
	equal(t, sidecar.Name, ContainerName)

	for _, e := range sidecar.Env {
		if e.Name == SocketEnv {
			t.Fatalf("sidecar got %s", SocketEnv)
		}
	}

	equal(t, len(out.Spec.Volumes), 1)
	equal(t, out.Spec.Volumes[0].Name, VolumeName)
	equal(t, socketMounted(out.Spec.Containers[0], VolumeName), true)

	// Distinct caches get distinct volumes.
	out = run(t, bothPod("other"))
	equal(t, len(out.Spec.Volumes), 2)
	equal(t, out.Spec.Volumes[1].Name, ClientVolumeName)
	equal(t, out.Spec.Volumes[1].HostPath.Path, "/run/racer/other/client")
}

func TestClientSocketHostNetworkAllowed(t *testing.T) {
	p := clientPod(obj{})
	spec(p)["hostNetwork"] = true
	run(t, p)
}

func TestClientSocketNoop(t *testing.T) {
	unlabeled := clientPod(obj{})
	delete(metadata(unlabeled), "labels")
	delete(metadata(unlabeled), "annotations")

	disabled := clientPod(obj{})
	metadata(disabled)["labels"].(obj)[ClientSocketLabel] = "disabled"

	injected := clientPod(obj{})
	metadata(injected)["annotations"] = obj{ClientSocketInjectedAnnotation: cache}

	for _, p := range []obj{unlabeled, disabled, injected} {
		unchanged(t, p, anyCache(t))
	}
}

func TestClientSocketDenials(t *testing.T) {
	with := func(anno obj, modify func(obj)) obj {
		p := clientPod(anno)
		if modify != nil {
			modify(p)
		}

		return p
	}
	container := func(p obj, i int) obj { return spec(p)["containers"].([]any)[i].(obj) }

	for _, tc := range []struct {
		pod  obj
		want string
	}{
		{with(obj{ClientCacheAnnotation: nil}, nil), ClientCacheAnnotation},
		{with(obj{ClientCacheAnnotation: "../x"}, nil), ClientCacheAnnotation},
		{with(obj{ClientContainersAnnotation: "nope"}, nil), ClientContainersAnnotation},
		{with(obj{ClientContainersAnnotation: "setup,setup"}, nil), ClientContainersAnnotation},
		{with(obj{ClientContainersAnnotation: ContainerName}, func(p obj) {
			spec(p)["initContainers"] = []any{obj{"name": ContainerName, "image": "x"}}
		}), ClientContainersAnnotation},
		{with(obj{}, func(p obj) {
			spec(p)["initContainers"].([]any)[0].(obj)["env"] = []any{obj{"name": SocketEnv, "value": "x"}}
		}), SocketEnv},
		{with(obj{ClientContainersAnnotation: "app,app"}, nil), ClientContainersAnnotation},
		{with(obj{ClientContainersAnnotation: ""}, nil), ClientContainersAnnotation},
		{with(obj{}, func(p obj) { spec(p)["volumes"] = []any{obj{"name": ClientVolumeName, "emptyDir": obj{}}} }), ClientVolumeName},
		{with(obj{}, func(p obj) {
			container(p, 0)["volumeMounts"] = []any{obj{"name": "x", "mountPath": clientDir}}
		}), "already mounts"},
		{with(obj{}, func(p obj) { container(p, 1)["env"] = []any{obj{"name": SocketEnv, "value": "x"}} }), SocketEnv},
		{with(obj{}, func(p obj) { spec(p)["os"] = obj{"name": "windows"} }), "spec.os.name"},
		{with(obj{}, func(p obj) { spec(p)["nodeSelector"] = obj{osLabel: "windows"} }), osLabel},
	} {
		denied(t, tc.pod, tc.want)
	}
}

func TestUnknownCacheIsDenied(t *testing.T) {
	l := anyCache(t)
	l.Cache = func(context.Context, string) (*metav1.LabelSelector, bool, error) { return nil, false, nil }

	for _, p := range []obj{sidecarPod(obj{}), clientPod(obj{})} {
		resp := handle(t, p, l)
		rejected(t, resp, http.StatusForbidden, "does not exist")
		rejected(t, resp, http.StatusForbidden, cache)
	}
}

func TestLookupFailureIsRetryableDenial(t *testing.T) {
	l := anyCache(t)
	l.Cache = func(context.Context, string) (*metav1.LabelSelector, bool, error) {
		return nil, false, errors.New("boom")
	}

	for _, p := range []obj{sidecarPod(obj{}), clientPod(obj{})} {
		resp := handle(t, p, l)
		rejected(t, resp, http.StatusServiceUnavailable, "retry")
		equal(t, resp.Result.Reason, metav1.StatusReasonServiceUnavailable)
	}
}

func failingLookups(t *testing.T) Lookups {
	return Lookups{
		Cache: func(_ context.Context, n string) (*metav1.LabelSelector, bool, error) {
			t.Errorf("unexpected ClusterCache lookup %s", n)
			return nil, false, errors.New("unexpected")
		},
		Node: anyCache(t).Node,
	}
}

func TestLookupIsSkippedWhenNotNeeded(t *testing.T) {
	// Not opted in, or already injected: no lookup, so an outage cannot block.
	plain := sidecarPod(obj{})
	metadata(plain)["labels"] = obj{}
	done := clientPod(obj{ClientSocketInjectedAnnotation: cache})
	both := bothPod("other")
	metadata(both)["annotations"].(obj)[ClientSocketInjectedAnnotation] = "true"
	spec(both)["containers"] = append(spec(both)["containers"].([]any), obj{"name": ContainerName, "image": "x"})

	for _, p := range []obj{plain, done, both} {
		unchanged(t, p, failingLookups(t))
	}
}

func TestNoSelectorKeepsAffinity(t *testing.T) {
	for _, sel := range []*metav1.LabelSelector{nil, {}, {MatchLabels: map[string]string{}, MatchExpressions: []metav1.LabelSelectorRequirement{}}} {
		out := patched(t, clientPod(obj{}), handle(t, clientPod(obj{}), withSelector(t, sel)))
		equal(t, terms(out), onlyExclusion())
	}
}

func TestSelectorMatchLabelsAndExpressions(t *testing.T) {
	sel := &metav1.LabelSelector{
		MatchLabels: map[string]string{"pool": "gpu", "a.example/zone": "z1"},
		MatchExpressions: []metav1.LabelSelectorRequirement{
			{Key: "tier", Operator: metav1.LabelSelectorOpNotIn, Values: []string{"spot", "low"}},
			{Key: "rdma", Operator: metav1.LabelSelectorOpExists},
			{Key: "drain", Operator: metav1.LabelSelectorOpDoesNotExist, Values: []string{}},
			{Key: "rack", Operator: metav1.LabelSelectorOpIn, Values: []string{"r1"}},
		},
	}
	want := []corev1.NodeSelectorTerm{{MatchExpressions: []corev1.NodeSelectorRequirement{
		excl(),
		in("a.example/zone", "z1"),
		in("pool", "gpu"),
		{Key: "tier", Operator: corev1.NodeSelectorOpNotIn, Values: []string{"spot", "low"}},
		{Key: "rdma", Operator: corev1.NodeSelectorOpExists},
		{Key: "drain", Operator: corev1.NodeSelectorOpDoesNotExist},
		in("rack", "r1"),
	}}}

	// Client socket and object sidecar paths both apply the selector.
	for _, p := range []obj{clientPod(obj{}), sidecarPod(obj{})} {
		out := patched(t, p, handle(t, p, withSelector(t, sel)))
		equal(t, terms(out), want)
		equal(t, out.Spec.NodeSelector[osLabel], "linux")
	}
}

func TestSelectorIsAndedIntoEveryTerm(t *testing.T) {
	user := func(k string) obj { return obj{"key": k, "operator": "In", "values": []any{"a"}} }
	gpu := obj{"key": "pool", "operator": "In", "values": []any{"gpu"}}
	p := clientPod(obj{})
	spec(p)["affinity"] = obj{"nodeAffinity": obj{"requiredDuringSchedulingIgnoredDuringExecution": obj{"nodeSelectorTerms": []any{
		obj{"matchExpressions": []any{user("zone")}},
		obj{"matchFields": []any{obj{"key": "metadata.name", "operator": "In", "values": []any{"n1"}}}},
		obj{},
		obj{"matchExpressions": []any{user("rack"), gpu}},
	}}}}
	out := patched(t, p, handle(t, p, withSelector(t, &metav1.LabelSelector{MatchLabels: map[string]string{"pool": "gpu"}})))
	equal(t, terms(out), []corev1.NodeSelectorTerm{
		{MatchExpressions: []corev1.NodeSelectorRequirement{in("zone", "a"), excl(), in("pool", "gpu")}},
		{MatchFields: []corev1.NodeSelectorRequirement{in("metadata.name", "n1")}, MatchExpressions: []corev1.NodeSelectorRequirement{excl(), in("pool", "gpu")}},
		{},
		{MatchExpressions: []corev1.NodeSelectorRequirement{in("rack", "a"), in("pool", "gpu"), excl()}},
	})
}

func TestSelectorIsIdempotentAndSharedByBothOptIns(t *testing.T) {
	sel := &metav1.LabelSelector{MatchLabels: map[string]string{"pool": "gpu"}}
	p := bothPod(cache)
	out := patched(t, p, handle(t, p, withSelector(t, sel)))
	equal(t, terms(out), []corev1.NodeSelectorTerm{{MatchExpressions: []corev1.NodeSelectorRequirement{excl(), in("pool", "gpu")}}})
	unchanged(t, out, withSelector(t, sel))
}

func TestDifferentCachesAreLookedUpSeparately(t *testing.T) {
	p := bothPod("other")
	l := anyCache(t)

	var seen []string

	l.Cache = func(_ context.Context, name string) (*metav1.LabelSelector, bool, error) {
		seen = append(seen, name)
		if name == cache {
			return &metav1.LabelSelector{MatchLabels: map[string]string{"a": "1"}}, true, nil
		}

		return &metav1.LabelSelector{MatchLabels: map[string]string{"b": "2"}}, true, nil
	}
	out := patched(t, p, handle(t, p, l))
	equal(t, seen, []string{cache, "other"})
	equal(t, terms(out), []corev1.NodeSelectorTerm{{MatchExpressions: []corev1.NodeSelectorRequirement{excl(), in("a", "1"), in("b", "2")}}})

	l.Cache = func(_ context.Context, name string) (*metav1.LabelSelector, bool, error) {
		return nil, name == cache, nil
	}
	rejected(t, handle(t, p, l), http.StatusForbidden, "other")

	// With the sidecar already injected only the client cache is read, and a
	// failure of the other cache does not matter.
	spec(p)["containers"] = append(spec(p)["containers"].([]any), obj{"name": ContainerName, "image": "x"})
	l.Cache = func(_ context.Context, name string) (*metav1.LabelSelector, bool, error) {
		if name == "other" {
			return nil, true, nil
		}

		return nil, false, errors.New("boom")
	}
	run := handle(t, p, l)
	equal(t, run.Allowed, true)
}

func TestInvalidSelectorIsDenied(t *testing.T) {
	expr := func(key string, op metav1.LabelSelectorOperator, values ...string) *metav1.LabelSelector {
		return &metav1.LabelSelector{MatchExpressions: []metav1.LabelSelectorRequirement{{Key: key, Operator: op, Values: values}}}
	}

	for _, sel := range []*metav1.LabelSelector{
		{MatchLabels: map[string]string{"bad key!": "v"}},
		{MatchLabels: map[string]string{"k": "-v"}},
		{MatchLabels: map[string]string{"Bad.Prefix/k": "v"}},
		expr("k", metav1.LabelSelectorOpIn),
		expr("k", metav1.LabelSelectorOpNotIn),
		expr("k", metav1.LabelSelectorOpExists, "a"),
		expr("k", metav1.LabelSelectorOpDoesNotExist, "a"),
		expr("k", "Gt", "1"),
		expr("", metav1.LabelSelectorOpExists),
	} {
		for _, p := range []obj{clientPod(obj{}), sidecarPod(obj{})} {
			rejected(t, handle(t, p, withSelector(t, sel)), http.StatusForbidden, "invalid spec.nodeSelector")
		}
	}
}

func bound(p obj, node string) obj {
	spec(p)["nodeName"] = node
	return p
}

func gpuNodes(t *testing.T, node func(string) (map[string]string, bool, error)) Lookups {
	l := withSelector(t, &metav1.LabelSelector{MatchLabels: map[string]string{"pool": "gpu"}})
	l.Node = func(_ context.Context, name string) (map[string]string, bool, error) { return node(name) }

	return l
}

func TestBoundPods(t *testing.T) {
	for _, p := range []obj{bound(sidecarPod(obj{}), "n1"), bound(clientPod(obj{}), "n1")} {
		resp := handle(t, p, gpuNodes(t, func(n string) (map[string]string, bool, error) {
			equal(t, n, "n1")
			return map[string]string{"pool": "gpu"}, true, nil
		}))
		if !resp.Allowed || len(resp.Patches) == 0 {
			t.Fatalf("matching node: %+v", resp.Result)
		}

		resp = handle(t, p, gpuNodes(t, func(string) (map[string]string, bool, error) {
			return map[string]string{"pool": "cpu"}, true, nil
		}))
		rejected(t, resp, http.StatusForbidden, "does not match")
		rejected(t, resp, http.StatusForbidden, "n1")

		resp = handle(t, p, gpuNodes(t, func(string) (map[string]string, bool, error) { return nil, false, nil }))
		rejected(t, resp, http.StatusForbidden, "does not exist")

		resp = handle(t, p, gpuNodes(t, func(string) (map[string]string, bool, error) {
			return nil, false, errors.New("boom")
		}))
		rejected(t, resp, http.StatusServiceUnavailable, "retry")
		equal(t, resp.Result.Reason, metav1.StatusReasonServiceUnavailable)
	}
}

func TestNodeLookupIsSkippedWhenNotNeeded(t *testing.T) {
	// No selector, or an empty one: a bound pod needs no Node check.
	for _, sel := range []*metav1.LabelSelector{nil, {}} {
		for _, p := range []obj{bound(sidecarPod(obj{}), "n1"), bound(clientPod(obj{}), "n1")} {
			equal(t, handle(t, p, withSelector(t, sel)).Allowed, true)
		}
	}

	// Unbound pods rely on node affinity; an empty nodeName is unbound.
	gpu := &metav1.LabelSelector{MatchLabels: map[string]string{"pool": "gpu"}}
	for _, p := range []obj{sidecarPod(obj{}), clientPod(obj{}), bound(clientPod(obj{}), "")} {
		equal(t, handle(t, p, withSelector(t, gpu)).Allowed, true)
	}
}
