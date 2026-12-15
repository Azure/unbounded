// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"

// ClusterCachePrefill pins one distributed copy of a stable set of Azure block
// blobs on disk. Delete it to release its pins. Use a new path and prefill for
// a new dataset version.
// +kubebuilder:object:root=true
// +kubebuilder:resource:scope=Cluster
// +kubebuilder:subresource:status
// +kubebuilder:printcolumn:name="Cache",type=string,JSONPath=".spec.cacheName"
// +kubebuilder:printcolumn:name="Ready",type=string,JSONPath=`.status.conditions[?(@.type=="Ready")].status`
// +kubebuilder:printcolumn:name="Resident",type=integer,JSONPath=".status.residentBytes"
// +kubebuilder:printcolumn:name="Total",type=integer,JSONPath=".status.totalBytes"
// +kubebuilder:printcolumn:name="Capacity",type=integer,JSONPath=".status.cacheCapacityBytes"
type ClusterCachePrefill struct {
	metav1.TypeMeta   `json:",inline"`
	metav1.ObjectMeta `json:"metadata,omitempty"`
	Spec              ClusterCachePrefillSpec `json:"spec"`
	// +optional
	Status ClusterCachePrefillStatus `json:"status,omitempty,omitzero"`
}

// +kubebuilder:validation:XValidation:rule="self == oldSelf",message="create a new prefill to change the cache or prefixes"
type ClusterCachePrefillSpec struct {
	// CacheName references a ClusterCache with a native Azure Blob origin.
	// +kubebuilder:validation:MinLength=1
	// +kubebuilder:validation:MaxLength=82
	CacheName string `json:"cacheName"`
	// Prefixes are literal blob name prefixes relative to the container.
	// Overlapping matches count once.
	// +kubebuilder:validation:MinItems=1
	// +kubebuilder:validation:MaxItems=64
	// +kubebuilder:validation:items:MinLength=1
	// +kubebuilder:validation:items:MaxLength=1024
	Prefixes []string `json:"prefixes"`
}

type ClusterCachePrefillStatus struct {
	// CacheUID binds this prefill to one instance of the named cache.
	CacheUID string `json:"cacheUID,omitempty"`
	// CoordinatorPodUID and sequence fence progress to the assigned pool and routing snapshot.
	CoordinatorPodUID string `json:"coordinatorPodUID,omitempty"`
	Sequence          int64  `json:"sequence,omitempty"`
	// ManifestHash identifies the original set of names, ETags, and lengths across restarts.
	ManifestHash string `json:"manifestHash,omitempty"`
	// CacheCapacityBytes is the sum of the pool's reported disk capacities, shared across caches.
	CacheCapacityBytes int64 `json:"cacheCapacityBytes"`
	TotalBlobs         int64 `json:"totalBlobs"`
	ResidentBlobs      int64 `json:"residentBlobs"`
	TotalBytes         int64 `json:"totalBytes"`
	ResidentBytes      int64 `json:"residentBytes"`
	// Ready is true when all matching pages are pinned on their owners.
	// +listType=map
	// +listMapKey=type
	Conditions []metav1.Condition `json:"conditions,omitempty"`
}

// +kubebuilder:object:root=true
type ClusterCachePrefillList struct {
	metav1.TypeMeta `json:",inline"`
	metav1.ListMeta `json:"metadata,omitempty"`
	Items           []ClusterCachePrefill `json:"items"`
}
