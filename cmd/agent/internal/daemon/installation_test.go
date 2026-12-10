// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package daemon

import (
	"context"
	"path/filepath"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	ctrl "sigs.k8s.io/controller-runtime"

	"github.com/Azure/unbounded/cmd/agent/internal/installstate"
	shared "github.com/Azure/unbounded/pkg/agent/daemon"
	"github.com/Azure/unbounded/pkg/agent/registryauth"
)

func TestInstallationContentionPreventsControllerWork(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	store := installstate.NewStore(filepath.Join(dir, "state"), filepath.Join(dir, "lock"))
	lock, err := store.AcquireLock()
	require.NoError(t, err)
	t.Cleanup(func() { require.NoError(t, lock.Release()) })

	changes := registryauth.NewChanges()
	target := &machineOperationTarget{installation: store, log: discardLogger(), stackChanges: changes}
	// Nil clients, operation stores and node operators ensure contention returns
	// before discovery, status publication, binary staging or local mutation.
	for name, handler := range map[string]func(context.Context, shared.MachineOperationStore[int64], shared.MachineOperation) (ctrl.Result, error){
		"reboot":  target.reconcileNodeReboot,
		"upgrade": target.reconcileAgentUpgrade,
		"reset":   target.reconcileAgentReset,
	} {
		t.Run(name, func(t *testing.T) {
			result, err := handler(t.Context(), nil, shared.MachineOperation{})
			require.NoError(t, err)
			require.Positive(t, result.RequeueAfter)
		})
	}

	repave := &repaveReconciler{installation: store, log: discardLogger(), stackChanges: changes}
	result, err := repave.ReconcileRepave(t.Context(), "node-delete")
	require.NoError(t, err)
	require.Positive(t, result.RequeueAfter)
	require.Empty(t, changes, "lifecycle work that waits for the lock must not start a registry-auth pass")
}

// A registry-auth pass and the daemon's lifecycle work exclude each other
// through installation ownership, and a pass releases it when it ends.
func TestRegistryAuthLockSharesInstallationOwnership(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	store := installstate.NewStore(filepath.Join(dir, "state"), filepath.Join(dir, "lock"))
	lock := registryAuthLock(discardLogger(), store, 10*time.Millisecond)

	held, err := store.AcquireLock()
	require.NoError(t, err)

	_, err = lock(t.Context())
	require.ErrorIs(t, err, installstate.ErrLockHeld, "a pass must not run during lifecycle work")
	require.NoError(t, held.Release())

	unlock, err := lock(t.Context())
	require.NoError(t, err)

	repave := &repaveReconciler{installation: store, log: discardLogger()}
	result, err := repave.ReconcileRepave(t.Context(), "node-delete")
	require.NoError(t, err)
	require.Positive(t, result.RequeueAfter, "lifecycle work must wait for a pass")

	unlock()

	held, err = store.AcquireLock()
	require.NoError(t, err, "a pass must release installation ownership")
	require.NoError(t, held.Release())
}
