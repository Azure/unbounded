// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package injector is the mutating admission handler for Racer pods.
// EnabledLabel injects the racer-object sidecar as a native sidecar (a
// restartable init container). ClientSocketLabel mounts the Racer client
// socket into init and app containers. The two opt-ins are independent and
// both apply when a pod sets both labels.
//
// Outcomes:
//   - Not a v1 Pod CREATE, not opted in, or already injected: allowed, no patch.
//   - Bad pod settings: denied with code 403 and a message naming the field.
//   - Pod object that cannot be decoded: denied with code 400.
//   - Named ClusterCache missing, or its node selector invalid: denied with 403.
//   - ClusterCache lookup failed: denied with 503 so the client retries. The
//     pod is never admitted without its cache's node affinity.
//   - Pod with spec.nodeName set and a cache with a node selector: the named
//     Node is looked up, because node affinity does not constrain a pod that
//     bypasses the scheduler. A missing or non-matching Node is denied with
//     403, and a failed Node lookup with 503.
//   - Opted-in pod: allowed with a JSON Patch. When the cache has a node
//     selector, the patch adds it to the pod's required node affinity.
package injector

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http"
	"strconv"
	"strings"
	"time"

	admissionv1 "k8s.io/api/admission/v1"
	corev1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/api/equality"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"k8s.io/apimachinery/pkg/api/meta"
	"k8s.io/apimachinery/pkg/api/resource"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/utils/ptr"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/webhook/admission"

	racerv1 "github.com/Azure/unbounded/api/racer/v1alpha1"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/racer/workload"
	"github.com/Azure/unbounded/pkg/racersdk"
)

// SidecarUID is the UID and GID the injected sidecar runs as. The sidecar
// needs no root: Racer client sockets are mode 0666 and access is controlled
// by which hostPath directory the pod mounts.
const SidecarUID int64 = 65532

const (
	// Path is the HTTP path the webhook is served on.
	Path = "/mutate-racer-object-sidecar"

	ContainerName           = "racer-object"
	VolumeName              = "racer-object-client"
	EnabledLabel            = "racer.unbounded-cloud.io/object-sidecar"
	EnabledValue            = "enabled"
	CacheAnnotation         = "racer.unbounded-cloud.io/object-cache"
	APIAnnotation           = "racer.unbounded-cloud.io/object-api"
	ListenAnnotation        = "racer.unbounded-cloud.io/object-listen"
	CPURequestAnnotation    = "racer.unbounded-cloud.io/object-cpu-request"
	CPULimitAnnotation      = "racer.unbounded-cloud.io/object-cpu-limit"
	MemoryRequestAnnotation = "racer.unbounded-cloud.io/object-memory-request"
	MemoryLimitAnnotation   = "racer.unbounded-cloud.io/object-memory-limit"
	InjectedAnnotation      = "racer.unbounded-cloud.io/object-sidecar-injected"

	// ClientSocketLabel opts a pod into a read-only mount of the Racer client
	// socket directory, independent of the racer-object sidecar.
	ClientSocketLabel = "racer.unbounded-cloud.io/client-socket"
	// ClientCacheAnnotation names the ClusterCache whose socket is mounted.
	ClientCacheAnnotation = "racer.unbounded-cloud.io/client-cache"
	// ClientContainersAnnotation optionally lists, comma-separated, the init
	// and app containers that get the mount. The default is every init and
	// app container except racer-object.
	ClientContainersAnnotation = "racer.unbounded-cloud.io/client-containers"
	// ClientSocketInjectedAnnotation records the mounted cache.
	ClientSocketInjectedAnnotation = "racer.unbounded-cloud.io/client-socket-injected"
	// ClientVolumeName is the volume added when no volume already mounts the
	// cache's client directory.
	ClientVolumeName = "racer-client-socket"
	// SocketEnv tells clients where the socket is.
	SocketEnv = "RACER_SOCKET"

	osLabel = "kubernetes.io/os"

	// lookupBudget bounds the ClusterCache and Node reads of one review,
	// within the webhook's 5 second timeout.
	lookupBudget = 3 * time.Second
)

// removedAnnotations scoped the sidecar before each ClusterCache mapped to
// one bucket.
var removedAnnotations = []string{
	"racer.unbounded-cloud.io/object-namespace",
	"racer.unbounded-cloud.io/object-buckets",
}

// Lookups resolves the objects a review depends on. found is false when the
// object does not exist; err is set when the lookup failed, which denies the
// pod with a retryable status.
type Lookups struct {
	// Cache returns a ClusterCache's spec.nodeSelector, nil when unset.
	Cache func(ctx context.Context, name string) (selector *metav1.LabelSelector, found bool, err error)
	// Node returns a Node's labels. It is called only for a pod with
	// spec.nodeName set whose cache has a nonempty node selector.
	Node func(ctx context.Context, name string) (labels map[string]string, found bool, err error)
}

// APILookups reads ClusterCaches and Nodes with direct GETs. A missing
// ClusterCache CRD counts as a missing cache.
func APILookups(reader client.Reader) Lookups {
	return Lookups{
		Cache: func(ctx context.Context, name string) (*metav1.LabelSelector, bool, error) {
			cache := &racerv1.ClusterCache{}

			err := reader.Get(ctx, client.ObjectKey{Name: name}, cache)
			if apierrors.IsNotFound(err) || meta.IsNoMatchError(err) {
				return nil, false, nil
			}

			if err != nil {
				return nil, false, err
			}

			return cache.Spec.NodeSelector, true, nil
		},
		Node: func(ctx context.Context, name string) (map[string]string, bool, error) {
			node := &corev1.Node{}

			err := reader.Get(ctx, client.ObjectKey{Name: name}, node)
			if apierrors.IsNotFound(err) {
				return nil, false, nil
			}

			if err != nil {
				return nil, false, err
			}

			return node.Labels, true, nil
		},
	}
}

// rejection is why a pod is not admitted.
type rejection struct {
	code    int32
	message string
}

func (r *rejection) Error() string { return r.message }

func deny(format string, args ...any) error {
	return &rejection{code: http.StatusForbidden, message: fmt.Sprintf(format, args...)}
}

func unavailable(format string, args ...any) error {
	return &rejection{code: http.StatusServiceUnavailable, message: fmt.Sprintf(format, args...)}
}

// Mutate applies both opt-ins to pod in place: the racer-object sidecar
// (EnabledLabel) and the client socket mount (ClientSocketLabel). Pods
// without either label are left unchanged. A returned error denies the pod.
func Mutate(ctx context.Context, pod *corev1.Pod, image string, lookups Lookups) error {
	if strings.TrimSpace(image) == "" {
		return deny("racer-object sidecar image must not be empty")
	}

	if err := mutateSidecar(ctx, pod, image, lookups); err != nil {
		return err
	}

	return mutateClientSocket(ctx, pod, lookups)
}

func hasContainer(containers []corev1.Container, name string) bool {
	for _, c := range containers {
		if c.Name == name {
			return true
		}
	}

	return false
}

func hasVolume(volumes []corev1.Volume, name string) bool {
	for _, v := range volumes {
		if v.Name == name {
			return true
		}
	}

	return false
}

// wantsSidecar reports whether the sidecar path acts on the pod: opted in and
// no racer-object container yet.
func wantsSidecar(pod *corev1.Pod) bool {
	return pod.Labels[EnabledLabel] == EnabledValue &&
		!hasContainer(pod.Spec.InitContainers, ContainerName) &&
		!hasContainer(pod.Spec.Containers, ContainerName)
}

// wantsClientSocket reports whether the client socket path acts on the pod:
// opted in and not yet marked with ClientSocketInjectedAnnotation.
func wantsClientSocket(pod *corev1.Pod) bool {
	_, done := pod.Annotations[ClientSocketInjectedAnnotation]
	return pod.Labels[ClientSocketLabel] == EnabledValue && !done
}

func checkLinux(pod *corev1.Pod, what string) error {
	if pod.Spec.OS != nil && pod.Spec.OS.Name != corev1.Linux {
		return deny("pod spec.os.name %q conflicts with the %s, which requires linux", pod.Spec.OS.Name, what)
	}

	if v, ok := pod.Spec.NodeSelector[osLabel]; ok && v != "linux" {
		return deny("pod nodeSelector %s=%q conflicts with the %s, which requires linux", osLabel, v, what)
	}

	return nil
}

// mutateSidecar injects the racer-object sidecar. The named ClusterCache must
// exist, and its node selector is added to the pod's required node affinity.
func mutateSidecar(ctx context.Context, pod *corev1.Pod, image string, lookups Lookups) error {
	if !wantsSidecar(pod) {
		return nil
	}

	// With host networking the loopback listener would be shared with every
	// hostNetwork workload on the node, and the sidecar has no per-client
	// authorization.
	if pod.Spec.HostNetwork {
		return deny("pod spec.hostNetwork is true, which the racer-object sidecar does not support because its loopback listener would be reachable from the node network namespace")
	}

	spec, err := parseAnnotations(pod.Annotations)
	if err != nil {
		return err
	}

	if hasVolume(pod.Spec.Volumes, VolumeName) {
		return deny("pod already defines a volume named %q", VolumeName)
	}

	if err := checkLinux(pod, "racer-object sidecar"); err != nil {
		return err
	}

	pool, err := cacheRequirements(ctx, spec.cache, CacheAnnotation, lookups)
	if err != nil {
		return err
	}

	if err := checkBoundNode(ctx, pod.Spec.NodeName, pool, spec.cache, lookups); err != nil {
		return err
	}

	clientDir := "/run/racer/" + spec.cache + "/client"

	pod.Spec.InitContainers = append([]corev1.Container{{
		Name:          ContainerName,
		Image:         image,
		Args:          spec.args(),
		RestartPolicy: ptr.To(corev1.ContainerRestartPolicyAlways),
		Resources:     spec.resources,
		SecurityContext: &corev1.SecurityContext{
			RunAsUser:                ptr.To(SidecarUID),
			RunAsGroup:               ptr.To(SidecarUID),
			RunAsNonRoot:             ptr.To(true),
			AllowPrivilegeEscalation: ptr.To(false),
			ReadOnlyRootFilesystem:   ptr.To(true),
			Capabilities:             &corev1.Capabilities{Drop: []corev1.Capability{"ALL"}},
			SeccompProfile:           &corev1.SeccompProfile{Type: corev1.SeccompProfileTypeRuntimeDefault},
		},
		VolumeMounts: []corev1.VolumeMount{{Name: VolumeName, MountPath: clientDir, ReadOnly: true}},
	}}, pod.Spec.InitContainers...)

	pod.Spec.Volumes = append(pod.Spec.Volumes, hostPathVolume(VolumeName, clientDir))
	requireRacerNode(&pod.Spec, pool)
	setAnnotation(pod, InjectedAnnotation, image)

	return nil
}

func hostPathVolume(name, path string) corev1.Volume {
	return corev1.Volume{
		Name: name,
		VolumeSource: corev1.VolumeSource{HostPath: &corev1.HostPathVolumeSource{
			Path: path,
			Type: ptr.To(corev1.HostPathDirectory),
		}},
	}
}

func setAnnotation(pod *corev1.Pod, key, value string) {
	if pod.Annotations == nil {
		pod.Annotations = map[string]string{}
	}

	pod.Annotations[key] = value
}

// target selects one container: an init container or an app container, by
// index.
type target struct {
	init  bool
	index int
}

func (t target) container(spec *corev1.PodSpec) *corev1.Container {
	if t.init {
		return &spec.InitContainers[t.index]
	}

	return &spec.Containers[t.index]
}

// mutateClientSocket requires the named ClusterCache to exist and adds its
// node selector to the pod's required node affinity. It mounts
// /run/racer/<cache>/client read-only at the same path in the selected init
// and app containers and sets SocketEnv. A read-only mount still permits
// connect(2) on the socket: write permission on the socket inode is checked,
// not the mount's read-only flag.
func mutateClientSocket(ctx context.Context, pod *corev1.Pod, lookups Lookups) error {
	if !wantsClientSocket(pod) {
		return nil
	}

	cache, ok := pod.Annotations[ClientCacheAnnotation]
	if !ok {
		return deny("annotation %s is required and must name the ClusterCache to bind to", ClientCacheAnnotation)
	}

	if !validCache(cache) {
		return deny("annotation %s has invalid cache name %q", ClientCacheAnnotation, cache)
	}

	targets, err := clientTargets(pod)
	if err != nil {
		return err
	}

	if err := checkLinux(pod, "Racer client socket"); err != nil {
		return err
	}

	pool, err := cacheRequirements(ctx, cache, ClientCacheAnnotation, lookups)
	if err != nil {
		return err
	}

	if err := checkBoundNode(ctx, pod.Spec.NodeName, pool, cache, lookups); err != nil {
		return err
	}

	clientDir := "/run/racer/" + cache + "/client"
	socket := clientDir + "/socket"

	// Reuse a volume that already mounts this directory, such as the one the
	// racer-object sidecar adds for the same cache.
	volume := ""

	for _, v := range pod.Spec.Volumes {
		if v.HostPath != nil && v.HostPath.Path == clientDir {
			volume = v.Name
			break
		}
	}

	if volume == "" && hasVolume(pod.Spec.Volumes, ClientVolumeName) {
		return deny("pod already defines a volume named %q", ClientVolumeName)
	}

	for _, t := range targets {
		c := t.container(&pod.Spec)
		for _, m := range c.VolumeMounts {
			if m.MountPath == clientDir {
				return deny("container %q already mounts %s", c.Name, clientDir)
			}
		}

		for _, e := range c.Env {
			if e.Name == SocketEnv {
				return deny("container %q already sets %s", c.Name, SocketEnv)
			}
		}
	}

	if volume == "" {
		volume = ClientVolumeName
		pod.Spec.Volumes = append(pod.Spec.Volumes, hostPathVolume(volume, clientDir))
	}

	for _, t := range targets {
		c := t.container(&pod.Spec)
		c.VolumeMounts = append(c.VolumeMounts, corev1.VolumeMount{Name: volume, MountPath: clientDir, ReadOnly: true})
		c.Env = append(c.Env, corev1.EnvVar{Name: SocketEnv, Value: socket})
	}

	requireRacerNode(&pod.Spec, pool)
	setAnnotation(pod, ClientSocketInjectedAnnotation, cache)

	return nil
}

// clientTargets returns the containers to mount the client socket into.
// Without ClientContainersAnnotation that is every init and app container
// except the racer-object sidecar, so an init container can fetch through
// the socket before the app starts. With it, each listed name must match one
// init or app container.
func clientTargets(pod *corev1.Pod) ([]target, error) {
	type named struct {
		target
		name string
	}

	var all []named

	for i, c := range pod.Spec.InitContainers {
		if c.Name != ContainerName {
			all = append(all, named{target{init: true, index: i}, c.Name})
		}
	}

	for i, c := range pod.Spec.Containers {
		all = append(all, named{target{index: i}, c.Name})
	}

	value, ok := pod.Annotations[ClientContainersAnnotation]
	if !ok {
		targets := make([]target, 0, len(all))
		for _, n := range all {
			targets = append(targets, n.target)
		}

		return targets, nil
	}

	var targets []target

	for name := range strings.SplitSeq(value, ",") {
		name = strings.TrimSpace(name)

		found := -1

		for i, n := range all {
			if n.name == name {
				found = i
				break
			}
		}

		if found < 0 || containsTarget(targets, all[found].target) {
			return nil, deny("annotation %s must list distinct init or app container names, separated by commas", ClientContainersAnnotation)
		}

		targets = append(targets, all[found].target)
	}

	return targets, nil
}

func containsTarget(targets []target, t target) bool {
	for _, have := range targets {
		if have == t {
			return true
		}
	}

	return false
}

type sidecarSpec struct {
	cache     string
	api       string
	listen    string
	resources corev1.ResourceRequirements
}

func (s sidecarSpec) args() []string {
	// Kubelet expands $(VAR) in container args. Cache, api, and listen values
	// are validated and cannot contain "$", so no escaping is needed.
	args := []string{"sidecar", "--cache=" + s.cache}

	if s.api != "" {
		args = append(args, "--api="+s.api)
	}

	if s.listen != "" {
		args = append(args, "--listen="+s.listen)
	}

	return args
}

func parseAnnotations(a map[string]string) (sidecarSpec, error) {
	var s sidecarSpec

	// The sidecar serves the whole keyspace of its cache and the origin
	// enforces the bucket. Reject the removed scope annotations so stale
	// manifests fail loudly instead of silently widening access.
	for _, name := range removedAnnotations {
		if _, ok := a[name]; ok {
			return s, deny("annotation %s is no longer supported; the ClusterCache origin selects the bucket", name)
		}
	}

	// There is no default cache, so a missing annotation cannot attach the
	// pod to an unrelated cache.
	v, ok := a[CacheAnnotation]
	if !ok {
		return s, deny("annotation %s is required and must name the ClusterCache to bind to", CacheAnnotation)
	}

	if !validCache(v) {
		return s, deny("annotation %s has invalid cache name %q", CacheAnnotation, v)
	}

	s.cache = v

	if v, ok := a[APIAnnotation]; ok {
		if v != "s3" && v != "azure" {
			return s, deny("annotation %s must be s3 or azure", APIAnnotation)
		}

		s.api = v
	}

	if v, ok := a[ListenAnnotation]; ok {
		if !validListen(v) {
			return s, deny("annotation %s must be a loopback IP literal and port (1-65535)", ListenAnnotation)
		}

		s.listen = v
	}

	res, err := parseResources(a)
	if err != nil {
		return s, err
	}

	s.resources = res

	return s, nil
}

// validCache applies the SDK's cache name rules: a lowercase DNS-style name
// whose socket path fits.
func validCache(cache string) bool {
	client, err := racersdk.NewClient(racersdk.ClientConfig{Cache: cache})
	if err != nil {
		return false
	}

	return client.Close() == nil
}

func validListen(value string) bool {
	host, port, err := net.SplitHostPort(value)
	if err != nil || strings.ContainsAny(host, "[]%") {
		return false
	}

	ip := net.ParseIP(host)
	if ip == nil || !ip.IsLoopback() {
		return false
	}

	if port == "" || len(port) > 9 || strings.IndexFunc(port, func(r rune) bool { return r < '0' || r > '9' }) != -1 {
		return false
	}

	n, err := strconv.Atoi(port)

	return err == nil && n > 0 && n <= 65535
}

func parseResources(a map[string]string) (corev1.ResourceRequirements, error) {
	var r corev1.ResourceRequirements

	for _, p := range []struct {
		name             corev1.ResourceName
		reqAnno, limAnno string
	}{
		{corev1.ResourceCPU, CPURequestAnnotation, CPULimitAnnotation},
		{corev1.ResourceMemory, MemoryRequestAnnotation, MemoryLimitAnnotation},
	} {
		req, hasReq, err := parseQuantity(a, p.reqAnno)
		if err != nil {
			return r, err
		}

		lim, hasLim, err := parseQuantity(a, p.limAnno)
		if err != nil {
			return r, err
		}

		if hasReq && hasLim && req.Cmp(lim) > 0 {
			return r, deny("annotation %s must not exceed %s", p.reqAnno, p.limAnno)
		}

		if hasReq {
			if r.Requests == nil {
				r.Requests = corev1.ResourceList{}
			}

			r.Requests[p.name] = req
		}

		if hasLim {
			if r.Limits == nil {
				r.Limits = corev1.ResourceList{}
			}

			r.Limits[p.name] = lim
		}
	}

	return r, nil
}

func parseQuantity(a map[string]string, key string) (resource.Quantity, bool, error) {
	v, ok := a[key]
	if !ok {
		return resource.Quantity{}, false, nil
	}

	q, err := resource.ParseQuantity(strings.TrimSpace(v))
	if err != nil || q.Sign() <= 0 {
		return resource.Quantity{}, false, deny("annotation %s must be a positive resource quantity", key)
	}

	return q, true, nil
}

// requireRacerNode places the pod on Linux nodes that run the dataplane and
// match the cache's node selector, given as pool requirements.
func requireRacerNode(spec *corev1.PodSpec, pool []corev1.NodeSelectorRequirement) {
	if spec.NodeSelector == nil {
		spec.NodeSelector = map[string]string{}
	}

	spec.NodeSelector[osLabel] = "linux"

	addNodeRequirements(spec, append([]corev1.NodeSelectorRequirement{exclusion()}, pool...))
}

func exclusion() corev1.NodeSelectorRequirement {
	return corev1.NodeSelectorRequirement{Key: workload.ExclusionLabel, Operator: corev1.NodeSelectorOpDoesNotExist}
}

// addNodeRequirements ANDs reqs into every required node selector term.
func addNodeRequirements(spec *corev1.PodSpec, reqs []corev1.NodeSelectorRequirement) {
	if spec.Affinity == nil {
		spec.Affinity = &corev1.Affinity{}
	}

	if spec.Affinity.NodeAffinity == nil {
		spec.Affinity.NodeAffinity = &corev1.NodeAffinity{}
	}

	na := spec.Affinity.NodeAffinity
	if na.RequiredDuringSchedulingIgnoredDuringExecution == nil {
		na.RequiredDuringSchedulingIgnoredDuringExecution = &corev1.NodeSelector{
			NodeSelectorTerms: []corev1.NodeSelectorTerm{{MatchExpressions: reqs}},
		}

		return
	}

	// An existing selector with no terms, and any empty term, match no
	// nodes. Leave them unchanged: adding requirements would make them match
	// nodes.
	sel := na.RequiredDuringSchedulingIgnoredDuringExecution
	for i := range sel.NodeSelectorTerms {
		term := &sel.NodeSelectorTerms[i]
		if len(term.MatchExpressions) == 0 && len(term.MatchFields) == 0 {
			continue
		}

		existing := len(term.MatchExpressions)

		for _, want := range reqs {
			present := false

			for _, e := range term.MatchExpressions[:existing] {
				if sameRequirement(e, want) {
					present = true
					break
				}
			}

			if !present {
				term.MatchExpressions = append(term.MatchExpressions, want)
			}
		}
	}
}

func sameRequirement(a, b corev1.NodeSelectorRequirement) bool {
	if a.Key != b.Key || a.Operator != b.Operator || len(a.Values) != len(b.Values) {
		return false
	}

	for i := range a.Values {
		if a.Values[i] != b.Values[i] {
			return false
		}
	}

	return true
}

type handler struct {
	image   string
	lookups Lookups
}

// NewHandler returns an admission handler that applies Mutate to created v1
// Pods, injecting image as the racer-object sidecar.
func NewHandler(image string, lookups Lookups) admission.Handler {
	return &handler{image: image, lookups: lookups}
}

func (h *handler) Handle(ctx context.Context, req admission.Request) admission.Response {
	if req.Operation != admissionv1.Create || req.Kind.Group != "" || req.Kind.Version != "v1" || req.Kind.Kind != "Pod" {
		return admission.Allowed("")
	}

	raw := bytes.TrimSpace(req.Object.Raw)
	if len(raw) == 0 || raw[0] != '{' {
		return admission.Errored(http.StatusBadRequest, errors.New("request.object must be a Pod object"))
	}

	pod := &corev1.Pod{}
	if err := json.Unmarshal(raw, pod); err != nil {
		return admission.Errored(http.StatusBadRequest, err)
	}

	original := pod.DeepCopy()

	ctx, cancel := context.WithTimeout(ctx, lookupBudget)
	defer cancel()

	if err := Mutate(ctx, pod, h.image, h.lookups); err != nil {
		var r *rejection
		if !errors.As(err, &r) {
			return admission.Errored(http.StatusInternalServerError, err)
		}

		if r.code == http.StatusForbidden {
			return admission.Denied(r.message)
		}

		return admission.Response{AdmissionResponse: admissionv1.AdmissionResponse{
			Allowed: false,
			Result:  &metav1.Status{Code: r.code, Reason: metav1.StatusReasonServiceUnavailable, Message: r.message},
		}}
	}

	if equality.Semantic.DeepEqual(original, pod) {
		return admission.Allowed("")
	}

	mutated, err := json.Marshal(pod)
	if err != nil {
		return admission.Errored(http.StatusInternalServerError, err)
	}

	return admission.PatchResponseFromRaw(raw, mutated)
}
