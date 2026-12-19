// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"encoding/json"
	"fmt"
	"slices"
	"time"

	"k8s.io/apimachinery/pkg/types"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/controller/controllerutil"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/contract"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/drain"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/omaha"
)

// Phase is where a node is in its update.
type Phase string

// The phases. A node without a state is Idle.
const (
	PhaseIdle       Phase = "Idle"
	PhaseChecking   Phase = "Checking"
	PhaseStaging    Phase = "Staging"
	PhaseDraining   Phase = "Draining"
	PhaseFinalizing Phase = "Finalizing"
	PhaseRestarting Phase = "Restarting"
	PhaseRecovering Phase = "Recovering"
	PhaseHeld       Phase = "Held"
)

// Updating reports whether a node in the phase has an update under way.
func (p Phase) Updating() bool {
	return p != PhaseIdle && p != PhaseHeld
}

// maxAttempts is how many times an update to one version may fail on a node
// before the node is held.
const maxAttempts = 3

// State is a node's state, kept in its Machine's state annotation.
type State struct {
	unreadable bool
	Phase      Phase `json:"phase"`
	// Policy pins the original availability budget through recovery and cleanup.
	Policy string `json:"policy,omitempty"`
	// Admission identifies the policy revision and recovery settings for an update.
	Admission *admission `json:"admission,omitempty"`
	// Since is when the node entered the phase.
	Since time.Time `json:"since,omitzero"`
	// LastCheck is when the node was last checked for an update.
	LastCheck time.Time `json:"lastCheck,omitzero"`
	// Keep fleet history across a return to Idle and controller restarts.
	ReservedAt       time.Time `json:"reservedAt,omitzero"`
	ReservedApp      string    `json:"reservedApp,omitempty"`
	ProbeFailedAt    time.Time `json:"probeFailedAt,omitzero"`
	ProbeSucceededAt time.Time `json:"probeSucceededAt,omitzero"`
	// NodeUID identifies the Node whose check was recorded. Only that Node
	// can receive the update's requests.
	NodeUID types.UID `json:"nodeUid,omitempty"`
	// TargetVersion is the version granted, or last tried.
	TargetVersion string `json:"targetVersion,omitempty"`
	// Attempts counts the failed attempts at TargetVersion.
	Attempts int `json:"attempts,omitempty"`
	// Grant is the Nebraska grant the update holds, until Nebraska is seen to
	// have recorded the update's end.
	Grant *Grant `json:"grant,omitempty"`
	// Confirm is the check, as the node at the version it restarted into,
	// that finds how Nebraska recorded the update's end. trident-acl-agent
	// reports the update finished together with an update check of its own,
	// which can take the node's next grant, and a report that doesn't reach
	// Nebraska leaves the update in progress. It's recorded before it's sent,
	// since it can take a grant too.
	Confirm *Grant `json:"confirm,omitempty"`
	// EndGrant is a grant the service still has to end, by reporting its
	// update failed. Every update that stops without finishing leaves one.
	// The node gets no slot until it is ended.
	EndGrant *Grant `json:"endGrant,omitempty"`
	// EndingSince is when the service began trying to end EndGrant.
	EndingSince time.Time `json:"endingSince,omitzero"`
	// Request is the request the node's agent is asked to carry out.
	Request *contract.Request `json:"request,omitempty"`
	// RequestKey binds a recorded request to its original annotation. Older
	// states used the default key. PreviousRequest identifies the exact value
	// an optimistic Node patch may still need to replace or remove.
	RequestKey      string `json:"requestKey,omitempty"`
	PreviousRequest string `json:"previousRequest,omitempty"`
	// RequestedAt is when Request was written, for the status deadlines.
	RequestedAt time.Time `json:"requestedAt,omitzero"`
	// Timing fixes the limits for this check through recovery, even if the
	// Policy changes or a new leader takes over.
	Timing *timing `json:"timing,omitempty"`
	// Acknowledged remembers valid progress even when the annotation is lost.
	Acknowledged bool `json:"acknowledged,omitempty"`
	// WorkloadReadFailed distinguishes a failed drain preparation from a
	// stage success first observed after the controller came back.
	WorkloadReadFailed bool `json:"workloadReadFailed,omitempty"`
	// VerificationUntil bounds a single catch-up window for a successful
	// commit seen late with incomplete independent health observations.
	VerificationUntil time.Time `json:"verificationUntil,omitzero"`
	// RetryAt and CompatibilityRetries stagger protocol retries independently
	// of failed installation attempts.
	RetryAt              time.Time `json:"retryAt,omitzero"`
	CompatibilityRetries int       `json:"compatibilityRetries,omitempty"`
	// KeepSlot reserves capacity even when the host can serve workloads but
	// its agent reported an unrecognized commit outcome.
	KeepSlot bool `json:"keepSlot,omitempty"`
	// Workloads are the workloads whose pods the drain moved. An Idle or
	// Held node keeps them, after an update that stopped once its drain
	// began, until they recover or the recovery deadline passes, and the
	// settle time ends.
	Workloads []drain.Workload `json:"workloads,omitempty"`
	// RecoveredAt is when the moved workloads recovered.
	RecoveredAt time.Time `json:"recoveredAt,omitzero"`
	// KeepTaint keeps a held node tainted, because it may start from the new
	// version at its next restart.
	KeepTaint bool `json:"keepTaint,omitempty"`
	// HeldApp is the Nebraska app ID a hold stops in every policy, because the
	// node restarted into a version that may be bad. A hold without it holds
	// only its node.
	HeldApp string `json:"heldApp,omitempty"`
	// LateReport is the node as Nebraska knows it at the version it was asked
	// to finalize, kept while it's held after the finalize was requested. The
	// agent may still finish the finalize and restart the node, and its report
	// of the update's end carries an update check that can take the node's
	// next grant. A commit status that says it did has that grant ended, once.
	LateReport *Grant `json:"lateReport,omitempty"`
	// Reason says why the node is held, or what its last check found.
	Reason string `json:"reason,omitempty"`
}

// Grant is a Nebraska grant of an update to the node: the check that took it,
// which the report that ends it repeats, and when. Nebraska's update timeout
// counts from then.
type Grant struct {
	Server    string    `json:"server"`
	AppID     string    `json:"appId"`
	Track     string    `json:"track"`
	MachineID string    `json:"machineId"`
	Version   string    `json:"version"`
	Arch      string    `json:"arch"`
	At        time.Time `json:"at"`
}

func grantOf(check omaha.Check, at time.Time) *Grant {
	return &Grant{
		Server: check.Server, AppID: check.AppID, Track: check.Track,
		MachineID: check.MachineID, Version: check.Version, Arch: check.Arch, At: at,
	}
}

// check returns the check that took the grant.
func (g Grant) check() omaha.Check {
	return omaha.Check{Server: g.Server, AppID: g.AppID, Track: g.Track, MachineID: g.MachineID, Version: g.Version, Arch: g.Arch}
}

// same reports whether g and other are one grant.
func (g Grant) same(other Grant) bool {
	return g.check() == other.check() && g.At.Equal(other.At)
}

// endingSince keeps EndingSince in step with EndGrant: when the service began
// trying to end it, as before recorded, or now, for a grant before didn't
// have left to end.
func (s *State) endingSince(before State, now time.Time) {
	switch {
	case s.EndGrant == nil:
		s.EndingSince = time.Time{}
	case before.EndGrant == nil || !before.EndGrant.same(*s.EndGrant) || before.EndingSince.IsZero():
		s.EndingSince = now
	default:
		s.EndingSince = before.EndingSince
	}
}

// StateOf returns the Machine's state. A Machine without one is Idle; one
// whose state can't be read is held, so a person looks.
func StateOf(machine *unboundedv1alpha3.Machine) State {
	value, ok := machine.Annotations[names.StateAnnotation]
	if !ok {
		return State{Phase: PhaseIdle}
	}

	var state State
	if err := json.Unmarshal([]byte(value), &state); err != nil || state.Phase == "" {
		return State{Phase: PhaseHeld, unreadable: true, Reason: fmt.Sprintf("the state annotation can't be read: %q", value)}
	}

	return state
}

// recordWorkloads adds the workloads not recorded yet, and reports whether it
// added any. A workload already recorded keeps its first availability, from
// before any of its pods moved.
func (s *State) recordWorkloads(workloads []drain.Workload) bool {
	added := false

	for _, workload := range workloads {
		if !slices.ContainsFunc(s.Workloads, workload.Is) {
			s.Workloads = append(s.Workloads, workload)
			added = true
		}
	}

	return added
}

// UsesSlot reports whether the node uses one of its policy's update slots: while
// its update is under way; afterwards, until the workloads its drain moved
// have recovered; and while it's held with its taint, since it's out of
// service, drained and kept free of new pods, until a person looks.
func (s State) UsesSlot() bool {
	return s.Phase.Updating() || len(s.Workloads) > 0 || s.Tainted() || s.KeepSlot
}

// Tainted reports whether the node should have the updating taint.
func (s State) Tainted() bool {
	switch s.Phase {
	case PhaseDraining, PhaseFinalizing, PhaseRestarting:
		return true
	case PhaseHeld:
		return s.KeepTaint
	default:
		return false
	}
}

// DoNotDisrupt reports whether the node should carry the annotations that keep
// Karpenter and the Cluster Autoscaler from removing it: while it uses a slot,
// and while it's held, until a person clears the hold. A drained node is
// empty, which both look for, and an autoscaler that removes a held node can
// delete its Machine, and the hold with it.
func (s State) DoNotDisrupt() bool {
	return s.UsesSlot() || s.Phase == PhaseHeld
}

// A settled local diagnostic may survive shutdown on its Machine without
// keeping a Node protected indefinitely. App holds must survive scale-down.
func (s State) diagnostic() bool {
	return s.Phase == PhaseHeld && s.HeldApp == "" && s.LateReport == nil && !s.holdsGrant() && !s.UsesSlot()
}

// RequestToWrite returns the request the node should carry, if its phase
// writes one.
func (s State) RequestToWrite() *contract.Request {
	if s.Phase == PhaseStaging || s.Phase == PhaseFinalizing {
		return s.Request
	}

	return nil
}

// idle returns the state with the node back in Idle. A grant the update
// still holds is left to end, and workloads its drain moved are left to
// recover before the slot is given back.
func (s State) idle(now time.Time, reason string) State {
	return State{
		Phase:                PhaseIdle,
		Admission:            s.Admission,
		Timing:               s.Timing,
		CompatibilityRetries: s.CompatibilityRetries,
		RequestKey:           s.RequestKey,
		PreviousRequest:      s.PreviousRequest,
		Policy:               s.Policy,
		Since:                now,
		LastCheck:            s.LastCheck,
		ReservedAt:           s.ReservedAt,
		ReservedApp:          s.ReservedApp,
		ProbeFailedAt:        s.ProbeFailedAt,
		ProbeSucceededAt:     s.ProbeSucceededAt,
		TargetVersion:        s.TargetVersion,
		Attempts:             s.Attempts,
		EndGrant:             s.grantToEnd(),
		Workloads:            s.Workloads,
		Reason:               reason,
	}
}

// held returns the state with only the node held, until a person clears it:
// its update stopped before it restarted, so nothing says the version is bad.
// A grant the update still holds is left to end. A node held after its
// finalize was requested keeps what a late report of the update's end needs.
func (s State) held(now time.Time, reason string, keepTaint bool) State {
	s.Phase = PhaseHeld
	s.Since = now
	s.RecoveredAt = time.Time{}
	s.Reason = reason
	s.KeepTaint = keepTaint
	s.HeldApp = ""

	if s.Request != nil && s.Request.Operation == contract.OperationFinalize {
		s.LateReport = s.confirmation()
	}

	s.EndGrant, s.Grant, s.Confirm = s.grantToEnd(), nil, nil

	return s
}

// heldApp holds the node, and stops its app in every policy: the node restarted
// into the new version, which may be bad.
func (s State) heldApp(now time.Time, reason string) State {
	s = s.held(now, reason, false)
	if s.Request != nil {
		s.HeldApp = s.Request.AppID
	}

	return s
}

// grantToEnd returns the grant an update that stops now leaves to end. A
// confirmation not yet sent comes first: it's the node's check at the version
// it restarted into, and Nebraska ends whatever update the node has in
// progress, whichever version the report names.
func (s State) grantToEnd() *Grant {
	for _, grant := range []*Grant{s.Confirm, s.Grant, s.EndGrant} {
		if grant != nil {
			return grant
		}
	}

	return nil
}

// confirmation returns the check that confirms how Nebraska recorded the end of
// the update: the grant's, as the node at the version it restarted into. Its
// time is when the finalize was requested, which is before any grant the
// agent's report of the update's end can take.
func (s State) confirmation() *Grant {
	if s.Grant == nil {
		return nil
	}

	confirm := *s.Grant
	confirm.Version = s.TargetVersion
	confirm.At = s.RequestedAt

	return &confirm
}

// grantedAt returns when the update's grant was taken, or the zero time,
// which leaves it no time, if it has none.
func (s State) grantedAt() time.Time {
	if s.Grant == nil {
		return time.Time{}
	}

	return s.Grant.At
}

// failed counts a failed attempt at the target version, and holds the node
// after maxAttempts.
func (s State) failed(now time.Time, reason string) State {
	s.Attempts++
	if s.Attempts >= maxAttempts {
		return s.held(now, fmt.Sprintf("%s; %d attempts at %s failed", reason, s.Attempts, s.TargetVersion), false)
	}

	return s.idle(now, reason)
}

// request returns the state waiting for the agent to carry out request.
func (s State) request(phase Phase, now time.Time, request contract.Request) State {
	s.Acknowledged = false
	s.WorkloadReadFailed = false
	s.VerificationUntil = time.Time{}
	s.Phase = phase
	s.Since = now
	s.Request = &request
	s.RequestedAt = now

	return s
}

// Marshal returns the state as the annotation's value.
func (s State) Marshal() (string, error) {
	data, err := json.Marshal(s)
	if err != nil {
		return "", fmt.Errorf("encode state: %w", err)
	}

	return string(data), nil
}

// differs reports whether two states are written differently.
func differs(a, b State) (bool, error) {
	before, err := a.Marshal()
	if err != nil {
		return false, err
	}

	after, err := b.Marshal()
	if err != nil {
		return false, err
	}

	return before != after, nil
}

// holdsGrant reports whether the state records a Nebraska grant: one the
// update holds, a confirmation that may have taken one, or one left to end.
func (s State) holdsGrant() bool {
	return s.Grant != nil || s.Confirm != nil || s.EndGrant != nil
}

// writeState writes the state to the Machine, if it changed, with the
// Machine's GrantFinalizer while the state records a grant. The patch carries
// the Machine's resourceVersion, so two leaders can't both write. A Machine
// being deleted can't be given the finalizer, but keeps one it has. writes
// remembers the write until the cache has seen it.
func writeState(ctx context.Context, c client.Client, writes *Writes, machine *unboundedv1alpha3.Machine, state State) error {
	return patchState(ctx, c, writes, machine, state, state.holdsGrant())
}

// patchState writes state and the finalizer decision in one conditional patch.
func patchState(ctx context.Context, c client.Client, writes *Writes, machine *unboundedv1alpha3.Machine, state State, keep bool) error {
	value, err := state.Marshal()
	if err != nil {
		return err
	}

	finalized := controllerutil.ContainsFinalizer(machine, names.GrantFinalizer)

	if machine.Annotations[names.StateAnnotation] == value && (keep == finalized || (keep && !machine.DeletionTimestamp.IsZero())) {
		return nil
	}

	patched := machine.DeepCopy()
	if patched.Annotations == nil {
		patched.Annotations = map[string]string{}
	}

	patched.Annotations[names.StateAnnotation] = value

	switch {
	case keep && machine.DeletionTimestamp.IsZero():
		controllerutil.AddFinalizer(patched, names.GrantFinalizer)
	case !keep:
		controllerutil.RemoveFinalizer(patched, names.GrantFinalizer)
	}

	if err := c.Patch(ctx, patched, client.MergeFromWithOptions(machine, client.MergeFromWithOptimisticLock{})); err != nil {
		return fmt.Errorf("write the state of Machine %s: %w", machine.Name, err)
	}

	writes.held(state.heldAppID(), machine.Name)
	writes.wrote(machine.Name, machine.ResourceVersion)

	machine.Annotations = patched.Annotations
	machine.Finalizers = patched.Finalizers
	machine.ResourceVersion = patched.ResourceVersion

	return nil
}
