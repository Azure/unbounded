// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package confighash hashes the contents of a ConfigMap. unbounded-operator
// stamps the hash on a workload's pod template so that changing the ConfigMap
// rolls the workload, and records it to skip applies that would change
// nothing. Tests outside the operator use it to predict the stamped value.
package confighash

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"

	corev1 "k8s.io/api/core/v1"
)

// Sum hashes the complete ConfigMap payload, its Data and BinaryData. JSON
// provides a deterministic encoding for string-keyed maps, including binary
// values.
func Sum(config *corev1.ConfigMap) string {
	payload, err := json.Marshal(struct {
		Data       map[string]string `json:"data"`
		BinaryData map[string][]byte `json:"binaryData"`
	}{
		Data:       config.Data,
		BinaryData: config.BinaryData,
	})
	if err != nil {
		panic(fmt.Sprintf("encode ConfigMap payload: %v", err))
	}

	sum := sha256.Sum256(payload)

	return hex.EncodeToString(sum[:])
}
