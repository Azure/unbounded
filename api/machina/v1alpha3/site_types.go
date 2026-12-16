// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha3

import (
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/util/intstr"

	unboundednetv1alpha1 "github.com/Azure/unbounded/api/net/v1alpha1"
)

func init() {
	SchemeBuilder.Register(func(s *runtime.Scheme) error {
		s.AddKnownTypes(GroupVersion, &Site{}, &SiteList{})
		metav1.AddToGroupVersion(s, GroupVersion)

		return nil
	})
}

// +kubebuilder:object:root=true
// +kubebuilder:resource:scope=Cluster,shortName=st
// +kubebuilder:subresource:status
// +kubebuilder:printcolumn:name="Node CIDRs",type=string,JSONPath=".spec.nodeCidrs"
// +kubebuilder:printcolumn:name="Pod CIDR Assignments",type=string,JSONPath=".spec.podCidrAssignments"
// +kubebuilder:printcolumn:name="Metalman",type=boolean,JSONPath=".spec.components.metalman.enabled",priority=1
// +kubebuilder:printcolumn:name="Gantry",type=boolean,JSONPath=".spec.components.gantry.enabled",priority=1
// +kubebuilder:printcolumn:name="Token Refresher",type=boolean,JSONPath=".spec.components.tokenRefresher.enabled",priority=1
// +kubebuilder:printcolumn:name="Center Pivot",type=boolean,JSONPath=".spec.components.centerPivot.enabled",priority=1
// +kubebuilder:printcolumn:name="Overrides",type=string,JSONPath=".status.overrides.phase",priority=1
// +kubebuilder:printcolumn:name="Nodes",type=integer,JSONPath=".status.nodeCount"
// +kubebuilder:printcolumn:name="Slices",type=integer,JSONPath=".status.sliceCount"
// +kubebuilder:printcolumn:name="Age",type=date,JSONPath=".metadata.creationTimestamp"

// Site defines a top-level Unbounded location and the optional components
// enabled for that location.
type Site struct {
	metav1.TypeMeta   `json:",inline"`
	metav1.ObjectMeta `json:"metadata,omitempty"`

	Spec   SiteSpec   `json:"spec,omitempty"`
	Status SiteStatus `json:"status,omitempty"`
}

// +kubebuilder:object:root=true

// SiteList contains a list of Site.
type SiteList struct {
	metav1.TypeMeta `json:",inline"`
	metav1.ListMeta `json:"metadata,omitempty"`
	Items           []Site `json:"items"`
}

// SiteSpec defines the desired state of Site.
type SiteSpec struct {
	// NodeCidrs are the CIDRs that contain the internal IPs of nodes at this site.
	// +kubebuilder:validation:MinItems=1
	NodeCidrs []string `json:"nodeCidrs"`

	// PodCidrAssignments define how pod CIDRs are allocated to nodes in this site.
	// +kubebuilder:validation:MinItems=1
	PodCidrAssignments []unboundednetv1alpha1.PodCidrAssignment `json:"podCidrAssignments"`

	// ManageCniPlugin controls whether the node agent writes CNI configuration
	// and creates tunnel endpoints for same-site nodes. When true (the default),
	// CNI config is written and all same-site nodes are tunnel peers.
	// When false, only tunnel links to gateway pools for other sites are created,
	// allowing an external CNI plugin to manage intra-site networking.
	// Omitted assignmentEnabled values on podCidrAssignments default to this
	// setting. Explicit assignmentEnabled values override that default.
	// The podCidrAssignments are still required to define the CIDR ranges
	// used for inter-site routing, even when assignment is disabled.
	// +optional
	ManageCniPlugin *bool `json:"manageCniPlugin,omitempty"`

	// NonMasqueradeCIDRs are CIDR blocks that should NOT be masqueraded when
	// traffic leaves the node via the default gateway. Traffic to these CIDRs
	// will use the pod's actual IP address.
	// +optional
	NonMasqueradeCIDRs []string `json:"nonMasqueradeCIDRs,omitempty"`

	// LocalCIDRs are CIDR blocks that are considered local to this site.
	// Traffic to these CIDRs should never be routed via gateway pools.
	// +optional
	LocalCIDRs []string `json:"localCidrs,omitempty"`

	// HealthCheckSettings controls health check settings for inter-site tunnel peers.
	// +optional
	HealthCheckSettings *unboundednetv1alpha1.HealthCheckSettings `json:"healthCheckSettings,omitempty"`

	// TunnelProtocol selects the tunnel protocol for this site.
	// Valid values are "WireGuard", "IPIP", "GENEVE", "VXLAN", "None", or "Auto".
	// Defaults to "Auto" when unset.
	// +kubebuilder:validation:Enum=WireGuard;IPIP;GENEVE;VXLAN;None;Auto
	// +optional
	TunnelProtocol *unboundednetv1alpha1.TunnelProtocol `json:"tunnelProtocol,omitempty"`

	// TunnelMTU is the MTU to set on routes through tunnels for this site.
	// +kubebuilder:validation:Minimum=576
	// +kubebuilder:validation:Maximum=9000
	// +optional
	TunnelMTU *int32 `json:"tunnelMTU,omitempty"`

	// Components declares optional Unbounded components managed for this site.
	// +optional
	Components SiteComponents `json:"components,omitempty"`
}

// PodCIDRAssignmentEnabled resolves an assignment's explicit setting or the
// site's CNI management default without persisting an inherited value.
func (s SiteSpec) PodCIDRAssignmentEnabled(assignment unboundednetv1alpha1.PodCidrAssignment) bool {
	if assignment.AssignmentEnabled != nil {
		return *assignment.AssignmentEnabled
	}

	return s.ManageCniPlugin == nil || *s.ManageCniPlugin
}

// CenterPivotEnabled reports whether the Site enables centerpivot and names
// the Nebraska URL and apps it needs.
func (s SiteSpec) CenterPivotEnabled() bool {
	spec := s.Components.CenterPivot

	return spec != nil && ComponentEnabled(&spec.SiteComponentSpec) && spec.NebraskaURL != "" && len(spec.Apps) > 0
}

// SiteComponents declares optional components managed by the unbounded operator.
// Networking (unbounded-net) and machina are required cluster singletons the
// operator deploys whenever at least one Site exists.
//
// Each field corresponds to a component reconciler registered with the operator.
// To add a new component, add a typed field here and implement
// component.ClusterComponent or component.SiteComponent in the operator, then
// register it in operator.DefaultRegistry.
type SiteComponents struct {
	// Machina is a deprecated compatibility setting and is ignored.
	// Machina is required and cannot be disabled.
	// +optional
	Machina *MachinaComponentSpec `json:"machina,omitempty"`

	// Metalman configures the Metalman PXE controller for this site.
	// +optional
	Metalman *MetalmanComponentSpec `json:"metalman,omitempty"`

	// Gantry configures the gantry peer-to-peer OCI distribution agent for this
	// site. Gantry defaults to enabled; set
	// gantry.enabled to false to opt a site out. The apiserver defaults an
	// omitted gantry block to enabled=true so the intent is explicit on read
	// (for example the Gantry print column) whenever a components block is
	// present. A site that omits the components block entirely is not defaulted.
	// +optional
	// +kubebuilder:default={enabled: true}
	Gantry *GantryComponentSpec `json:"gantry,omitempty"`

	// TokenRefresher maintains bootstrap tokens for machines joining this Site.
	// It defaults to enabled and is ignored for the reserved cluster Site.
	// +optional
	// +kubebuilder:default={enabled: true}
	TokenRefresher *TokenRefresherComponentSpec `json:"tokenRefresher,omitempty"`

	// CenterPivot updates the Site's Azure Container Linux nodes from
	// Nebraska. It is disabled unless enabled is true.
	// +optional
	CenterPivot *CenterPivotComponentSpec `json:"centerPivot,omitempty"`
}

// SiteComponentSpec contains common component configuration. Components install
// into the unbounded-system namespace at the operator's own version, so neither
// namespace nor image is configurable here.
//
// The generated Deployments and DaemonSets can be customized through workload
// overrides, a cluster-scoped ConfigMap the operator reads. That surface is
// deliberately separate from this one: it is cluster-scoped because the net,
// machina and gantry singletons are shared across Sites, and write access to it
// is equivalent to cluster-admin. See
// docs/content/reference/workload-overrides.md.
type SiteComponentSpec struct {
	// Enabled controls whether the component is reconciled.
	// +optional
	Enabled *bool `json:"enabled,omitempty"`
}

// MachinaComponentSpec is a deprecated compatibility setting and is ignored.
// Machina is required and cannot be disabled.
type MachinaComponentSpec struct {
	SiteComponentSpec `json:",inline"`
}

// MetalmanComponentSpec configures Metalman for a site.
type MetalmanComponentSpec struct {
	SiteComponentSpec `json:",inline"`

	// DHCPAutoInterface lets Metalman choose the DHCP interface automatically.
	// +optional
	DHCPAutoInterface *bool `json:"dhcpAutoInterface,omitempty"`

	// AgentBaseURL is the base URL Metalman downloads the unbounded-agent
	// release tarball from before serving it to hosts. It must use the GitHub
	// releases layout (<base>/latest/download/<asset> and
	// <base>/download/<tag>/<asset>), so a mirror of the release assets works.
	// Defaults to the upstream GitHub releases URL.
	// +optional
	AgentBaseURL string `json:"agentBaseURL,omitempty"`

	// Replicas is the desired number of Metalman replicas. Defaults to 1 when
	// omitted.
	// +kubebuilder:validation:Minimum=0
	// +optional
	Replicas *int32 `json:"replicas,omitempty"`
}

// GantryComponentSpec configures the gantry peer-to-peer OCI distribution agent
// for a site. Gantry is a cluster-wide singleton and, unlike the other
// components, defaults to enabled: it is reconciled unless a site explicitly
// sets enabled to false.
type GantryComponentSpec struct {
	SiteComponentSpec `json:",inline"`

	// ArtifactStreaming configures Gantry as the node-local range proxy for
	// AKS ACR Artifact Streaming. It is disabled when omitted. Because Gantry is
	// a cluster singleton, every Site that enables it must use the same node
	// selector.
	// +optional
	ArtifactStreaming *GantryArtifactStreamingSpec `json:"artifactStreaming,omitempty"`
}

// GantryArtifactStreamingSpec selects the AKS nodes whose Azure-managed
// OverlayBD installation should be configured to use Gantry.
type GantryArtifactStreamingSpec struct {
	// Enabled controls the Gantry range endpoint and OverlayBD configurator.
	// +optional
	Enabled bool `json:"enabled,omitempty"`

	// NodeSelector must select only AKS node pools with Artifact Streaming
	// enabled. It is required when Enabled is true.
	// +kubebuilder:validation:MinProperties=1
	// +optional
	NodeSelector map[string]string `json:"nodeSelector,omitempty"`
}

// TokenRefresherComponentSpec configures bootstrap token refresh for a Site.
type TokenRefresherComponentSpec struct {
	SiteComponentSpec `json:",inline"`
}

// CenterPivotComponentSpec configures centerpivot, which updates a Site's
// Azure Container Linux nodes from Nebraska, the update server ACL uses. It
// updates the nodes labeled centerpivot.unbounded-cloud.io/managed=true.
// +kubebuilder:validation:XValidation:rule="!has(self.enabled) || !self.enabled || (has(self.nebraskaURL) && has(self.apps) && size(self.apps) > 0)",message="nebraskaURL and apps are required when centerPivot is enabled"
// +kubebuilder:validation:XValidation:rule="!has(self.enabled) || !self.enabled || duration(has(self.updateTimeout) ? self.updateTimeout : '2h') >= duration('40m') + duration(has(self.statusDeadline) ? self.statusDeadline : '5m') + duration(has(self.statusDeadline) ? self.statusDeadline : '5m') + duration(has(self.drainDeadline) ? self.drainDeadline : '30m') + duration(has(self.restartDeadline) ? self.restartDeadline : '30m')",message="updateTimeout must fit staging (20m plus statusDeadline), drainDeadline, finalizing (10m plus statusDeadline), restartDeadline, and 10m to spare"
type CenterPivotComponentSpec struct {
	SiteComponentSpec `json:",inline"`

	// NebraskaURL is Nebraska's update endpoint, such as
	// https://nebraska.example.com/v1/update. Required when enabled.
	// +kubebuilder:validation:XValidation:rule="isURL(self) && url(self).getScheme() == 'https' && url(self).getHostname() != ''",message="must be an https URL with a host, such as https://nebraska.example.com/v1/update"
	// +optional
	NebraskaURL string `json:"nebraskaURL,omitempty"`

	// Apps are the Nebraska applications the Site's nodes run, one for each
	// image flavor, such as ACL with NVIDIA drivers and ACL with AMD
	// drivers. A node runs the app its centerpivot.unbounded-cloud.io/app
	// label names, or the only app, when there is one. Required when
	// enabled.
	// +listType=map
	// +listMapKey=name
	// +kubebuilder:validation:MaxItems=32
	// +optional
	Apps []CenterPivotApp `json:"apps,omitempty"`

	// CAConfigMap names a ConfigMap in the namespace Unbounded's components
	// run in (unbounded-system by default) whose ca.crt key holds the
	// certificates that sign Nebraska's. The image's certificates are used
	// when it is empty. No node is checked for an update while the ConfigMap
	// it names, or its ca.crt, is missing.
	// +optional
	CAConfigMap string `json:"caConfigMap,omitempty"`

	// MaxUnavailable is how many of the Site's managed nodes may be updating
	// or unavailable at once: a signed 32-bit integer or a whole percentage
	// from "0%" to "100%" without leading zeros. Positive percentages round
	// down to at least one node. Nonpositive integers and "0%" stop new
	// updates. Defaults to 1.
	// +kubebuilder:validation:XIntOrString
	// +kubebuilder:validation:XValidation:rule="(type(self) == int && self >= -2147483648 && self <= 2147483647) || (type(self) == string && self.matches('^(0|[1-9][0-9]?|100)%$'))",message="maxUnavailable must be a signed 32-bit integer or a whole percentage from 0% to 100% without leading zeros"
	// +optional
	MaxUnavailable *intstr.IntOrString `json:"maxUnavailable,omitempty"`

	// CheckInterval is how often each node is checked for an update. Defaults
	// to 1h.
	// +kubebuilder:validation:XValidation:rule="duration(self) > duration('0s')",message="must be a positive duration, such as 30m or 1h"
	// +optional
	CheckInterval *metav1.Duration `json:"checkInterval,omitempty"`

	// UpdateTimeout must be no longer than the update timeout of the nodes'
	// Nebraska groups. Every update ends its Nebraska grant at least 10m
	// before it, so staging, the drain, finalizing, and the restart, each
	// to its deadline, must fit in it, with 10m to spare. Defaults to 2h.
	// +kubebuilder:validation:XValidation:rule="duration(self) > duration('0s')",message="must be a positive duration, such as 30m or 1h"
	// +optional
	UpdateTimeout *metav1.Duration `json:"updateTimeout,omitempty"`

	// StatusDeadline is how long the node's agent has to answer a request.
	// It has its own timeout plus this to finish it: 20m for a stage, and
	// 10m for a finalize. A node whose agent misses either is held.
	// Defaults to 5m.
	// +kubebuilder:validation:XValidation:rule="duration(self) > duration('0s')",message="must be a positive duration, such as 30m or 1h"
	// +optional
	StatusDeadline *metav1.Duration `json:"statusDeadline,omitempty"`

	// DrainDeadline is how long moving a node's pods may take. Defaults to
	// 30m.
	// +kubebuilder:validation:XValidation:rule="duration(self) > duration('0s')",message="must be a positive duration, such as 30m or 1h"
	// +optional
	DrainDeadline *metav1.Duration `json:"drainDeadline,omitempty"`

	// RestartDeadline is how long a node has to come back running the new
	// version. Defaults to 30m.
	// +kubebuilder:validation:XValidation:rule="duration(self) > duration('0s')",message="must be a positive duration, such as 30m or 1h"
	// +optional
	RestartDeadline *metav1.Duration `json:"restartDeadline,omitempty"`

	// RecoveryDeadline is how long the workloads moved off a node have to
	// recover after it comes back. Defaults to 30m.
	// +kubebuilder:validation:XValidation:rule="duration(self) > duration('0s')",message="must be a positive duration, such as 30m or 1h"
	// +optional
	RecoveryDeadline *metav1.Duration `json:"recoveryDeadline,omitempty"`

	// SettleTime is how long to wait after the moved workloads recover
	// before the next node starts. Defaults to 5m.
	// +kubebuilder:validation:XValidation:rule="duration(self) > duration('0s')",message="must be a positive duration, such as 30m or 1h"
	// +optional
	SettleTime *metav1.Duration `json:"settleTime,omitempty"`

	// DeleteEmptyDirData lets the drain move pods with emptyDir volumes,
	// losing their data, like kubectl drain --delete-emptydir-data.
	// +optional
	DeleteEmptyDirData bool `json:"deleteEmptyDirData,omitempty"`

	// MovePodsWithNoController lets the drain delete pods that no controller
	// recreates, like kubectl drain --force.
	// +optional
	MovePodsWithNoController bool `json:"movePodsWithNoController,omitempty"`
}

// CenterPivotApp is a Nebraska application a Site's nodes may run.
type CenterPivotApp struct {
	// Name is what a node's centerpivot.unbounded-cloud.io/app label calls
	// the app.
	// +kubebuilder:validation:Pattern=`^[a-z0-9]([-a-z0-9]*[a-z0-9])?$`
	// +kubebuilder:validation:MaxLength=63
	// +kubebuilder:validation:Required
	Name string `json:"name"`

	// AppID is the app's Nebraska application ID.
	// +kubebuilder:validation:MinLength=1
	// +kubebuilder:validation:Required
	AppID string `json:"appID"`

	// DefaultTrack is the Nebraska track for the app's nodes without the
	// centerpivot.unbounded-cloud.io/track label. A node with neither isn't
	// updated.
	// +optional
	DefaultTrack string `json:"defaultTrack,omitempty"`
}

// SiteStatus defines the observed state of Site.
type SiteStatus struct {
	// NodeCount is the number of nodes matched to this site by unbounded-net.
	// +optional
	NodeCount int `json:"nodeCount,omitempty"`

	// SliceCount is the number of SiteNodeSlice objects for this site.
	// +optional
	SliceCount int `json:"sliceCount,omitempty"`

	// Conditions report the last observed state of site components. One
	// condition is published per component (for example NetReady, MachinaReady,
	// MetalmanReady) so callers can `kubectl wait` on a Site.
	// +optional
	// +listType=map
	// +listMapKey=type
	Conditions []metav1.Condition `json:"conditions,omitempty"`

	// Overrides summarizes user-supplied workload overrides affecting this
	// Site. It is absent when no override targets any of the Site's workloads.
	// +optional
	Overrides *OverrideStatus `json:"overrides,omitempty"`
}

// Override phases reported in OverrideStatus.Phase.
//
// These are deliberately not declared as a schema enum. The operator is the
// only writer and the values come from these constants, so validation could
// only catch a bug the compiler already prevents. What it would add is a
// failure mode: a newer operator writing a value an older CRD's enum does not
// list has its whole status patch rejected, taking every condition on the Site
// with it, where an unrecognized value would otherwise simply be pruned. Every
// enum elsewhere in this API is on a spec field, where the input is
// user-supplied and rejecting it is the point.
const (
	// OverridePhaseNone means no override resolves to any workload for the Site.
	OverridePhaseNone = "None"

	// OverridePhaseApplied means every resolved workload carries the hash that
	// was desired. It reports that the merge was written, not that the pods are
	// healthy.
	OverridePhaseApplied = "Applied"

	// OverridePhaseDegraded means the document could not be used, a workload
	// failed, or an applied hash differs from the desired one.
	OverridePhaseDegraded = "Degraded"
)

// Override states reported in OverriddenWorkload.State. See the note above on
// why these are not a schema enum either.
const (
	// OverrideStateApplied means the merged workload was written and carries
	// the hash that was desired.
	OverrideStateApplied = "Applied"

	// OverrideStatePending means the write was deferred to the next pass
	// because the cluster moved under this one. Nothing is wrong and no action
	// is needed.
	OverrideStatePending = "Pending"

	// OverrideStateWithheld means the operator declined to write the workload
	// because an override that could have shaped it could not be used. The
	// running workload is untouched, which is the point.
	OverrideStateWithheld = "Withheld"

	// OverrideStateFailed means the override could not be resolved, merged, or
	// written.
	OverrideStateFailed = "Failed"
)

// OverrideStatus summarizes user-supplied workload overrides for one Site.
//
// Overrides live in a cluster-scoped ConfigMap and one document routinely
// targets several components, so this is aggregated per Site rather than per
// component; component-level detail stays in Conditions.
type OverrideStatus struct {
	// Phase is the aggregate state of override processing for this Site: one of
	// None, Applied or Degraded.
	//
	// Applied means every resolved workload carries the hash that was desired.
	// It reports that the override merged and was written, not that the
	// resulting pods are healthy.
	Phase string `json:"phase"`

	// ObservedResourceVersion is the resourceVersion of the overrides ConfigMap
	// this status was computed from, so a result is traceable to a specific
	// input version. Empty when no overrides ConfigMap exists.
	// +optional
	ObservedResourceVersion string `json:"observedResourceVersion,omitempty"`

	// Workloads carries the desired and applied hash for each overridden
	// workload.
	//
	// Both are per workload because contributors differ per workload: a
	// Site-wide desired hash would not be comparable to any of them whenever a
	// document targets more than one.
	// +optional
	// +listType=map
	// +listMapKey=kind
	// +listMapKey=name
	Workloads []OverriddenWorkload `json:"workloads,omitempty"`

	// Message explains a Degraded phase, naming the ConfigMap key and entry
	// index at fault. Empty otherwise.
	// +optional
	Message string `json:"message,omitempty"`
}

// OverriddenWorkload reports the override state of one workload.
type OverriddenWorkload struct {
	// Kind and Name identify the workload. Name alone is not unique, because a
	// Deployment and a DaemonSet may share one.
	Kind string `json:"kind"`
	Name string `json:"name"`

	// DesiredHash is computed by the operator from the observed ConfigMap.
	// AppliedHash is what the workload actually carries. They match when the
	// override is in effect and differ when it could not be applied.
	// +optional
	DesiredHash string `json:"desiredHash,omitempty"`
	// +optional
	AppliedHash string `json:"appliedHash,omitempty"`

	// VersionDrift is set when an override changed a container image, formatted
	// as `<container>=<image>`. Such a component is no longer version-matched to
	// the operator, and the pin survives operator upgrades, which makes it the
	// likeliest cause of an install behaving unlike its reported version.
	// +optional
	VersionDrift string `json:"versionDrift,omitempty"`

	// State is what happened to this workload's override in the last pass: one
	// of Applied, Pending, Withheld or Failed.
	//
	// The hashes alone cannot express it. A workload the operator declined to
	// write has no applied hash, and neither does one whose write was deferred
	// for a second, and neither does one whose merge failed; reading an empty
	// applied hash as "not applied" reported all three identically, and a
	// withheld workload appeared in status not at all.
	//
	// It may be empty when the operator that wrote this status predates the
	// field, or when a CRD older than the operator pruned it. Consumers should
	// fall back to comparing the hashes.
	// +optional
	State string `json:"state,omitempty"`
}

// ComponentEnabled reports whether a component spec enables a component.
// Components default to disabled unless explicitly enabled.
func ComponentEnabled(component *SiteComponentSpec) bool {
	return component != nil && component.Enabled != nil && *component.Enabled
}
