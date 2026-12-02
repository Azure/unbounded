// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package racer

import (
	"testing"

	"github.com/google/uuid"
	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"

	"github.com/Azure/unbounded/cmd/unbounded-operator/confighash"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
)

// oldTemplateData is a racer-settings payload earlier templates seeded: the
// keys of the template before the _PER_WORKER renames and of the one after.
func oldTemplateData() map[string]string {
	return map[string]string{
		"RACER_CONTROL_SEATS":                   "auto",
		"RACER_ENABLE_RDMA":                     "auto",
		"RACER_SHARES":                          "4",
		"RACER_METADATA_ENTRIES":                "4096",
		"RACER_DISK_PAGE_ENTRIES":               "65536",
		"RACER_CHECKPOINT_BYTES":                "67108864",
		"RACER_RETAINED_SEGMENT_PERCENT":        "50",
		"RACER_SLAB_BYTES":                      "1073741824",
		"RACER_SEGMENT_BYTES":                   "67108864",
		"RACER_FREE_SEGMENT_RESERVE":            "2",
		"RACER_SLAB_BYTES_PER_WORKER":           "4294967296",
		"RACER_FREE_SEGMENT_RESERVE_PER_WORKER": "2",
	}
}

// keptTemplateData is what migration leaves of oldTemplateData.
func keptTemplateData() map[string]string {
	return map[string]string{"RACER_CONTROL_SEATS": "auto", "RACER_ENABLE_RDMA": "auto"}
}

func TestMigrateRetiredSettings(t *testing.T) {
	in := oldTemplateData()
	out, changed := migrateRetiredSettings(in)
	require.True(t, changed)
	require.Equal(t, keptTemplateData(), out)
	require.Contains(t, in, "RACER_SLAB_BYTES", "input is not modified")
	require.NoError(t, validateDataplaneConfig(out))

	kept := map[string]string{"RACER_MAX_THREADS": "8", "OTHER": "x"}
	out, changed = migrateRetiredSettings(kept)
	require.False(t, changed)
	require.Equal(t, kept, out)

	out, changed = migrateRetiredSettings(nil)
	require.False(t, changed)
	require.Nil(t, out)
}

// Every retired key is dropped: none has a replacement any more.
func TestMigrateRetiredSettingsDropsEveryRetiredKey(t *testing.T) {
	retired := append([]string(nil), earlierRetiredSettings...)

	for name, setting := range dataplaneSettings {
		if setting.Retired {
			retired = append(retired, name)
		}
	}

	require.Contains(t, retired, "RACER_PLAINTEXT_BYTES_PER_WORKER")
	require.Contains(t, retired, "RACER_PEER_LISTEN")

	for _, key := range retired {
		out, changed := migrateRetiredSettings(map[string]string{key: "/x", "RACER_MAX_THREADS": "8"})
		require.True(t, changed, key)
		require.Equal(t, map[string]string{"RACER_MAX_THREADS": "8"}, out, key)
	}
}

func TestMigrateRetiredSettingsDropsWarmKeys(t *testing.T) {
	data := oldTemplateData()
	for key := range warmKeys() {
		data[key] = "30"
	}

	out, changed := migrateRetiredSettings(data)
	require.True(t, changed)
	require.Equal(t, keptTemplateData(), out)
}

func warmKeys() map[string]string {
	return map[string]string{
		"RACER_WARM_MAX_TTL_SECS":      "3600",
		"RACER_WARM_FILL_TIMEOUT_SECS": "300",
		"RACER_WARM_MAX_JOBS":          "4",
		"RACER_WARM_WINDOW_PAGES":      "16",
	}
}

// The peer port is fixed, so a leftover RACER_PEER_PORT is dropped too.
func TestPeerPortIsDropped(t *testing.T) {
	out, changed := migrateRetiredSettings(map[string]string{"RACER_PEER_PORT": "7000"})
	require.True(t, changed)
	require.Empty(t, out)
}

func TestRetiredSettingErrorSaysRetired(t *testing.T) {
	for _, key := range earlierRetiredSettings {
		err := validateDataplaneConfig(map[string]string{key: "12345"})
		require.ErrorContains(t, err, key+" is retired and has no effect")
	}
}

func TestMigrationPatchFoldsIntoRestamp(t *testing.T) {
	env := testEnv(t, cacheObject("cache"))
	initialize(t, env)

	config := &corev1.ConfigMap{}
	require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), config))

	config.Data = oldTemplateData()
	require.NoError(t, env.Client.Update(t.Context(), config))
	require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), config))

	// A restamp patch planned earlier in the pass from the same version.
	config.TypeMeta = metav1.TypeMeta{APIVersion: "v1", Kind: "ConfigMap"}
	restamped := config.DeepCopy()
	restamped.Annotations = map[string]string{"example.test/restamped": "true"}

	plan := component.NewPlan()
	plan.Add(component.Operation{Kind: component.OpMergePatch, Component: name, Base: component.ToUnstructured(config), Object: component.ToUnstructured(restamped)})

	_, err := planDataplaneConfig(t.Context(), env, plan)
	require.NoError(t, err)
	require.Len(t, plan.Operations, 1, "migration folds into the existing patch")

	persist(t, env, plan)
	require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), config))
	require.Equal(t, keptTemplateData(), config.Data)
	require.Equal(t, "true", config.Annotations["example.test/restamped"])
}

func TestExistingConfigWithOldDefaultsIsMigrated(t *testing.T) {
	env := testEnv(t, cacheObject("cache"))
	initialize(t, env)

	config := &corev1.ConfigMap{}
	require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), config))

	config.Data = oldTemplateData()
	require.NoError(t, env.Client.Update(t.Context(), config))

	persist(t, env, planPass(t, env))

	require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), config))
	require.Equal(t, keptTemplateData(), config.Data, "retired keys are dropped and settings survive")
	require.Equal(t, confighash.Sum(config), liveDataplane(t, env).Spec.Template.Annotations[dataplaneConfigHash])

	// A second pass is a no-op for the ConfigMap.
	second := planPass(t, env)
	for _, op := range second.Operations {
		require.False(t, op.Object.GetKind() == "ConfigMap" && op.Object.GetName() == dataplaneConfigName, "second pass touches %s with %v", dataplaneConfigName, op.Kind)
	}

	persist(t, env, second)
}

func TestDataplaneWaitsForConfigMigration(t *testing.T) {
	env := testEnv(t, cacheObject("cache"))
	initialize(t, env)

	config := &corev1.ConfigMap{}
	require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), config))

	config.Data = oldTemplateData()
	require.NoError(t, env.Client.Update(t.Context(), config))

	op := dataplaneOp(t, planPass(t, env))

	config.SetGroupVersionKind(corev1.SchemeGroupVersion.WithKind("ConfigMap"))
	require.Contains(t, op.DependsOn, component.RefOf(component.ToUnstructured(config)))
}

func TestExistingConfigWithWarmKeysIsMigrated(t *testing.T) {
	env := testEnv(t, cacheObject("cache"))
	initialize(t, env)

	config := &corev1.ConfigMap{}
	require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), config))

	config.Data = oldTemplateData()
	for key, value := range warmKeys() {
		config.Data[key] = value
	}

	require.NoError(t, env.Client.Update(t.Context(), config))

	persist(t, env, planPass(t, env))

	require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), config))

	for key := range warmKeys() {
		require.NotContains(t, config.Data, key)
	}
}

// Retired keys are dropped before validation, so only the kept settings
// are reported.
func TestExistingConfigWithRetiredKeysReportsOnlyKeptSettings(t *testing.T) {
	env := testEnv(t, cacheObject("cache"))
	initialize(t, env)

	config := &corev1.ConfigMap{}
	require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), config))

	config.Data = oldTemplateData()
	config.Data["RACER_PEER_PORT"] = "7000"
	config.Data["RACER_MAX_THREADS"] = "2"
	require.NoError(t, env.Client.Update(t.Context(), config))

	_, _, err := (Component{}).Plan(t.Context(), env, nil)
	require.ErrorContains(t, err, "RACER_MAX_THREADS")
	require.NotContains(t, err.Error(), "retired")
}

func TestRenamedConfigWithOldDefaultsIsMigrated(t *testing.T) {
	data := map[string]string{}
	for key, value := range oldTemplateData() {
		data[renamedKeyPrefix+key[len("RACER_"):]] = value
	}

	for key, value := range warmKeys() {
		data[renamedKeyPrefix+key[len("RACER_"):]] = value
	}

	data["RACER_DATAPLANE_MAX_THREADS"] = "8"

	ns := "custom-system"
	renamed := &corev1.ConfigMap{ObjectMeta: metav1.ObjectMeta{Name: renamedConfig, Namespace: ns, UID: types.UID(uuid.NewString()), Annotations: managed()}, Data: data}
	env := testEnv(t, renamed, cacheObject("cache"))
	initialize(t, env)

	config := &corev1.ConfigMap{}
	require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), config))

	want := keptTemplateData()
	want["RACER_MAX_THREADS"] = "8"
	require.Equal(t, want, config.Data, "settings carry over and retired keys are dropped")
}
