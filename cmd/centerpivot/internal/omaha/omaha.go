// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package omaha talks to Nebraska on a node's behalf. Its requests are shaped
// exactly like trident-acl-agent's own (its core/nebraska/wire.rs), so
// Nebraska sees one instance per node, whichever of the two sends them.
//
// It sends an update check, which in Nebraska grants the node an update when
// there is one, and the agent's reports that an update failed, which ends that
// grant, or finished. Pings and progress events belong to the agent.
package omaha

import (
	"bytes"
	"context"
	"crypto/tls"
	"crypto/x509"
	"encoding/xml"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"strings"

	"github.com/google/uuid"
)

const (
	protocolVersion = "3.0"
	// statusUpdateInProgress is Nebraska's answer while the node has an update
	// that started downloading and hasn't finished or failed.
	statusUpdateInProgress = "error-updateInProgressOnInstance"
	maxResponseBytes       = 1 << 20
)

// Requests to Nebraska that fail in a way that shows they couldn't have taken a
// grant carry one of these, which errors.Is finds; NoGrant reports either.
// Every other failure may have reached Nebraska, with its answer lost.
var (
	// ErrNotSent marks a request that never left: the server's name didn't
	// resolve, the connection was refused or timed out, or TLS failed before
	// anything was sent.
	ErrNotSent = errors.New("the request wasn't sent")
	// ErrNotOmaha marks an answer from something other than Nebraska's Omaha
	// endpoint: an HTTP 4xx, or a body that isn't an Omaha response, as from a
	// wrong path.
	ErrNotOmaha = errors.New("the server isn't an Omaha endpoint")
)

// NoGrant reports whether err shows that its request couldn't have taken a
// grant: it never reached a server, or what answered isn't Omaha.
func NoGrant(err error) bool {
	return errors.Is(err, ErrNotSent) || errors.Is(err, ErrNotOmaha)
}

// notSent reports whether a failed HTTP request failed before any of it was
// sent: resolving the server, connecting to it, or setting up TLS.
func notSent(err error) bool {
	var (
		dnsErr      *net.DNSError
		opErr       *net.OpError
		verifyErr   *tls.CertificateVerificationError
		headerErr   tls.RecordHeaderError
		unknownErr  x509.UnknownAuthorityError
		hostnameErr x509.HostnameError
		invalidErr  x509.CertificateInvalidError
	)

	switch {
	case errors.As(err, &dnsErr), errors.As(err, &verifyErr), errors.As(err, &headerErr),
		errors.As(err, &unknownErr), errors.As(err, &hostnameErr), errors.As(err, &invalidErr):
		return true
	case errors.As(err, &opErr):
		return opErr.Op == "dial"
	default:
		return false
	}
}

// Check is one node's update check: the node's identity as the agent reports
// it, and the server, application, and track to check. ReportFailure takes
// the check that took the grant it ends.
type Check struct {
	// Server is the Nebraska update endpoint, such as
	// https://nebraska.example.com/v1/update.
	Server string
	AppID  string
	Track  string
	// MachineID is the node's Nebraska instance ID.
	MachineID string
	// Version is the node's current version, as the agent reports it.
	Version string
	// Arch is the architecture, as Nebraska spells it: amd64 or aarch64.
	Arch string
}

// Kind is what Nebraska answered.
type Kind int

const (
	// NoUpdate means there's nothing newer for the node now.
	NoUpdate Kind = iota
	// Granted means Nebraska granted the node an update to Result.Version.
	Granted
	// InProgress means the node already has an update that started
	// downloading and hasn't finished or failed.
	InProgress
	// Refused means Nebraska refused the check, for example because a rollout
	// limit is reached or updates are off; Result.Status says why. Nebraska
	// refuses only before it grants anything, so the check took no grant.
	Refused
	// Unusable means Nebraska accepted the check, but its answer offers no
	// update the node can use, as when it granted one and then failed to
	// describe its package; Result.Status says why. The check may hold a
	// grant.
	Unusable
)

// Result is Nebraska's answer to an update check.
type Result struct {
	Kind Kind
	// Version is the version granted, when Kind is Granted.
	Version string
	// Status is Nebraska's status, when Kind is Refused or Unusable.
	Status string
}

// noGrantRefusals are the statuses with which Nebraska refuses a check while
// applying the group's rollout policy. It applies the policy only once it has
// found that the node has no update granted or in progress.
var noGrantRefusals = map[string]bool{
	"error-updatesDisabled":                  true,
	"error-maxUpdatesPerPeriodLimitReached":  true,
	"error-maxConcurrentUpdatesLimitReached": true,
	"error-maxTimedOutUpdatesLimitReached":   true,
	"error-couldNotCheckUpdatesStats":        true,
}

// NoGrantOpen reports whether the answer shows that Nebraska had no update
// granted to the node, or in progress, when it answered: no update, which
// Nebraska also answers once it has completed a grant whose version the node
// reached, or a refusal while applying the group's rollout policy. Both assume
// Nebraska's own writes succeed: one that fails to complete a grant still
// answers no update. Any other refusal, as when Nebraska failed to look up the
// node or its group, shows nothing about what the node had.
func (r Result) NoGrantOpen() bool {
	return r.Kind == NoUpdate || (r.Kind == Refused && noGrantRefusals[r.Status])
}

// Client sends update checks.
type Client struct {
	// HTTP sends the requests. Its timeout bounds each check.
	HTTP *http.Client
}

// UpdateCheck sends one update check and returns Nebraska's answer.
func (c *Client) UpdateCheck(ctx context.Context, check Check) (Result, error) {
	body, err := requestBody(check, nil)
	if err != nil {
		return Result{}, err
	}

	data, err := c.post(ctx, check.Server, body)
	if err != nil {
		return Result{}, fmt.Errorf("update check: %w", err)
	}

	return interpret(data, check.AppID)
}

// ReportFailure tells Nebraska that the update the check's grant started
// failed, as the agent does (report_failure in its core/nebraska/client.rs).
// That ends the grant: the node is no longer counted as updating, and its
// next check may be granted again.
//
// Nebraska records the report only while the node has an update in progress,
// from the grant until the update finishes or fails, and acknowledges it
// either way. So a report for a grant already ended does nothing, and an
// acknowledgment confirms only that Nebraska knew the app and track.
func (c *Client) ReportFailure(ctx context.Context, check Check) error {
	body, err := requestBody(check, &event{Type: eventTypeUpdateComplete, Result: eventResultError, PreviousVersion: check.Version})
	if err != nil {
		return err
	}

	data, err := c.post(ctx, check.Server, body)
	if err != nil {
		return fmt.Errorf("report a failed update: %w", err)
	}

	return acknowledged(data, check.AppID)
}

// ReportSuccess tells Nebraska that the update the node was granted finished,
// with the node now running check's version, upgraded from version from. It
// sends the event the agent sends after its restart (complete_after_reboot in
// its core/nebraska/client.rs), but without the update check the agent sends
// with it, which could take the node's next grant.
//
// As with ReportFailure, Nebraska records the event only while the node has an
// update in progress.
func (c *Client) ReportSuccess(ctx context.Context, check Check, from string) error {
	body, err := requestBody(check, &event{Type: eventTypeUpdateComplete, Result: eventResultSuccessReboot, PreviousVersion: from})
	if err != nil {
		return err
	}

	data, err := c.post(ctx, check.Server, body)
	if err != nil {
		return fmt.Errorf("report a finished update: %w", err)
	}

	return acknowledged(data, check.AppID)
}

func (c *Client) post(ctx context.Context, server string, body []byte) ([]byte, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, server, bytes.NewReader(body))
	if err != nil {
		return nil, fmt.Errorf("build request: %w", err)
	}

	req.Header.Set("Content-Type", "application/xml")

	resp, err := c.HTTP.Do(req)
	if err != nil {
		if notSent(err) {
			return nil, fmt.Errorf("send request: %w: %w", ErrNotSent, err)
		}

		return nil, fmt.Errorf("send request: %w", err)
	}
	defer resp.Body.Close() //nolint:errcheck // Best-effort close of HTTP response body.

	switch {
	case resp.StatusCode >= 400 && resp.StatusCode < 500:
		return nil, fmt.Errorf("HTTP %d: %w", resp.StatusCode, ErrNotOmaha)
	case resp.StatusCode < 200 || resp.StatusCode > 299:
		return nil, fmt.Errorf("HTTP %d", resp.StatusCode)
	}

	data, err := io.ReadAll(io.LimitReader(resp.Body, maxResponseBytes+1))
	if err != nil {
		return nil, fmt.Errorf("read response: %w", err)
	}

	// Cut short, it would be read as a body that isn't Omaha.
	if len(data) > maxResponseBytes {
		return nil, fmt.Errorf("the response is longer than %d bytes", maxResponseBytes)
	}

	return data, nil
}

// The Omaha events that report an update's end, as the agent writes them:
// update complete, with an error result, or with a success after a restart.
const (
	eventTypeUpdateComplete  = "3"
	eventResultError         = "0"
	eventResultSuccessReboot = "2"
)

type event struct {
	Type            string `xml:"eventtype,attr"`
	Result          string `xml:"eventresult,attr"`
	PreviousVersion string `xml:"previousversion,attr"`
}

type request struct {
	XMLName   xml.Name `xml:"request"`
	Protocol  string   `xml:"protocol,attr"`
	IsMachine string   `xml:"ismachine,attr"`
	SessionID string   `xml:"sessionid,attr"`
	OS        struct {
		Platform string `xml:"platform,attr"`
		Version  string `xml:"version,attr"`
		Arch     string `xml:"arch,attr"`
	} `xml:"os"`
	App struct {
		AppID       string    `xml:"appid,attr"`
		Version     string    `xml:"version,attr"`
		Track       string    `xml:"track,attr"`
		MachineID   string    `xml:"machineid,attr"`
		Event       *event    `xml:"event"`
		UpdateCheck *struct{} `xml:"updatecheck"`
	} `xml:"app"`
}

// requestBody returns a request as the agent writes it: a new session ID, the
// os element carrying the app's version, and one app with either an
// updatecheck or, without one, the event.
func requestBody(check Check, ev *event) ([]byte, error) {
	if check.Server == "" || check.AppID == "" || check.Track == "" || check.MachineID == "" || check.Version == "" {
		return nil, errors.New("a request to Nebraska needs a server, app ID, track, machine ID, and version")
	}

	if check.Arch != "amd64" && check.Arch != "aarch64" {
		return nil, fmt.Errorf("architecture %q isn't amd64 or aarch64", check.Arch)
	}

	var r request

	r.Protocol = protocolVersion
	r.IsMachine = "1"
	r.SessionID = uuid.NewString()
	r.OS.Platform = "linux"
	r.OS.Version = check.Version
	r.OS.Arch = check.Arch
	r.App.AppID = check.AppID
	r.App.Version = check.Version
	r.App.Track = check.Track
	r.App.MachineID = check.MachineID

	if ev != nil {
		r.App.Event = ev
	} else {
		r.App.UpdateCheck = &struct{}{}
	}

	data, err := xml.Marshal(r)
	if err != nil {
		return nil, fmt.Errorf("encode the request: %w", err)
	}

	return append([]byte(xml.Header), data...), nil
}

type response struct {
	XMLName xml.Name      `xml:"response"`
	Apps    []appResponse `xml:"app"`
}

type appResponse struct {
	AppID  string `xml:"appid,attr"`
	Status string `xml:"status,attr"`
	Events []struct {
		Status string `xml:"status,attr"`
	} `xml:"event"`
	UpdateCheck *struct {
		Status   string `xml:"status,attr"`
		Manifest *struct {
			Version string `xml:"version,attr"`
		} `xml:"manifest"`
	} `xml:"updatecheck"`
}

// interpret reads Nebraska's answer as the agent does (interpret_check in its
// core/nebraska/client.rs).
func interpret(data []byte, appID string) (Result, error) {
	app, err := appOf(data, appID)
	if err != nil {
		return Result{}, err
	}

	switch app.Status {
	case "ok":
	case statusUpdateInProgress:
		return Result{Kind: InProgress}, nil
	default:
		return Result{Kind: Refused, Status: app.Status}, nil
	}

	if app.UpdateCheck == nil {
		return Result{}, errors.New("update check response has no updatecheck")
	}

	switch app.UpdateCheck.Status {
	case "noupdate":
		return Result{Kind: NoUpdate}, nil
	case "ok":
		if app.UpdateCheck.Manifest == nil || app.UpdateCheck.Manifest.Version == "" {
			return Result{}, errors.New("update check response offers an update without a version")
		}

		return Result{Kind: Granted, Version: app.UpdateCheck.Manifest.Version}, nil
	default:
		return Result{Kind: Unusable, Status: app.UpdateCheck.Status}, nil
	}
}

// acknowledged checks that Nebraska acknowledged the event, as the agent does
// (require_events_accepted in its core/nebraska/client.rs). Nebraska skips the
// events of an app or track it doesn't know, and says why in the app's status.
func acknowledged(data []byte, appID string) error {
	app, err := appOf(data, appID)
	if err != nil {
		return err
	}

	for _, ev := range app.Events {
		if ev.Status != "ok" {
			return fmt.Errorf("the event was rejected: %s", ev.Status)
		}
	}

	if len(app.Events) > 0 {
		return nil
	}

	if app.Status != "ok" && app.Status != statusUpdateInProgress {
		return fmt.Errorf("the event was skipped: %s", app.Status)
	}

	return errors.New("the event wasn't acknowledged")
}

// appOf returns the response's one app, which must be appID. A body that's
// plainly something else, such as a web page or JSON, didn't come from
// Nebraska's Omaha endpoint. One that's empty, or an Omaha response that can't
// be read, may be Nebraska's answer cut short.
func appOf(data []byte, appID string) (appResponse, error) {
	var resp response
	if err := xml.Unmarshal(data, &resp); err != nil {
		if notOmaha(data) {
			return appResponse{}, fmt.Errorf("decode the response: %w: %w", ErrNotOmaha, err)
		}

		return appResponse{}, fmt.Errorf("decode the response: %w", err)
	}

	if len(resp.Apps) != 1 || !strings.EqualFold(resp.Apps[0].AppID, appID) {
		return appResponse{}, fmt.Errorf("the response doesn't have exactly one app %s", appID)
	}

	return resp.Apps[0], nil
}

// notOmaha reports whether body is plainly not an Omaha response: it isn't
// markup at all, or its first element, read as leniently as a web page, isn't
// a response.
func notOmaha(body []byte) bool {
	body = bytes.TrimSpace(body)
	if len(body) == 0 {
		return false
	}

	if body[0] != '<' {
		return true
	}

	decoder := xml.NewDecoder(bytes.NewReader(body))
	decoder.Strict = false
	decoder.AutoClose = xml.HTMLAutoClose
	decoder.Entity = xml.HTMLEntity

	for {
		token, err := decoder.Token()
		if err != nil {
			return false
		}

		if start, ok := token.(xml.StartElement); ok {
			return start.Name.Local != "response"
		}
	}
}

// Arch returns Nebraska's spelling of a Node's kubernetes.io/arch label, as the
// agent spells it: Nebraska doesn't know arm64, and would put such a node in an
// amd64 group.
func Arch(kubernetesArch string) (string, error) {
	switch kubernetesArch {
	case "amd64":
		return "amd64", nil
	case "arm64":
		return "aarch64", nil
	default:
		return "", fmt.Errorf("architecture %q isn't supported", kubernetesArch)
	}
}
