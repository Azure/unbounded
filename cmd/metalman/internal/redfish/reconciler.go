// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package redfish

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"time"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/predicate"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
)

// RedfishReachable condition reasons.
const (
	ReasonReachable             = "Reachable"
	ReasonCertificateNotTrusted = "CertificateNotTrusted"
	ReasonCertificateMismatch   = "CertificateMismatch"
	ReasonAuthenticationFailed  = "AuthenticationFailed"
	ReasonUnreachable           = "Unreachable"
)

type Reconciler struct {
	Client client.Client
	Pool   *Pool
}

func (r *Reconciler) SetupWithManager(mgr ctrl.Manager) error {
	return ctrl.NewControllerManagedBy(mgr).
		Named("redfish").
		For(&v1alpha3.Machine{}).
		WithEventFilter(predicate.Funcs{
			CreateFunc: func(e event.CreateEvent) bool {
				m, ok := e.Object.(*v1alpha3.Machine)
				return ok && m.Spec.Netboot() != nil
			},
			UpdateFunc: func(e event.UpdateEvent) bool {
				m, ok := e.ObjectNew.(*v1alpha3.Machine)
				return ok && m.Spec.Netboot() != nil
			},
			DeleteFunc: func(e event.DeleteEvent) bool {
				return false
			},
			GenericFunc: func(e event.GenericEvent) bool {
				m, ok := e.Object.(*v1alpha3.Machine)
				return ok && m.Spec.Netboot() != nil
			},
		}).
		Complete(r)
}

func (r *Reconciler) Reconcile(ctx context.Context, req ctrl.Request) (ctrl.Result, error) {
	logger := slog.With("machine", req.Name, "namespace", req.Namespace)

	var machine v1alpha3.Machine
	if err := r.Client.Get(ctx, req.NamespacedName, &machine); err != nil {
		return ctrl.Result{}, client.IgnoreNotFound(err)
	}

	netboot := machine.Spec.Netboot()
	if netboot == nil {
		return ctrl.Result{}, nil
	}

	requeued, err := r.migrateLegacyTrust(ctx, &machine)
	if err != nil {
		return ctrl.Result{}, err
	}

	if requeued {
		return ctrl.Result{RequeueAfter: time.Second}, nil
	}

	if netboot.Redfish == nil {
		return ctrl.Result{}, nil
	}

	rf := netboot.Redfish
	if rf.CertFingerprint == "" {
		return r.observe(ctx, &machine, logger)
	}

	return r.verify(ctx, &machine, logger)
}

// migrateLegacyTrust copies trust-on-first-use status pins into spec. It
// returns true when it wrote something and the caller should requeue.
func (r *Reconciler) migrateLegacyTrust(ctx context.Context, machine *v1alpha3.Machine) (bool, error) {
	netboot := machine.Spec.Netboot()

	var legacyFingerprint, legacyEK string
	if machine.Status.Redfish != nil {
		legacyFingerprint = machine.Status.Redfish.CertFingerprint
	}

	if machine.Status.TPM != nil {
		legacyEK = machine.Status.TPM.EKPublicKey
	}

	specChanged := false

	if netboot.Redfish != nil && netboot.Redfish.CertFingerprint == "" && legacyFingerprint != "" {
		netboot.Redfish.CertFingerprint = legacyFingerprint
		specChanged = true
	}

	if legacyEK != "" && (netboot.TPM == nil || netboot.TPM.EKPublicKey == "") {
		if netboot.TPM == nil {
			netboot.TPM = &v1alpha3.TPMSpec{}
		}

		netboot.TPM.EKPublicKey = legacyEK
		specChanged = true
	}

	if specChanged {
		if err := r.Client.Update(ctx, machine); err != nil {
			return false, fmt.Errorf("migrating legacy trust to spec: %w", err)
		}

		return true, nil
	}

	// Spec already holds the values. Clear the legacy fields so a later
	// admin edit is not overwritten by a stale migration. A legacy Redfish
	// pin is preserved when the Machine has no Redfish config yet, so adding
	// one later can still use it.
	clearFingerprint := legacyFingerprint != "" && netboot.Redfish != nil
	clearEK := legacyEK != ""

	if !clearFingerprint && !clearEK {
		return false, nil
	}

	if clearFingerprint && machine.Status.Redfish != nil {
		machine.Status.Redfish.CertFingerprint = ""
	}

	if clearEK && machine.Status.TPM != nil {
		machine.Status.TPM.EKPublicKey = ""
	}

	if err := r.Client.Status().Update(ctx, machine); err != nil {
		return false, fmt.Errorf("clearing legacy trust status: %w", err)
	}

	return true, nil
}

func (r *Reconciler) observe(ctx context.Context, machine *v1alpha3.Machine, logger *slog.Logger) (ctrl.Result, error) {
	rf := machine.Spec.Netboot().Redfish

	fingerprint, err := ObserveCertificate(ctx, rf.URL)
	if err != nil {
		return r.recordObservation(ctx, machine, err)
	}

	changed := recordObservedFingerprint(machine, fingerprint)

	condition := metav1.Condition{
		Type:               v1alpha3.MachineConditionRedfishReachable,
		Status:             metav1.ConditionFalse,
		Reason:             ReasonCertificateNotTrusted,
		Message:            "observed certificate fingerprint " + fingerprint + "; trust it with: kubectl unbounded machine trust " + machine.Name,
		ObservedGeneration: machine.Generation,
	}

	if meta.SetStatusCondition(&machine.Status.Conditions, condition) || changed {
		if err := r.Client.Status().Update(ctx, machine); err != nil {
			return ctrl.Result{}, err
		}
	}

	logger.InfoContext(ctx, "observed untrusted Redfish certificate", "fingerprint", fingerprint)

	return ctrl.Result{RequeueAfter: time.Minute}, nil
}

func recordObservedFingerprint(machine *v1alpha3.Machine, fingerprint string) bool {
	if machine.Status.Redfish != nil && machine.Status.Redfish.ObservedCertFingerprint == fingerprint {
		return false
	}

	now := metav1.Now()

	if machine.Status.Redfish == nil {
		machine.Status.Redfish = &v1alpha3.RedfishStatus{}
	}

	machine.Status.Redfish.ObservedCertFingerprint = fingerprint
	machine.Status.Redfish.ObservedAt = &now

	return true
}

func (r *Reconciler) recordObservation(ctx context.Context, machine *v1alpha3.Machine, observeErr error) (ctrl.Result, error) {
	condition := metav1.Condition{
		Type:               v1alpha3.MachineConditionRedfishReachable,
		Status:             metav1.ConditionFalse,
		Reason:             ReasonUnreachable,
		Message:            observeErr.Error(),
		ObservedGeneration: machine.Generation,
	}

	if meta.SetStatusCondition(&machine.Status.Conditions, condition) {
		if err := r.Client.Status().Update(ctx, machine); err != nil {
			return ctrl.Result{}, err
		}
	}

	return ctrl.Result{RequeueAfter: time.Minute}, nil
}

func (r *Reconciler) verify(ctx context.Context, machine *v1alpha3.Machine, logger *slog.Logger) (ctrl.Result, error) {
	rf := machine.Spec.Netboot().Redfish

	password, err := r.redfishPassword(ctx, rf.PasswordRef)
	if err != nil {
		return r.setReachable(ctx, machine, ReasonUnreachable, err.Error(), false)
	}

	redfishClient, err := r.Pool.Get(ctx, rf.URL, rf.CertFingerprint, rf.Username, password, rf.DeviceID)
	if err != nil {
		reason := ReasonUnreachable

		switch {
		case errors.Is(err, errTLSCertPin):
			reason = ReasonCertificateMismatch

			if fingerprint, observeErr := ObserveCertificate(ctx, rf.URL); observeErr == nil {
				recordObservedFingerprint(machine, fingerprint)
			}
		case isAuthenticationError(err):
			reason = ReasonAuthenticationFailed
		}

		return r.setReachable(ctx, machine, reason, err.Error(), false)
	}

	// PowerState is a cheap authenticated read that proves the BMC is usable.
	if _, err := redfishClient.PowerState(ctx); err != nil {
		reason := ReasonUnreachable
		if isAuthenticationError(err) {
			reason = ReasonAuthenticationFailed
		}

		return r.setReachable(ctx, machine, reason, err.Error(), false)
	}

	recordObservedFingerprint(machine, rf.CertFingerprint)
	logger.InfoContext(ctx, "Redfish endpoint reachable with trusted certificate")

	return r.setReachable(ctx, machine, ReasonReachable, "Redfish endpoint is reachable with the trusted certificate", true)
}

func (r *Reconciler) setReachable(ctx context.Context, machine *v1alpha3.Machine, reason, message string, reachable bool) (ctrl.Result, error) {
	status := metav1.ConditionFalse
	if reachable {
		status = metav1.ConditionTrue
	}

	condition := metav1.Condition{
		Type:               v1alpha3.MachineConditionRedfishReachable,
		Status:             status,
		Reason:             reason,
		Message:            message,
		ObservedGeneration: machine.Generation,
	}

	if meta.SetStatusCondition(&machine.Status.Conditions, condition) {
		if err := r.Client.Status().Update(ctx, machine); err != nil {
			return ctrl.Result{}, err
		}
	}

	return ctrl.Result{RequeueAfter: 5 * time.Minute}, nil
}

func (r *Reconciler) redfishPassword(ctx context.Context, ref v1alpha3.RedfishPasswordSelector) (string, error) {
	var secret corev1.Secret
	if err := r.Client.Get(ctx, types.NamespacedName{Name: ref.Name, Namespace: ref.Namespace}, &secret); err != nil {
		if apierrors.IsNotFound(err) {
			return "", fmt.Errorf("redfish password secret %s/%s not found", ref.Namespace, ref.Name)
		}

		return "", fmt.Errorf("getting Redfish password secret: %w", err)
	}

	key := ref.KeyOrDefault()

	password, ok := secret.Data[key]
	if !ok {
		return "", fmt.Errorf("redfish password secret %s/%s missing key %q", ref.Namespace, ref.Name, key)
	}

	return string(password), nil
}

func isAuthenticationError(err error) bool {
	var respErr *responseError
	if errors.As(err, &respErr) {
		return respErr.status == 401 || respErr.status == 403
	}

	return false
}
