// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package machineops

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"slices"
	"sort"
	"strings"
	"sync"
	"time"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/util/retry"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/builder"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/controller"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/handler"
	"sigs.k8s.io/controller-runtime/pkg/predicate"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/metalman/internal/bootmedia"
	"github.com/Azure/unbounded/cmd/metalman/internal/netboot"
	"github.com/Azure/unbounded/cmd/metalman/internal/redfish"
)

const (
	siteLabel = "unbounded-cloud.io/site"

	reasonSucceeded                = "Succeeded"
	reasonInvalidTargetScope       = "InvalidTargetScope"
	reasonNoMatchingOwnedMachines  = "NoMatchingOwnedMachines"
	reasonMachineNotFound          = "MachineNotFound"
	reasonUnsupportedTarget        = "UnsupportedTarget"
	reasonTargetNoLongerOwned      = "TargetNoLongerOwned"
	reasonExecutionFailed          = "ExecutionFailed"
	reasonWaitingForOlderOperation = "WaitingForOlderOperation"
	reasonTimedOut                 = "TimedOut"
	reasonExperimentalModeDisabled = "ExperimentalModeDisabled"
)

// PowerClient is the Redfish power operation subset used by MachineOperation reconciliation.
type PowerClient interface {
	PowerState(ctx context.Context) (redfish.PowerState, error)
	Reset(ctx context.Context, resetType redfish.ResetType) error
	DisableBootOverride(ctx context.Context) error
	SetBootOverride(ctx context.Context, target redfish.BootTarget, enabled redfish.BootEnabled) error
	GetBootConfig(ctx context.Context) (redfish.BootConfig, error)
	SetStaticIPv4(ctx context.Context, config redfish.StaticIPv4Config) error
	SetHTTPBootOverride(ctx context.Context, bootURL string) error
	SetBIOSStaticIPv4(ctx context.Context, config redfish.StaticIPv4Config) error
	SetBIOSHTTPBootURI(ctx context.Context, bootURL string) error
}

// PowerClientFactory builds a PowerClient for a Machine.
type PowerClientFactory interface {
	ForMachine(ctx context.Context, machine *v1alpha3.Machine) (PowerClient, error)
}

// Reconciler reconciles metalman-owned host MachineOperations.
type Reconciler struct {
	client.Client
	APIReader client.Reader

	Site                  string
	PowerClients          PowerClientFactory
	BootMedia             bootmedia.Provider
	HTTPBootURL           func(*v1alpha3.Machine) (string, error)
	MaxConcurrentMachines int
	MaxAttempts           int32
	PollInterval          time.Duration
	PowerActionTimeout    time.Duration
	MediaInstallTimeout   time.Duration
	MediaBootTimeout      time.Duration
	Now                   func() metav1.Time

	// ExperimentalContainerIsolation enables the experimental container
	// isolation mode. When it is not set, a HostReplace of a Machine that
	// declares container fails before the host is touched.
	ExperimentalContainerIsolation bool
}

// +kubebuilder:rbac:groups=unbounded-cloud.io,resources=machineoperations,verbs=get;list;watch;delete;update;patch
// +kubebuilder:rbac:groups=unbounded-cloud.io,resources=machineoperations/finalizers,verbs=update
// +kubebuilder:rbac:groups=unbounded-cloud.io,resources=machineoperations/status,verbs=get;update;patch
// +kubebuilder:rbac:groups=unbounded-cloud.io,resources=machines,verbs=get;list;watch;update;patch
// +kubebuilder:rbac:groups=unbounded-cloud.io,resources=machines/status,verbs=get;update;patch
// +kubebuilder:rbac:groups="",resources=nodes,verbs=get;list

func (r *Reconciler) SetupWithManager(mgr ctrl.Manager) error {
	return ctrl.NewControllerManagedBy(mgr).
		Named("metalman-machineoperation").
		For(&v1alpha3.MachineOperation{}, builder.WithPredicates(predicate.Funcs{
			CreateFunc: func(e event.CreateEvent) bool {
				op, ok := e.Object.(*v1alpha3.MachineOperation)
				return ok && shouldReconcile(op)
			},
			UpdateFunc: func(e event.UpdateEvent) bool {
				op, ok := e.ObjectNew.(*v1alpha3.MachineOperation)
				return ok && shouldReconcile(op)
			},
			DeleteFunc: func(e event.DeleteEvent) bool { return false },
			GenericFunc: func(e event.GenericEvent) bool {
				op, ok := e.Object.(*v1alpha3.MachineOperation)
				return ok && shouldReconcile(op)
			},
		})).
		// The manager caches only this site's Machines, so a Machine that moves
		// into this site arrives as a create event. Its machineRef operations
		// change owner at that point, and the previous owner stops polling them.
		Watches(&v1alpha3.Machine{},
			handler.EnqueueRequestsFromMapFunc(r.operationsForMachine),
			builder.WithPredicates(predicate.Funcs{
				CreateFunc:  func(event.CreateEvent) bool { return true },
				UpdateFunc:  func(event.UpdateEvent) bool { return false },
				DeleteFunc:  func(event.DeleteEvent) bool { return false },
				GenericFunc: func(event.GenericEvent) bool { return false },
			})).
		WithOptions(controller.Options{MaxConcurrentReconciles: 1}).
		Complete(r)
}

// operationsForMachine returns the in-progress host operations that name obj
// in spec.machineRef, so the instance that now owns the Machine resumes them.
func (r *Reconciler) operationsForMachine(ctx context.Context, obj client.Object) []reconcile.Request {
	var ops v1alpha3.MachineOperationList
	if err := r.List(ctx, &ops); err != nil {
		slog.ErrorContext(ctx, "list MachineOperations for Machine", "machine", obj.GetName(), "error", err)
		return nil
	}

	var requests []reconcile.Request

	for i := range ops.Items {
		op := &ops.Items[i]
		if op.Spec.MachineRef != obj.GetName() || !isHostOperation(op.Spec.OperationKind) || op.Status.IsTerminal() {
			continue
		}

		requests = append(requests, reconcile.Request{NamespacedName: client.ObjectKeyFromObject(op)})
	}

	return requests
}

func shouldReconcile(op *v1alpha3.MachineOperation) bool {
	if op.Spec.OperationKind.IsAllocationOperation() {
		return false
	}

	if isHostOperation(op.Spec.OperationKind) {
		return true
	}

	return op.Status.IsTerminal() && op.Spec.TTLSecondsAfterFinished != nil && op.Status.CompletedAt != nil
}

func (r *Reconciler) Reconcile(ctx context.Context, req ctrl.Request) (ctrl.Result, error) {
	var op v1alpha3.MachineOperation
	if err := r.reader().Get(ctx, client.ObjectKey{Name: req.Name}, &op); err != nil {
		return ctrl.Result{}, client.IgnoreNotFound(err)
	}

	// HostAllocate and HostRelease act on a MachineAllocation. Metalman never
	// executes or deletes them.
	if op.Spec.OperationKind.IsAllocationOperation() {
		slog.DebugContext(ctx, "ignoring allocation operation", "machineOperation", op.Name, "operationKind", op.Spec.OperationKind)
		return ctrl.Result{}, nil
	}

	handled, failedCleanup, cleanupErr := r.reconcileMediaCleanup(ctx, &op)
	if handled {
		return ctrl.Result{RequeueAfter: r.pollInterval()}, cleanupErr
	}

	result, err := r.reconcileOperation(ctx, &op, failedCleanup)

	return result, errors.Join(cleanupErr, err)
}

func (r *Reconciler) reconcileOperation(ctx context.Context, op *v1alpha3.MachineOperation, failedCleanup map[string]struct{}) (ctrl.Result, error) {
	logger := slog.With("machineOperation", op.Name)

	if !op.DeletionTimestamp.IsZero() {
		return ctrl.Result{}, nil
	}

	if op.Status.IsTerminal() {
		return r.reconcileTerminal(ctx, op)
	}

	if !isHostOperation(op.Spec.OperationKind) {
		return ctrl.Result{}, nil
	}

	if owned, err := r.ownsOperation(ctx, op); err != nil {
		return ctrl.Result{}, err
	} else if !owned {
		logger.DebugContext(ctx, "operation is owned by another metalman site", "site", r.Site)
		return ctrl.Result{}, nil
	}

	if older, err := r.olderConflictingOperation(ctx, op); err != nil {
		return ctrl.Result{}, err
	} else if older != "" {
		message := fmt.Sprintf("waiting for older host operation %s", older)

		return ctrl.Result{RequeueAfter: r.pollInterval()}, r.updateOperationStatus(ctx, op.Name, func(latest *v1alpha3.MachineOperation) {
			latest.Status.Phase = v1alpha3.OperationPhasePending
			latest.Status.Message = message
		})
	}

	if len(op.Status.Targets) == 0 {
		owned, err := r.snapshotTargets(ctx, op)
		if err != nil {
			return ctrl.Result{}, err
		}

		if !owned {
			return ctrl.Result{}, nil
		}

		if err := r.reader().Get(ctx, client.ObjectKey{Name: op.Name}, op); err != nil {
			return ctrl.Result{}, client.IgnoreNotFound(err)
		}
	}

	if len(op.Status.Targets) == 0 {
		logger.DebugContext(ctx, "operation has no targets", "operation", op.Name)
		return ctrl.Result{}, nil
	}

	restoreHostReplaceTriggerConditions := op.Spec.OperationKind == v1alpha3.OperationHostReplace && hostReplaceTriggerConditionsMissing(op)

	changes, requeueAfter := r.advanceTargets(ctx, op, failedCleanup)
	if len(changes) > 0 || restoreHostReplaceTriggerConditions {
		if err := r.applyTargetChanges(ctx, op.Name, changes, restoreHostReplaceTriggerConditions); err != nil {
			return ctrl.Result{}, err
		}
	}

	if requeueAfter > 0 {
		return ctrl.Result{RequeueAfter: requeueAfter}, nil
	}

	return ctrl.Result{}, nil
}

func (r *Reconciler) snapshotTargets(ctx context.Context, op *v1alpha3.MachineOperation) (bool, error) {
	targets, err := r.resolveTargets(ctx, op)
	if err != nil {
		return true, r.finishOperation(ctx, op.Name, v1alpha3.OperationPhaseFailed, reasonForError(err), err.Error())
	}

	if len(targets) == 0 {
		if op.Spec.MachineRef != "" {
			return false, nil
		}

		return true, r.finishOperation(ctx, op.Name, v1alpha3.OperationPhaseFailed, reasonNoMatchingOwnedMachines, "no owned bare-metal Machines matched the operation target")
	}

	now := r.now()

	targetStatuses := make([]v1alpha3.MachineOperationTargetStatus, 0, len(targets))
	for _, machine := range targets {
		targetStatuses = append(targetStatuses, v1alpha3.MachineOperationTargetStatus{
			MachineRef:         machine.Name,
			Phase:              v1alpha3.OperationPhasePending,
			Message:            "target snapshotted",
			ObservedGeneration: machine.Generation,
		})
	}

	return true, r.updateOperationStatus(ctx, op.Name, func(latest *v1alpha3.MachineOperation) {
		latest.Status.Phase = v1alpha3.OperationPhaseInProgress
		latest.Status.Message = fmt.Sprintf("snapshotted %d target(s)", len(targetStatuses))
		latest.Status.StartedAt = &now
		latest.Status.Targets = targetStatuses
		setCompletedCondition(latest, metav1.ConditionFalse, "InProgress", latest.Status.Message)

		if op.Spec.OperationKind == v1alpha3.OperationHostReplace {
			setHostReplaceTriggerConditions(latest)
		}
	})
}

func (r *Reconciler) resolveTargets(ctx context.Context, op *v1alpha3.MachineOperation) ([]v1alpha3.Machine, error) {
	if op.Spec.MachineRef != "" {
		reader := r.APIReader
		if reader == nil {
			reader = r.Client
		}

		var machine v1alpha3.Machine
		if err := reader.Get(ctx, client.ObjectKey{Name: op.Spec.MachineRef}, &machine); err != nil {
			if apierrors.IsNotFound(err) {
				return nil, operationError{reason: reasonMachineNotFound, message: fmt.Sprintf("Machine %s not found", op.Spec.MachineRef)}
			}

			return nil, fmt.Errorf("get Machine %s: %w", op.Spec.MachineRef, err)
		}

		if !r.ownsMachine(&machine) {
			return nil, nil
		}

		if isExternalProviderMachine(&machine) {
			return nil, nil
		}

		if !isBareMetalRedfishMachine(&machine) {
			return nil, operationError{reason: reasonUnsupportedTarget, message: fmt.Sprintf("Machine %s is not a bare-metal Redfish target", machine.Name)}
		}

		return []v1alpha3.Machine{machine}, nil
	}

	if op.Spec.MachineSelector == nil {
		return nil, operationError{reason: reasonInvalidTargetScope, message: "spec.machineRef or spec.machineSelector is required"}
	}

	if err := r.validateSelectorScope(op.Spec.MachineSelector); err != nil {
		return nil, err
	}

	selector, err := metav1.LabelSelectorAsSelector(op.Spec.MachineSelector)
	if err != nil {
		return nil, operationError{reason: reasonInvalidTargetScope, message: fmt.Sprintf("invalid machineSelector: %v", err)}
	}

	var list v1alpha3.MachineList
	if err := r.List(ctx, &list, client.MatchingLabelsSelector{Selector: selector}); err != nil {
		return nil, fmt.Errorf("list Machines for selector: %w", err)
	}

	targets := make([]v1alpha3.Machine, 0, len(list.Items))
	for _, machine := range list.Items {
		if !r.ownsMachine(&machine) || !isBareMetalRedfishMachine(&machine) {
			continue
		}

		targets = append(targets, machine)
	}

	sort.Slice(targets, func(i, j int) bool { return targets[i].Name < targets[j].Name })

	return targets, nil
}

func (r *Reconciler) validateSelectorScope(selector *metav1.LabelSelector) error {
	if r.Site == "" {
		return operationError{reason: reasonInvalidTargetScope, message: "selector-based host operations require a non-empty metalman site"}
	}

	sites := selectorSites(selector)
	if len(sites) > 1 {
		return operationError{reason: reasonInvalidTargetScope, message: fmt.Sprintf("machineSelector names more than one %s: %s", siteLabel, strings.Join(sites, ", "))}
	}

	if len(sites) == 1 && sites[0] == r.Site {
		return nil
	}

	return operationError{reason: reasonInvalidTargetScope, message: fmt.Sprintf("machineSelector must include %s=%s", siteLabel, r.Site)}
}

// ownsOperation reports whether this metalman instance may write status for
// op. Operations that belong to a site are owned by exactly one instance:
//   - an operation with boot media is owned by the site that installed it;
//   - a machineRef operation is owned by the site of its Machine, read live;
//   - a selector operation is owned by the one site its selector names.
//
// No instance can own an operation that names no site, names more than one
// site, or targets a Machine that does not exist. Every instance fails such an
// operation, because the result is the same whichever instance writes it.
func (r *Reconciler) ownsOperation(ctx context.Context, op *v1alpha3.MachineOperation) (bool, error) {
	if sites := mediaSites(op); len(sites) > 0 {
		return slices.Contains(sites, r.Site), nil
	}

	if op.Spec.MachineRef != "" {
		var machine v1alpha3.Machine
		if err := r.reader().Get(ctx, client.ObjectKey{Name: op.Spec.MachineRef}, &machine); err != nil {
			if apierrors.IsNotFound(err) {
				return true, nil
			}

			return false, fmt.Errorf("get Machine %s for ownership: %w", op.Spec.MachineRef, err)
		}

		return r.ownsMachine(&machine), nil
	}

	if op.Spec.MachineSelector != nil {
		sites := selectorSites(op.Spec.MachineSelector)
		if len(sites) != 1 {
			return true, nil
		}

		return sites[0] == r.Site, nil
	}

	return true, nil
}

// selectorSites returns the sorted, distinct non-empty site names that
// selector requires, from matchLabels and from single-value In expressions.
// Other expressions do not name a site because they can match more than one.
func selectorSites(selector *metav1.LabelSelector) []string {
	var sites []string

	add := func(site string) {
		if site != "" && !slices.Contains(sites, site) {
			sites = append(sites, site)
		}
	}

	if site, ok := selector.MatchLabels[siteLabel]; ok {
		add(site)
	}

	for _, expr := range selector.MatchExpressions {
		if expr.Key == siteLabel && expr.Operator == metav1.LabelSelectorOpIn && len(expr.Values) == 1 {
			add(expr.Values[0])
		}
	}

	sort.Strings(sites)

	return sites
}

// mediaSites returns the distinct sites that installed boot media for op.
func mediaSites(op *v1alpha3.MachineOperation) []string {
	var sites []string

	for _, target := range op.Status.Targets {
		if target.BootMedia != nil && !slices.Contains(sites, target.BootMedia.Site) {
			sites = append(sites, target.BootMedia.Site)
		}
	}

	return sites
}

func (r *Reconciler) advanceTargets(ctx context.Context, op *v1alpha3.MachineOperation, failedCleanup map[string]struct{}) ([]targetChange, time.Duration) {
	maxConcurrent := r.maxConcurrentMachines()
	active := 0
	selected := make([]v1alpha3.MachineOperationTargetStatus, 0, maxConcurrent)

	for _, target := range op.Status.Targets {
		if target.Phase == v1alpha3.OperationPhaseInProgress {
			active++

			if _, failed := failedCleanup[target.MachineRef]; failed {
				continue
			}

			selected = append(selected, target)
		}
	}

	if active < maxConcurrent {
		for _, target := range op.Status.Targets {
			if target.Phase != "" && target.Phase != v1alpha3.OperationPhasePending {
				continue
			}

			if active >= maxConcurrent {
				break
			}

			if _, failed := failedCleanup[target.MachineRef]; failed {
				continue
			}

			target.Phase = v1alpha3.OperationPhaseInProgress
			selected = append(selected, target)
			active++
		}
	}

	if len(selected) == 0 {
		return []targetChange{{aggregateOnly: true}}, 0
	}

	changes := make([]targetChange, len(selected))

	var wg sync.WaitGroup
	for i, target := range selected {
		wg.Add(1)

		go func(i int, target v1alpha3.MachineOperationTargetStatus) {
			defer wg.Done()

			changes[i] = r.advanceTarget(ctx, op, target)
		}(i, target)
	}

	wg.Wait()

	requeue := r.pollInterval()

	return changes, requeue
}

func (r *Reconciler) advanceTarget(ctx context.Context, op *v1alpha3.MachineOperation, target v1alpha3.MachineOperationTargetStatus) targetChange {
	if target.BootMedia != nil && target.BootMedia.Site != r.Site {
		return targetChange{aggregateOnly: true}
	}

	now := r.now()
	if target.StartedAt == nil {
		target.StartedAt = &now
	}

	if target.BootMedia != nil {
		return r.advanceVirtualMedia(ctx, op, mediaMachine(target), target, now)
	}

	var machine v1alpha3.Machine
	if err := r.Get(ctx, client.ObjectKey{Name: target.MachineRef}, &machine); err != nil {
		if apierrors.IsNotFound(err) {
			return failTarget(target, reasonMachineNotFound, fmt.Sprintf("Machine %s not found", target.MachineRef), now)
		}

		return retryTarget(target, fmt.Errorf("get Machine %s: %w", target.MachineRef, err), now, r.maxAttempts())
	}

	if !r.ownsMachine(&machine) {
		return failTarget(target, reasonTargetNoLongerOwned, fmt.Sprintf("Machine %s is no longer owned by this metalman instance", machine.Name), now)
	}

	if !isBareMetalRedfishMachine(&machine) {
		return failTarget(target, reasonUnsupportedTarget, fmt.Sprintf("Machine %s is not a bare-metal Redfish target", machine.Name), now)
	}

	if op.Spec.OperationKind != v1alpha3.OperationHostReplace || target.ObservedGeneration == 0 {
		target.ObservedGeneration = machine.Generation
	}

	switch op.Spec.OperationKind {
	case v1alpha3.OperationHostPowerOff:
		return r.advancePowerOff(ctx, &machine, target, now)
	case v1alpha3.OperationHostPowerOn:
		return r.advancePowerOn(ctx, op, &machine, target, now)
	case v1alpha3.OperationHostHardReboot:
		return r.advanceReboot(ctx, op, &machine, target, now)
	case v1alpha3.OperationHostReplace:
		// Refuse before the first power action; a replace already under way
		// is left to finish or time out.
		if target.Stage == "" {
			if err := netboot.CheckIsolationEnabled(&machine, r.ExperimentalContainerIsolation); err != nil {
				return failTarget(target, reasonExperimentalModeDisabled, err.Error(), now)
			}
		}

		if machine.Spec.Netboot().TargetBootProtocol() == v1alpha3.PXEBootProtocolVirtualMedia {
			return r.advanceVirtualMedia(ctx, op, &machine, target, now)
		}

		return r.advanceReplace(ctx, op, &machine, target, now)
	default:
		return failTarget(target, reasonUnsupportedTarget, fmt.Sprintf("%s is not handled by metalman", op.Spec.OperationKind), now)
	}
}

func (r *Reconciler) advancePowerOff(ctx context.Context, machine *v1alpha3.Machine, target v1alpha3.MachineOperationTargetStatus, now metav1.Time) targetChange {
	pc, err := r.PowerClients.ForMachine(ctx, machine)
	if err != nil {
		return retryTarget(target, err, now, r.maxAttempts())
	}

	state, err := pc.PowerState(ctx)
	if err != nil {
		return retryTarget(target, err, now, r.maxAttempts())
	}

	if state == redfish.PowerOff {
		return completeTarget(target, "HostPowerOff completed", now)
	}

	if change, handled := r.waitForPowerAction(target, v1alpha3.OperationStageWaitingOff, "waiting for power off", "timed out waiting for power off", now); handled {
		return change
	}

	if err := pc.Reset(ctx, redfish.ResetForceOff); err != nil {
		return retryTarget(target, err, now, r.maxAttempts())
	}

	target.Stage = v1alpha3.OperationStageWaitingOff
	target.Attempts++
	target.LastAttemptAt = &now
	target.Message = "sent ForceOff"

	return targetChange{target: target}
}

func (r *Reconciler) advancePowerOn(ctx context.Context, op *v1alpha3.MachineOperation, machine *v1alpha3.Machine, target v1alpha3.MachineOperationTargetStatus, now metav1.Time) targetChange {
	pc, err := r.PowerClients.ForMachine(ctx, machine)
	if err != nil {
		return retryTarget(target, err, now, r.maxAttempts())
	}

	state, err := pc.PowerState(ctx)
	if err != nil {
		return retryTarget(target, err, now, r.maxAttempts())
	}

	if state == redfish.PowerOn {
		return completeTarget(target, "HostPowerOn completed", now)
	}

	if change, handled := r.waitForPowerAction(target, v1alpha3.OperationStageWaitingOn, "waiting for power on", "timed out waiting for power on", now); handled {
		return change
	}

	if err := disableBootOverride(ctx, pc, &target, op.Generation, now); err != nil {
		return retryTarget(target, err, now, r.maxAttempts())
	}

	if err := pc.Reset(ctx, redfish.ResetOn); err != nil {
		return retryTarget(target, err, now, r.maxAttempts())
	}

	target.Stage = v1alpha3.OperationStageWaitingOn
	target.Attempts++
	target.LastAttemptAt = &now
	target.Message = "sent On"

	return targetChange{target: target}
}

func (r *Reconciler) advanceReboot(ctx context.Context, op *v1alpha3.MachineOperation, machine *v1alpha3.Machine, target v1alpha3.MachineOperationTargetStatus, now metav1.Time) targetChange {
	pc, err := r.PowerClients.ForMachine(ctx, machine)
	if err != nil {
		return retryTarget(target, err, now, r.maxAttempts())
	}

	state, err := pc.PowerState(ctx)
	if err != nil {
		return retryTarget(target, err, now, r.maxAttempts())
	}

	switch target.Stage {
	case "", v1alpha3.OperationStagePoweringOff, v1alpha3.OperationStageWaitingOff:
		if state == redfish.PowerOff {
			target.Stage = v1alpha3.OperationStagePoweringOn
			return targetChange{target: target}
		}

		if change, handled := r.waitForPowerAction(target, v1alpha3.OperationStageWaitingOff, "waiting for power off", "timed out waiting for reboot power off", now); handled {
			return change
		}

		if err := pc.Reset(ctx, redfish.ResetForceOff); err != nil {
			return retryTarget(target, err, now, r.maxAttempts())
		}

		target.Stage = v1alpha3.OperationStageWaitingOff
		target.Attempts++
		target.LastAttemptAt = &now
		target.Message = "sent ForceOff"

		return targetChange{target: target}

	case v1alpha3.OperationStagePoweringOn, v1alpha3.OperationStageWaitingOn:
		if state == redfish.PowerOn {
			return completeTarget(target, "HostHardReboot completed", now)
		}

		if change, handled := r.waitForPowerAction(target, v1alpha3.OperationStageWaitingOn, "waiting for power on", "timed out waiting for reboot power on", now); handled {
			return change
		}

		if err := disableBootOverride(ctx, pc, &target, op.Generation, now); err != nil {
			return retryTarget(target, err, now, r.maxAttempts())
		}

		if err := pc.Reset(ctx, redfish.ResetOn); err != nil {
			return retryTarget(target, err, now, r.maxAttempts())
		}

		target.Stage = v1alpha3.OperationStageWaitingOn
		target.Attempts++
		target.LastAttemptAt = &now
		target.Message = "sent On"

		return targetChange{target: target}

	default:
		return failTarget(target, reasonExecutionFailed, fmt.Sprintf("unknown stage %s", target.Stage), now)
	}
}

// disableBootOverride clears the Redfish boot source override so the next boot
// follows the firmware boot order. Callers clear it only while the host is off,
// right before sending On: some BMCs, such as HPE iLO, reject boot changes
// while the host is in POST, and the override only matters for the next boot.
func disableBootOverride(ctx context.Context, pc PowerClient, target *v1alpha3.MachineOperationTargetStatus, observedGeneration int64, now metav1.Time) error {
	if apimeta.IsStatusConditionTrue(target.Conditions, v1alpha3.MachineOperationTargetConditionRedfishDisableBootOverrideUnsupported) {
		return pc.SetBootOverride(ctx, redfish.BootTargetHdd, redfish.BootContinuous)
	}

	if err := pc.DisableBootOverride(ctx); err != nil {
		if !errors.Is(err, redfish.ErrUnsupported) {
			return err
		}

		apimeta.SetStatusCondition(&target.Conditions, metav1.Condition{
			Type:               v1alpha3.MachineOperationTargetConditionRedfishDisableBootOverrideUnsupported,
			Status:             metav1.ConditionTrue,
			Reason:             "Unsupported",
			Message:            "BMC does not support disabling Redfish boot override; falling back to Hdd/Continuous",
			ObservedGeneration: observedGeneration,
			LastTransitionTime: now,
		})

		return pc.SetBootOverride(ctx, redfish.BootTargetHdd, redfish.BootContinuous)
	}

	return nil
}

func (r *Reconciler) waitForPowerAction(target v1alpha3.MachineOperationTargetStatus, stage v1alpha3.OperationStage, waitingMessage, timeoutMessage string, now metav1.Time) (targetChange, bool) {
	if target.Stage != stage || target.LastAttemptAt == nil {
		return targetChange{}, false
	}

	if now.Sub(target.LastAttemptAt.Time) < r.powerActionTimeout() {
		target.Message = waitingMessage
		return targetChange{target: target}, true
	}

	if target.Attempts >= r.maxAttempts() {
		return failTarget(target, reasonExecutionFailed, fmt.Sprintf("%s after %d attempts", timeoutMessage, target.Attempts), now), true
	}

	return targetChange{}, false
}

func (r *Reconciler) advanceReplace(ctx context.Context, op *v1alpha3.MachineOperation, machine *v1alpha3.Machine, target v1alpha3.MachineOperationTargetStatus, now metav1.Time) targetChange {
	if !apimeta.IsStatusConditionTrue(op.Status.Conditions, v1alpha3.MachineOperationConditionBootImageWritten) {
		return r.waitForRepaveBoot(ctx, machine, target, now)
	}

	timeout := machine.Spec.Netboot().TargetCloudInitTimeout()
	handoff := pxeRebootHandoff(op.Status.Conditions, target)

	if change, done := cloudInitReplaceStatus(op.Status.Conditions, target, timeout, now); done {
		if change.target.Phase == v1alpha3.OperationPhaseFailed || !rebootHandoffExpired(handoff, timeout, now) {
			return change
		}

		return failTarget(change.target, reasonTimedOut, fmt.Sprintf("cloud-init did not complete within %s", timeout), now)
	}

	nodeName := machine.NodeName()

	var node corev1.Node
	if err := r.Get(ctx, client.ObjectKey{Name: nodeName}, &node); err != nil {
		if apierrors.IsNotFound(err) {
			if rebootHandoffExpired(handoff, timeout, now) {
				return failTarget(target, reasonTimedOut, fmt.Sprintf("Node %s did not register within %s", nodeName, timeout), now)
			}

			target.Stage = v1alpha3.OperationStageWaitingNode
			target.Message = fmt.Sprintf("waiting for Node %s to exist", nodeName)

			return targetChange{target: target}
		}

		return targetChange{target: target, err: fmt.Errorf("get Node %s: %w", nodeName, err)}
	}

	return completeTarget(target, "HostReplace completed", now)
}

func (r *Reconciler) configureRepaveBoot(ctx context.Context, pc PowerClient, machine *v1alpha3.Machine) error {
	if machine.Spec.Netboot().TargetBootProtocol() == v1alpha3.PXEBootProtocolHTTP {
		bootURL, staticConfig, err := r.httpBootConfig(machine)
		if err != nil {
			return err
		}

		if err := setHTTPBootOverride(ctx, pc, bootURL, staticConfig); err != nil {
			return err
		}
	} else if err := pc.SetBootOverride(ctx, redfish.BootTargetPxe, redfish.BootContinuous); err != nil {
		return err
	}

	return nil
}

func (r *Reconciler) httpBootConfig(machine *v1alpha3.Machine) (string, redfish.StaticIPv4Config, error) {
	if r.HTTPBootURL == nil {
		return "", redfish.StaticIPv4Config{}, fmt.Errorf("HTTP boot URL resolver is not configured")
	}

	bootURL, err := r.HTTPBootURL(machine)
	if err != nil {
		return "", redfish.StaticIPv4Config{}, err
	}

	staticConfig, err := httpBootStaticNetworkConfig(machine)
	if err != nil {
		return "", redfish.StaticIPv4Config{}, err
	}

	return bootURL, staticConfig, nil
}

func httpBootStaticNetworkConfig(machine *v1alpha3.Machine) (redfish.StaticIPv4Config, error) {
	if machine.Spec.Netboot() == nil || len(machine.Spec.Netboot().DHCPLeases) == 0 {
		return redfish.StaticIPv4Config{}, fmt.Errorf("HTTP boot requires at least one static lease in spec.host.netboot.dhcpLeases")
	}

	lease := machine.Spec.Netboot().DHCPLeases[0]
	config := redfish.StaticIPv4Config{
		MAC:        lease.MAC,
		Address:    lease.IPv4,
		SubnetMask: lease.SubnetMask,
		Gateway:    lease.Gateway,
		DNS:        lease.DNS,
	}

	if _, err := net.ParseMAC(config.MAC); err != nil {
		return redfish.StaticIPv4Config{}, fmt.Errorf("invalid HTTP boot MAC address %q: %w", config.MAC, err)
	}

	if err := redfish.ValidateStaticIPv4Config(config); err != nil {
		return redfish.StaticIPv4Config{}, err
	}

	return config, nil
}

func setHTTPBootOverride(ctx context.Context, pc PowerClient, bootURL string, staticConfig redfish.StaticIPv4Config) error {
	config, err := pc.GetBootConfig(ctx)
	if err != nil {
		return err
	}

	if !config.HasHTTPBootURI {
		return setBIOSHTTPBootOverride(ctx, pc, bootURL, staticConfig)
	}

	if err := pc.SetStaticIPv4(ctx, staticConfig); err != nil {
		if !errors.Is(err, redfish.ErrUnsupported) {
			return err
		}

		return setBIOSHTTPBootOverride(ctx, pc, bootURL, staticConfig)
	}

	if err := pc.SetHTTPBootOverride(ctx, bootURL); err != nil {
		if !errors.Is(err, redfish.ErrUnsupported) {
			return err
		}

		return setBIOSHTTPBootOverride(ctx, pc, bootURL, staticConfig)
	}

	// Some BMCs expose both locations but boot from the vendor BIOS setting.
	if err := pc.SetBIOSStaticIPv4(ctx, staticConfig); err != nil && !errors.Is(err, redfish.ErrUnsupported) {
		return err
	}

	if err := pc.SetBIOSHTTPBootURI(ctx, bootURL); err != nil && !errors.Is(err, redfish.ErrUnsupported) {
		return err
	}

	return nil
}

func setBIOSHTTPBootOverride(ctx context.Context, pc PowerClient, bootURL string, staticConfig redfish.StaticIPv4Config) error {
	if err := pc.SetBIOSStaticIPv4(ctx, staticConfig); err != nil {
		return err
	}

	if err := pc.SetBIOSHTTPBootURI(ctx, bootURL); err != nil {
		return err
	}

	return pc.SetBootOverride(ctx, redfish.BootTargetUefiHTTP, redfish.BootOnce)
}

func (r *Reconciler) waitForRepaveBoot(ctx context.Context, machine *v1alpha3.Machine, target v1alpha3.MachineOperationTargetStatus, now metav1.Time) targetChange {
	if target.Stage == v1alpha3.OperationStageWaitingRepave && target.LastAttemptAt != nil && now.Sub(target.LastAttemptAt.Time) < r.powerActionTimeout() {
		target.Message = "waiting for PXE installer to write the boot image"

		return targetChange{target: target}
	}

	if machine.Spec.Netboot().TargetBootProtocol() == v1alpha3.PXEBootProtocolHTTP {
		if _, _, err := r.httpBootConfig(machine); err != nil {
			if errors.Is(err, netboot.ErrNotYetDownloaded) {
				target.Message = "waiting for OCI image to become available"

				return targetChange{target: target}
			}

			return retryTarget(target, err, now, r.maxAttempts())
		}
	}

	pc, err := r.PowerClients.ForMachine(ctx, machine)
	if err != nil {
		return repavePowerError(target, err)
	}

	state, err := pc.PowerState(ctx)
	if err != nil {
		return repavePowerError(target, err)
	}

	if target.Stage == v1alpha3.OperationStagePoweringOn && target.LastAttemptAt != nil {
		if state == redfish.PowerOn {
			return repaveBootRequested(target, now)
		}

		if now.Sub(target.LastAttemptAt.Time) < r.powerActionTimeout() {
			if state == redfish.PowerOff {
				return requestRepavePowerOn(ctx, pc, target, now)
			}

			target.Message = "waiting for power on before PXE repave"

			return targetChange{target: target}
		}

		// An expired power-on falls back to the normal repave flow below.
	}

	// Readiness must be checked before an expired repave attempt can fail.
	if target.Stage == v1alpha3.OperationStageWaitingRepave && target.LastAttemptAt != nil && target.Attempts >= r.maxAttempts() {
		return failTarget(target, reasonExecutionFailed, fmt.Sprintf("timed out waiting for PXE repave after %d attempts", target.Attempts), now)
	}

	waitingTarget := target
	if target.Stage == v1alpha3.OperationStageWaitingRepave && target.LastAttemptAt != nil {
		target.Stage = v1alpha3.OperationStagePoweringOff
		target.LastAttemptAt = nil
	}

	if state != redfish.PowerOff {
		if target.Stage == v1alpha3.OperationStageWaitingOff && target.LastAttemptAt != nil {
			if now.Sub(target.LastAttemptAt.Time) < r.powerActionTimeout() {
				target.Message = "waiting for power off before configuring repave boot"

				return targetChange{target: target}
			}
		}

		if err := pc.Reset(ctx, redfish.ResetForceOff); err != nil {
			return repavePowerError(waitingTarget, err)
		}

		target.Stage = v1alpha3.OperationStageWaitingOff
		target.LastAttemptAt = &now
		target.Message = "sent ForceOff before configuring repave boot"

		return targetChange{target: target}
	}

	if err := r.configureRepaveBoot(ctx, pc, machine); err != nil {
		if errors.Is(err, redfish.ErrNotReady) {
			return repavePowerError(waitingTarget, err)
		}

		return retryTarget(target, err, now, r.maxAttempts())
	}

	return requestRepavePowerOn(ctx, pc, waitingTarget, now)
}

func requestRepavePowerOn(ctx context.Context, pc PowerClient, target v1alpha3.MachineOperationTargetStatus, now metav1.Time) targetChange {
	if err := pc.Reset(ctx, redfish.ResetOn); err != nil {
		if errors.Is(err, redfish.ErrNotReady) {
			if target.Stage != v1alpha3.OperationStagePoweringOn || target.LastAttemptAt == nil {
				target.LastAttemptAt = &now
			}

			target.Stage = v1alpha3.OperationStagePoweringOn
			target.Message = fmt.Sprintf("waiting for power on before PXE repave: %v", err)

			return targetChange{target: target}
		}

		return repavePowerError(target, err)
	}

	return repaveBootRequested(target, now)
}

func repaveBootRequested(target v1alpha3.MachineOperationTargetStatus, now metav1.Time) targetChange {
	target.Stage = v1alpha3.OperationStageWaitingRepave
	target.Attempts++
	target.LastAttemptAt = &now
	target.Message = "requested PXE repave boot"

	return targetChange{target: target}
}

func repavePowerError(target v1alpha3.MachineOperationTargetStatus, err error) targetChange {
	if errors.Is(err, redfish.ErrNotReady) {
		target.Message = err.Error()

		return targetChange{target: target}
	}

	return targetChange{target: target, err: err}
}

func cloudInitReplaceStatus(conditions []metav1.Condition, target v1alpha3.MachineOperationTargetStatus, timeout time.Duration, now metav1.Time) (targetChange, bool) {
	cond := apimeta.FindStatusCondition(conditions, v1alpha3.MachineOperationConditionCloudInitDone)
	if cond != nil {
		switch cond.Status {
		case metav1.ConditionTrue:
			return targetChange{}, false
		case metav1.ConditionFalse:
			if cond.Reason == "Failed" {
				return failTarget(target, reasonExecutionFailed, cond.Message, now), true
			}

			if !cond.LastTransitionTime.IsZero() && now.Sub(cond.LastTransitionTime.Time) >= timeout {
				return failTarget(target, reasonTimedOut, fmt.Sprintf("cloud-init did not complete within %s", timeout), now), true
			}
		}
	}

	target.Stage = v1alpha3.OperationStageWaitingCloudInit
	target.Message = "waiting for first-boot cloud-init to complete"

	return targetChange{target: target}, true
}

// pxeRebootHandoff returns when a PXE or HTTP HostReplace handed the host from
// the installer to the installed system. The boot image write is the last
// installer milestone, so its condition transition is the reboot handoff; the
// firmware POST and cloud-init run after it. When that transition is missing,
// the cloud-init transition is the next best bound, and the target start time
// is the last resort, so a missing or synthetic condition cannot wait forever.
func pxeRebootHandoff(conditions []metav1.Condition, target v1alpha3.MachineOperationTargetStatus) metav1.Time {
	if cond := apimeta.FindStatusCondition(conditions, v1alpha3.MachineOperationConditionBootImageWritten); cond != nil && !cond.LastTransitionTime.IsZero() {
		return cond.LastTransitionTime
	}

	if cond := apimeta.FindStatusCondition(conditions, v1alpha3.MachineOperationConditionCloudInitDone); cond != nil && !cond.LastTransitionTime.IsZero() {
		return cond.LastTransitionTime
	}

	if target.StartedAt != nil {
		return *target.StartedAt
	}

	return metav1.Time{}
}

// rebootHandoffExpired reports whether timeout has elapsed since handoff. An
// unknown handoff time does not expire: there is nothing to measure from.
func rebootHandoffExpired(handoff metav1.Time, timeout time.Duration, now metav1.Time) bool {
	return !handoff.IsZero() && now.Sub(handoff.Time) >= timeout
}

func (r *Reconciler) applyTargetChanges(ctx context.Context, opName string, changes []targetChange, restoreHostReplaceTriggerConditions bool) error {
	for _, change := range changes {
		if change.err != nil {
			return change.err
		}
	}

	return r.updateOperationStatus(ctx, opName, func(latest *v1alpha3.MachineOperation) {
		byName := map[string]v1alpha3.MachineOperationTargetStatus{}

		for _, change := range changes {
			if change.aggregateOnly || change.target.MachineRef == "" {
				continue
			}

			byName[change.target.MachineRef] = change.target
		}

		for i, target := range latest.Status.Targets {
			if updated, ok := byName[target.MachineRef]; ok {
				mergeMediaCallbacks(&updated, target)
				latest.Status.Targets[i] = updated
			}
		}

		if restoreHostReplaceTriggerConditions {
			setHostReplaceTriggerConditions(latest)
		}

		r.aggregateStatus(latest)
	})
}

func (r *Reconciler) aggregateStatus(op *v1alpha3.MachineOperation) {
	if len(op.Status.Targets) == 0 {
		return
	}

	var complete, failed, inProgress, pending int

	for _, target := range op.Status.Targets {
		switch target.Phase {
		case v1alpha3.OperationPhaseComplete:
			complete++
		case v1alpha3.OperationPhaseFailed:
			failed++
		case v1alpha3.OperationPhaseInProgress:
			inProgress++
		default:
			pending++
		}
	}

	message := fmt.Sprintf("targets complete=%d failed=%d inProgress=%d pending=%d", complete, failed, inProgress, pending)
	op.Status.Message = message

	if complete+failed == len(op.Status.Targets) {
		now := r.now()

		op.Status.CompletedAt = &now
		if failed > 0 {
			op.Status.Phase = v1alpha3.OperationPhaseFailed
			setCompletedCondition(op, metav1.ConditionFalse, "TargetFailed", message)

			return
		}

		op.Status.Phase = v1alpha3.OperationPhaseComplete
		setObservedMachineGeneration(op)
		setCompletedCondition(op, metav1.ConditionTrue, reasonSucceeded, message)

		return
	}

	op.Status.Phase = v1alpha3.OperationPhaseInProgress
	setCompletedCondition(op, metav1.ConditionFalse, "InProgress", message)
}

// setObservedMachineGeneration records the generation of the Machine a
// completed machineRef operation acted on. Selector operations act on several
// Machines, so only their per-target observedGeneration is set.
func setObservedMachineGeneration(op *v1alpha3.MachineOperation) {
	if op.Spec.MachineRef == "" {
		return
	}

	for _, target := range op.Status.Targets {
		if target.MachineRef == op.Spec.MachineRef && target.ObservedGeneration > 0 {
			op.Status.ObservedMachineGeneration = target.ObservedGeneration
			return
		}
	}
}

func (r *Reconciler) olderConflictingOperation(ctx context.Context, op *v1alpha3.MachineOperation) (string, error) {
	opKeys, err := r.operationConflictKeys(ctx, op)
	if err != nil {
		return "", err
	}

	if len(opKeys) == 0 {
		return "", nil
	}

	var list v1alpha3.MachineOperationList
	if err := r.reader().List(ctx, &list); err != nil {
		return "", fmt.Errorf("list MachineOperations: %w", err)
	}

	candidates := make([]v1alpha3.MachineOperation, 0, len(list.Items))

	for _, candidate := range list.Items {
		if candidate.Name == op.Name || (candidate.Status.IsTerminal() && !hasOutstandingMedia(&candidate)) || !isHostOperation(candidate.Spec.OperationKind) {
			continue
		}

		if !conflictingOperationBefore(&candidate, op) {
			continue
		}

		candidates = append(candidates, candidate)
	}

	sort.Slice(candidates, func(i, j int) bool { return conflictingOperationBefore(&candidates[i], &candidates[j]) })

	for _, candidate := range candidates {
		candidateKeys, err := r.operationConflictKeys(ctx, &candidate)
		if err != nil {
			return "", err
		}

		if conflictSetsOverlap(opKeys, candidateKeys) {
			return candidate.Name, nil
		}
	}

	return "", nil
}

func (r *Reconciler) operationConflictKeys(ctx context.Context, op *v1alpha3.MachineOperation) (map[string]struct{}, error) {
	keys := map[string]struct{}{}

	if len(op.Status.Targets) > 0 {
		for _, target := range op.Status.Targets {
			if isTerminalTarget(target) && !outstandingMedia(target) {
				continue
			}

			if outstandingMedia(target) {
				addMachineConflictKeys(keys, mediaMachine(target))
			}

			if err := r.addTargetConflictKeys(ctx, keys, target.MachineRef); err != nil {
				return nil, err
			}
		}

		return keys, nil
	}

	targets, err := r.resolveTargets(ctx, op)
	if err != nil {
		var opErr operationError
		if errors.As(err, &opErr) {
			return keys, nil
		}

		return nil, err
	}

	for i := range targets {
		addMachineConflictKeys(keys, &targets[i])
	}

	return keys, nil
}

func (r *Reconciler) addTargetConflictKeys(ctx context.Context, keys map[string]struct{}, machineName string) error {
	if machineName == "" {
		return nil
	}

	keys["machine:"+machineName] = struct{}{}

	var machine v1alpha3.Machine
	if err := r.Get(ctx, client.ObjectKey{Name: machineName}, &machine); err != nil {
		if apierrors.IsNotFound(err) {
			return nil
		}

		return fmt.Errorf("get Machine %s for operation conflict detection: %w", machineName, err)
	}

	if !r.ownsMachine(&machine) {
		delete(keys, "machine:"+machineName)

		return nil
	}

	addMachineConflictKeys(keys, &machine)

	return nil
}

func addMachineConflictKeys(keys map[string]struct{}, machine *v1alpha3.Machine) {
	keys["machine:"+machine.Name] = struct{}{}

	if machine.Spec.Netboot() == nil || machine.Spec.Netboot().Redfish == nil || machine.Spec.Netboot().Redfish.URL == "" {
		return
	}

	keys["redfish:"+normalizeRedfishURL(machine.Spec.Netboot().Redfish.URL)] = struct{}{}
}

func isTerminalTarget(target v1alpha3.MachineOperationTargetStatus) bool {
	return target.Phase == v1alpha3.OperationPhaseComplete || target.Phase == v1alpha3.OperationPhaseFailed
}

func conflictSetsOverlap(a, b map[string]struct{}) bool {
	if len(a) > len(b) {
		a, b = b, a
	}

	for key := range a {
		if _, ok := b[key]; ok {
			return true
		}
	}

	return false
}

func normalizeRedfishURL(raw string) string {
	return strings.TrimRight(raw, "/")
}

func conflictingOperationBefore(a, b *v1alpha3.MachineOperation) bool {
	aRetainsMedia, bRetainsMedia := hasOutstandingMedia(a), hasOutstandingMedia(b)
	if aRetainsMedia != bRetainsMedia {
		return aRetainsMedia
	}

	return operationBefore(a, b)
}

func operationBefore(a, b *v1alpha3.MachineOperation) bool {
	if !a.CreationTimestamp.Equal(&b.CreationTimestamp) {
		return a.CreationTimestamp.Before(&b.CreationTimestamp)
	}

	return a.Name < b.Name
}

func (r *Reconciler) reconcileTerminal(ctx context.Context, op *v1alpha3.MachineOperation) (ctrl.Result, error) {
	if op.Spec.TTLSecondsAfterFinished == nil || op.Status.CompletedAt == nil {
		return ctrl.Result{}, nil
	}

	deadline := op.Status.CompletedAt.Add(time.Duration(*op.Spec.TTLSecondsAfterFinished) * time.Second)

	now := r.now().Time
	if now.Before(deadline) {
		return ctrl.Result{RequeueAfter: deadline.Sub(now)}, nil
	}

	if err := r.Delete(ctx, op); err != nil {
		return ctrl.Result{}, client.IgnoreNotFound(err)
	}

	return ctrl.Result{}, nil
}

func (r *Reconciler) updateOperationStatus(ctx context.Context, name string, mutate func(*v1alpha3.MachineOperation)) error {
	return retry.RetryOnConflict(retry.DefaultRetry, func() error {
		var latest v1alpha3.MachineOperation
		if err := r.reader().Get(ctx, client.ObjectKey{Name: name}, &latest); err != nil {
			return err
		}

		mutate(&latest)

		return r.Status().Update(ctx, &latest)
	})
}

func (r *Reconciler) finishOperation(ctx context.Context, name string, phase v1alpha3.OperationPhase, reason, message string) error {
	now := r.now()

	return r.updateOperationStatus(ctx, name, func(latest *v1alpha3.MachineOperation) {
		if latest.Status.StartedAt == nil {
			latest.Status.StartedAt = &now
		}

		latest.Status.Phase = phase
		latest.Status.Message = message
		latest.Status.CompletedAt = &now

		conditionStatus := metav1.ConditionTrue
		if phase == v1alpha3.OperationPhaseFailed {
			conditionStatus = metav1.ConditionFalse
		}

		setCompletedCondition(latest, conditionStatus, reason, message)
	})
}

func setCompletedCondition(op *v1alpha3.MachineOperation, status metav1.ConditionStatus, reason, message string) {
	apimeta.SetStatusCondition(&op.Status.Conditions, metav1.Condition{
		Type:               v1alpha3.MachineOperationConditionCompleted,
		Status:             status,
		Reason:             reason,
		Message:            message,
		ObservedGeneration: op.Generation,
	})
}

func hostReplaceTriggerConditionsMissing(op *v1alpha3.MachineOperation) bool {
	return apimeta.FindStatusCondition(op.Status.Conditions, v1alpha3.MachineOperationConditionBootLoaderDownloaded) == nil ||
		apimeta.FindStatusCondition(op.Status.Conditions, v1alpha3.MachineOperationConditionBootImageWritten) == nil ||
		apimeta.FindStatusCondition(op.Status.Conditions, v1alpha3.MachineOperationConditionCloudInitDone) == nil
}

func setHostReplaceTriggerConditions(op *v1alpha3.MachineOperation) {
	setConditionIfMissing(op, v1alpha3.MachineOperationConditionBootLoaderDownloaded, "Pending", "waiting for initial boot loader download")
	setConditionIfMissing(op, v1alpha3.MachineOperationConditionBootImageWritten, "Pending", "waiting for PXE installer to finish writing the boot image")
	setConditionIfMissing(op, v1alpha3.MachineOperationConditionCloudInitDone, "Pending", "waiting for first-boot cloud-init to complete")
}

func setConditionIfMissing(op *v1alpha3.MachineOperation, conditionType, reason, message string) {
	if apimeta.FindStatusCondition(op.Status.Conditions, conditionType) != nil {
		return
	}

	apimeta.SetStatusCondition(&op.Status.Conditions, metav1.Condition{
		Type:               conditionType,
		Status:             metav1.ConditionUnknown,
		Reason:             reason,
		Message:            message,
		ObservedGeneration: op.Generation,
	})
}

func (r *Reconciler) ownsMachine(machine *v1alpha3.Machine) bool {
	if r.Site == "" {
		_, ok := machine.Labels[siteLabel]
		return !ok
	}

	return machine.Labels[siteLabel] == r.Site
}

func isBareMetalRedfishMachine(machine *v1alpha3.Machine) bool {
	return !isExternalProviderMachine(machine) && machine.Spec.Netboot() != nil && machine.Spec.Netboot().Redfish != nil
}

func isExternalProviderMachine(machine *v1alpha3.Machine) bool {
	if machine.Spec.Provider != "" || machine.Spec.ProviderID != "" {
		return true
	}

	return machine.Spec.Host != nil && (machine.Spec.Host.Azure != nil || machine.Spec.Host.External != nil)
}

// isHostOperation reports whether metalman executes operation. HostSoftReboot
// is executed by the agent on the host, which does not start it while one of
// these operations is unfinished on the same Machine. These operations do not
// wait for a HostSoftReboot.
func isHostOperation(operation v1alpha3.OperationKind) bool {
	switch operation {
	case v1alpha3.OperationHostHardReboot, v1alpha3.OperationHostPowerOff, v1alpha3.OperationHostPowerOn, v1alpha3.OperationHostReplace:
		return true
	default:
		return false
	}
}

type targetChange struct {
	target        v1alpha3.MachineOperationTargetStatus
	err           error
	aggregateOnly bool
}

func completeTarget(target v1alpha3.MachineOperationTargetStatus, message string, now metav1.Time) targetChange {
	target.Phase = v1alpha3.OperationPhaseComplete
	target.Message = message
	target.CompletedAt = &now

	return targetChange{target: target}
}

func failTarget(target v1alpha3.MachineOperationTargetStatus, reason, message string, now metav1.Time) targetChange {
	target.Phase = v1alpha3.OperationPhaseFailed
	target.Message = fmt.Sprintf("%s: %s", reason, message)
	target.CompletedAt = &now

	return targetChange{target: target}
}

func retryTarget(target v1alpha3.MachineOperationTargetStatus, err error, now metav1.Time, maxAttempts int32) targetChange {
	if errors.Is(err, redfish.ErrNotReady) {
		target.Message = err.Error()

		return targetChange{target: target}
	}

	if target.Attempts >= maxAttempts {
		return failTarget(target, reasonExecutionFailed, err.Error(), now)
	}

	target.Attempts++
	target.LastAttemptAt = &now
	target.Message = err.Error()

	return targetChange{target: target}
}

type operationError struct {
	reason  string
	message string
}

func (e operationError) Error() string { return e.message }

func reasonForError(err error) string {
	var opErr operationError
	if errors.As(err, &opErr) {
		return opErr.reason
	}

	return reasonExecutionFailed
}

func (r *Reconciler) now() metav1.Time {
	if r.Now != nil {
		return r.Now()
	}

	return metav1.Now()
}

func (r *Reconciler) maxConcurrentMachines() int {
	if r.MaxConcurrentMachines <= 0 {
		return 1
	}

	return r.MaxConcurrentMachines
}

func (r *Reconciler) maxAttempts() int32 {
	if r.MaxAttempts <= 0 {
		return 3
	}

	return r.MaxAttempts
}

func (r *Reconciler) pollInterval() time.Duration {
	if r.PollInterval <= 0 {
		return 5 * time.Second
	}

	return r.PollInterval
}

func (r *Reconciler) powerActionTimeout() time.Duration {
	if r.PowerActionTimeout <= 0 {
		return 5 * time.Minute
	}

	return r.PowerActionTimeout
}
