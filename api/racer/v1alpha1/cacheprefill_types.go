// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"

// CachePrefill requests that objects matching one or more key prefixes in a
// ClusterCache be filled into the cache and kept resident until the
// CachePrefill is deleted. Its Kubernetes UID is its wire identity.
// Spec is immutable: matching objects are snapshotted once and pinned at those
// versions for the lifetime of the resource.
// +kubebuilder:object:root=true
// +kubebuilder:subresource:status
// +kubebuilder:resource:scope=Namespaced,shortName=cprefill
// +kubebuilder:validation:XValidation:rule="size(self.metadata.name) <= 253",message="metadata.name must be at most 253 characters"
// +kubebuilder:printcolumn:name="Cache",type="string",JSONPath=".spec.cache"
// +kubebuilder:printcolumn:name="Ready",type="string",JSONPath=".status.conditions[?(@.type=='Ready')].status"
// +kubebuilder:printcolumn:name="Resident",type="integer",JSONPath=".status.residentBytes"
// +kubebuilder:printcolumn:name="Total",type="integer",JSONPath=".status.totalBytes"
// +kubebuilder:printcolumn:name="Objects",type="integer",JSONPath=".status.objects"
// +kubebuilder:printcolumn:name="Age",type="date",JSONPath=".metadata.creationTimestamp"
type CachePrefill struct {
	metav1.TypeMeta   `json:",inline"`
	metav1.ObjectMeta `json:"metadata,omitempty"`

	// Spec selects the target ClusterCache and key prefixes to fill and pin.
	// +kubebuilder:validation:Required
	// +kubebuilder:validation:XValidation:rule="self == oldSelf",message="spec is immutable; create a new CachePrefill to change cache or prefixes"
	Spec CachePrefillSpec `json:"spec"`

	// Status reports residency progress and readiness for the prefill.
	// +optional
	Status CachePrefillStatus `json:"status,omitempty,omitzero"`
}

// CachePrefillSpec selects the target ClusterCache and object key prefixes to
// fill and keep resident.
type CachePrefillSpec struct {
	// Cache is the metadata.name of the target ClusterCache.
	// +kubebuilder:validation:Required
	// +kubebuilder:validation:MinLength=1
	// +kubebuilder:validation:MaxLength=82
	Cache string `json:"cache"`

	// Prefixes lists upstream object key prefixes to snapshot, fill, and pin in
	// the cache until this CachePrefill is deleted.
	// +kubebuilder:validation:Required
	// +kubebuilder:validation:MinItems=1
	// +kubebuilder:validation:MaxItems=64
	// +listType=set
	Prefixes []KeyPrefix `json:"prefixes"`
}

// KeyPrefix is a non-empty UTF-8 object key prefix of at most 1024 bytes.
// +kubebuilder:validation:MinLength=1
// +kubebuilder:validation:MaxLength=1024
// +kubebuilder:validation:XValidation:rule="size(bytes(self)) <= 1024",message="prefix must be at most 1024 UTF-8 bytes"
type KeyPrefix string

// CachePrefillStatus reports the snapshotted object set and pinned cache
// residency for a CachePrefill.
// +kubebuilder:validation:XValidation:rule="(has(self.residentBytes) ? self.residentBytes : 0) <= (has(self.totalBytes) ? self.totalBytes : 0)",message="residentBytes must not exceed totalBytes"
type CachePrefillStatus struct {
	// ObservedGeneration is the metadata.generation last observed by Racer.
	// +kubebuilder:validation:Minimum=0
	// +optional
	ObservedGeneration int64 `json:"observedGeneration,omitempty"`

	// Objects is the number of upstream objects matched in the prefix snapshot.
	// +kubebuilder:validation:Minimum=0
	// +optional
	Objects int64 `json:"objects,omitempty"`

	// TotalBytes is the total byte length across all snapshotted objects.
	// +kubebuilder:validation:Minimum=0
	// +optional
	TotalBytes int64 `json:"totalBytes,omitempty"`

	// ResidentBytes is the number of snapshotted bytes currently pinned and
	// resident on their owning nodes in the cache pool.
	// +kubebuilder:validation:Minimum=0
	// +optional
	ResidentBytes int64 `json:"residentBytes,omitempty"`

	// Conditions describes the current readiness state of the prefill.
	// +listType=map
	// +listMapKey=type
	// +kubebuilder:validation:MaxItems=8
	// +optional
	Conditions []metav1.Condition `json:"conditions,omitempty"`
}

const (
	// CachePrefillConditionReady is True when every snapshotted object under
	// spec.prefixes is pinned and resident in the target ClusterCache pool.
	CachePrefillConditionReady = "Ready"

	// CachePrefillReasonListing indicates prefix listing is in progress.
	CachePrefillReasonListing = "Listing"
	// CachePrefillReasonFilling indicates matched pages are being filled and pinned.
	CachePrefillReasonFilling = "Filling"
	// CachePrefillReasonResident indicates all matched objects are pinned and resident.
	CachePrefillReasonResident = "Resident"
	// CachePrefillReasonCacheNotFound indicates spec.cache does not match an active ClusterCache.
	CachePrefillReasonCacheNotFound = "CacheNotFound"
	// CachePrefillReasonUnsupportedCache indicates the target ClusterCache uses passthrough or has no listable origin.
	CachePrefillReasonUnsupportedCache = "UnsupportedCache"
	// CachePrefillReasonPoolEmpty indicates the target ClusterCache currently has no ready nodes in its pool.
	CachePrefillReasonPoolEmpty = "PoolEmpty"
	// CachePrefillReasonInsufficientCapacity indicates a shard reached its pinned segment limit.
	CachePrefillReasonInsufficientCapacity = "InsufficientCapacity"
	// CachePrefillReasonOriginObjectChanged indicates a snapshotted object disappeared or changed ETag before it could be filled.
	CachePrefillReasonOriginObjectChanged = "OriginObjectChanged"
	// CachePrefillReasonOriginError indicates listing or fetching from the upstream origin failed.
	CachePrefillReasonOriginError = "OriginError"
)

// +kubebuilder:object:root=true
type CachePrefillList struct {
	metav1.TypeMeta `json:",inline"`
	metav1.ListMeta `json:"metadata,omitempty"`
	Items           []CachePrefill `json:"items"`
}
