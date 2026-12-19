// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package rollout defines the policy document shared by installers and the update controller.
package rollout

import (
	"errors"
	"fmt"
	"regexp"
	"time"

	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/util/intstr"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/pkg/agent/aclupdate"
)

// The defaults of the policy settings.
const (
	DefaultStartsPerMinute  = 30
	DefaultCheckInterval    = time.Hour
	DefaultUpdateTimeout    = 2 * time.Hour
	DefaultStatusDeadline   = 5 * time.Minute
	DefaultDrainDeadline    = 30 * time.Minute
	DefaultRestartDeadline  = 30 * time.Minute
	DefaultRecoveryDeadline = 30 * time.Minute
	DefaultSettleTime       = 5 * time.Minute
)

// GrantMargin is how long before Nebraska's update timeout every grant must
// have ended.
const GrantMargin = 10 * time.Minute

// Spec is a named availability budget and its Nebraska configuration.
type Spec struct {
	MaxStartsPerMinute       *int32              `json:"maxStartsPerMinute,omitempty"`
	Name                     string              `json:"name"`
	NebraskaURL              string              `json:"nebraskaURL,omitempty"`
	Apps                     []App               `json:"apps,omitempty"`
	CAConfigMap              string              `json:"caConfigMap,omitempty"`
	MaxUnavailable           *intstr.IntOrString `json:"maxUnavailable,omitempty"`
	CheckInterval            *metav1.Duration    `json:"checkInterval,omitempty"`
	UpdateTimeout            *metav1.Duration    `json:"updateTimeout,omitempty"`
	StatusDeadline           *metav1.Duration    `json:"statusDeadline,omitempty"`
	DrainDeadline            *metav1.Duration    `json:"drainDeadline,omitempty"`
	RestartDeadline          *metav1.Duration    `json:"restartDeadline,omitempty"`
	RecoveryDeadline         *metav1.Duration    `json:"recoveryDeadline,omitempty"`
	SettleTime               *metav1.Duration    `json:"settleTime,omitempty"`
	DeleteEmptyDirData       bool                `json:"deleteEmptyDirData,omitempty"`
	MovePodsWithNoController bool                `json:"movePodsWithNoController,omitempty"`
}

type App struct {
	Name         string `json:"name"`
	AppID        string `json:"appID"`
	DefaultTrack string `json:"defaultTrack,omitempty"`
}

type DrainOptions struct {
	DeleteEmptyDirData bool
	Force              bool
}

// Settings contains a policy's rollout parameters with defaults filled in.
type Settings struct {
	// A rate edit does not invalidate checks already reserved.
	MaxStartsPerMinute int `json:"-"`
	Server             string
	Apps               []App
	CAConfigMap        string

	MaxUnavailable   intstr.IntOrString
	CheckInterval    time.Duration
	UpdateTimeout    time.Duration
	StatusDeadline   time.Duration
	DrainDeadline    time.Duration
	RestartDeadline  time.Duration
	RecoveryDeadline time.Duration
	SettleTime       time.Duration

	Drain DrainOptions
}

func (spec Spec) Settings() Settings {
	settings := Settings{
		Server:           spec.NebraskaURL,
		CAConfigMap:      spec.CAConfigMap,
		MaxUnavailable:   intstr.FromInt32(1),
		CheckInterval:    duration(spec.CheckInterval, DefaultCheckInterval),
		UpdateTimeout:    duration(spec.UpdateTimeout, DefaultUpdateTimeout),
		StatusDeadline:   duration(spec.StatusDeadline, DefaultStatusDeadline),
		DrainDeadline:    duration(spec.DrainDeadline, DefaultDrainDeadline),
		RestartDeadline:  duration(spec.RestartDeadline, DefaultRestartDeadline),
		RecoveryDeadline: duration(spec.RecoveryDeadline, DefaultRecoveryDeadline),
		SettleTime:       duration(spec.SettleTime, DefaultSettleTime),
		Drain: DrainOptions{
			DeleteEmptyDirData: spec.DeleteEmptyDirData,
			Force:              spec.MovePodsWithNoController,
		},
	}
	if spec.MaxUnavailable != nil {
		settings.MaxUnavailable = *spec.MaxUnavailable
	}

	settings.MaxStartsPerMinute = DefaultStartsPerMinute
	if spec.MaxStartsPerMinute != nil {
		settings.MaxStartsPerMinute = int(*spec.MaxStartsPerMinute)
	}

	settings.Apps = spec.Apps

	return settings
}

// AppFor returns the app a node with these labels runs: the one its app label
// names, or the policy's only app.
func (s Settings) AppFor(labels map[string]string) (App, error) {
	name, labeled := labels[names.AppLabel]
	if !labeled {
		if len(s.Apps) == 1 {
			return s.Apps[0], nil
		}

		return App{}, fmt.Errorf("the node has no %s label, and the policy has %d apps", names.AppLabel, len(s.Apps))
	}

	for _, app := range s.Apps {
		if app.Name == name {
			return app, nil
		}
	}

	return App{}, fmt.Errorf("the policy has no app %q, which the node's %s label names", name, names.AppLabel)
}

var maxUnavailablePercent = regexp.MustCompile(`^(0|[1-9][0-9]?|100)%$`)

func (s Settings) validMaxUnavailable() bool {
	return s.MaxUnavailable.Type == intstr.Int ||
		(s.MaxUnavailable.Type == intstr.String && maxUnavailablePercent.MatchString(s.MaxUnavailable.StrVal))
}

// Slots returns how many of the managed nodes may be unavailable at once. A
// percentage other than 0% gives at least one, so a small policy's nodes still
// update.
func (s Settings) Slots(managed int) int {
	if s.MaxUnavailable.Type == intstr.Int {
		return max(0, s.MaxUnavailable.IntValue())
	}

	if !s.validMaxUnavailable() || s.MaxUnavailable.StrVal == "0%" {
		return 0
	}

	slots, err := intstr.GetScaledValueFromIntOrPercent(&s.MaxUnavailable, managed, false)
	if err != nil {
		return 0
	}

	return max(1, slots)
}

// StageDeadline is how long the agent has to stage a version: its own timeout
// for the download, and the status deadline for the rest.
func (s Settings) StageDeadline() time.Duration {
	return aclupdate.StageTimeout + s.StatusDeadline
}

// FinalizeDeadline is how long the agent has to finalize: its own timeout,
// and the status deadline for the rest.
func (s Settings) FinalizeDeadline() time.Duration {
	return aclupdate.FinalizeTimeout + s.StatusDeadline
}

// Validate checks the normalized settings before they authorize any work.
func (s Settings) Validate() error {
	if s.MaxStartsPerMinute <= 0 {
		return errors.New("maxStartsPerMinute must be positive")
	}

	for _, limit := range []time.Duration{s.CheckInterval, s.StatusDeadline, s.DrainDeadline, s.RestartDeadline, s.RecoveryDeadline, s.SettleTime, s.UpdateTimeout} {
		if limit <= 0 {
			return errors.New("policy durations must be positive")
		}
	}

	if !validServer(s.Server) {
		return errors.New("nebraskaURL requires an HTTPS URL with a host and no credentials")
	}

	if !s.validMaxUnavailable() {
		return errors.New("maxUnavailable must be a signed 32-bit integer or a whole percentage from 0% to 100% without leading zeros")
	}

	// Subtract each deadline from the available time. Adding several valid
	// durations can overflow and make an impossible budget appear to fit.
	left := s.UpdateTimeout
	for _, cost := range []time.Duration{aclupdate.StageTimeout, aclupdate.FinalizeTimeout, GrantMargin, s.StatusDeadline, s.StatusDeadline, s.DrainDeadline, s.RestartDeadline} {
		if cost > left {
			return fmt.Errorf("updateTimeout %s must fit stage, drain, finalize, restart and %s to spare", s.UpdateTimeout, GrantMargin)
		}

		left -= cost
	}

	return nil
}

func (s Settings) UpdateBudget() time.Duration {
	return s.StageDeadline() + s.DrainDeadline + s.FinalizeDeadline() + s.RestartDeadline + GrantMargin
}

// A retried check may be spending a grant taken on the first send.
func (s Settings) TimeLeftToStage(grantedAt, now time.Time) bool {
	return now.Sub(grantedAt) <= s.UpdateTimeout-s.UpdateBudget()
}

// TimeLeftToFinalize reports whether a grant from grantedAt still has time
// for the finalize and the restart, each to its deadline, with GrantMargin to
// spare.
func (s Settings) TimeLeftToFinalize(grantedAt, now time.Time) bool {
	return now.Sub(grantedAt) <= s.UpdateTimeout-GrantMargin-s.FinalizeDeadline()-s.RestartDeadline
}

func duration(value *metav1.Duration, fallback time.Duration) time.Duration {
	if value == nil {
		return fallback
	}

	return value.Duration
}
