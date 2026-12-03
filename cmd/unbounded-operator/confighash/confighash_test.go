// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package confighash

import (
	"testing"

	corev1 "k8s.io/api/core/v1"
)

func TestSumIncludesDataAndBinaryData(t *testing.T) {
	first := &corev1.ConfigMap{
		Data:       map[string]string{"b": "2", "a": "1"},
		BinaryData: map[string][]byte{"z": {3}, "x": {1, 2}},
	}
	orderedDifferently := &corev1.ConfigMap{
		Data:       map[string]string{"a": "1", "b": "2"},
		BinaryData: map[string][]byte{"x": {1, 2}, "z": {3}},
	}

	if Sum(first) != Sum(orderedDifferently) {
		t.Fatal("payload hash depends on map iteration order")
	}

	changedData := first.DeepCopy()
	changedData.Data["a"] = "changed"
	changedBinary := first.DeepCopy()
	changedBinary.BinaryData["x"] = []byte{2, 1}

	if Sum(first) == Sum(changedData) ||
		Sum(first) == Sum(changedBinary) {
		t.Fatal("payload hash did not include all Data and BinaryData")
	}
}
