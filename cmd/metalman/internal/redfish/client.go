// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package redfish

import (
	"context"
	"crypto/tls"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"net/http"
	"net/url"
	"strings"
	"time"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
)

// ErrUnsupported indicates the BMC does not support the requested operation.
var ErrUnsupported = errors.New("not supported by BMC")

// ErrPowerCapRefused indicates that clearing a power cap was refused because
// the rack or slot reports an active power limit, alert, throttle, or
// unhealthy power shelf.
var ErrPowerCapRefused = errors.New("refusing to clear power cap")

const (
	// DefaultPowerCapLimitWatts is the static power limit ceiling written when
	// cycling a rack-manager slot's power limit to clear a latched cap.
	DefaultPowerCapLimitWatts = 6000

	// MaxPowerCapLimitWatts is the maximum valid power limit value supported by
	// rack-manager firmware (65535 is an unset sentinel).
	MaxPowerCapLimitWatts = 32767
)

// ValidatePowerCapLimitWatts validates the watts ceiling used when cycling a
// rack-manager slot's static power limit.
func ValidatePowerCapLimitWatts(limitWatts int) error {
	if limitWatts < 1 || limitWatts > MaxPowerCapLimitWatts {
		return fmt.Errorf("power cap limitWatts must be between 1 and %d, got %d", MaxPowerCapLimitWatts, limitWatts)
	}

	return nil
}

var errTLSCertPin = errors.New("TLS certificate pin verification failed")

type responseError struct {
	method string
	path   string
	status int
	body   []byte
	cause  error
}

func redfishResponseError(method, path string, status int, body []byte, cause error) error {
	return &responseError{
		method: method,
		path:   path,
		status: status,
		body:   append([]byte(nil), body...),
		cause:  cause,
	}
}

func (e *responseError) Error() string {
	if len(e.body) == 0 {
		return fmt.Sprintf("Redfish %s %s returned HTTP %d", e.method, e.path, e.status)
	}

	return fmt.Sprintf("Redfish %s %s returned HTTP %d: %s", e.method, e.path, e.status, e.body)
}

func (e *responseError) Unwrap() error {
	return e.cause
}

// PowerState represents the power state of a Redfish system.
type PowerState string

const (
	PowerOn  PowerState = "On"
	PowerOff PowerState = "Off"

	// Redfish transition states reported while power is changing.
	powerTurningOn  PowerState = "PoweringOn"
	powerTurningOff PowerState = "PoweringOff"
)

// ResetType represents a Redfish ComputerSystem.Reset action type.
type ResetType string

const (
	ResetForceOff     ResetType = "ForceOff"
	ResetForceRestart ResetType = "ForceRestart"
	ResetOn           ResetType = "On"
)

// BootTarget represents a Redfish boot source override target.
type BootTarget string

const (
	BootTargetNone     BootTarget = "None"
	BootTargetCd       BootTarget = "Cd"
	BootTargetUsbCd    BootTarget = "UsbCd"
	BootTargetPxe      BootTarget = "Pxe"
	BootTargetHdd      BootTarget = "Hdd"
	BootTargetUefiHTTP BootTarget = "UefiHttp"
)

// BootEnabled represents a Redfish boot source override enabled mode.
type BootEnabled string

const (
	BootContinuous BootEnabled = "Continuous"
	BootOnce       BootEnabled = "Once"
	BootDisabled   BootEnabled = "Disabled"
)

// BootMode represents a Redfish boot source override mode.
type BootMode string

const (
	BootModeUEFI BootMode = "UEFI"
)

// BootConfig holds the current boot source override configuration.
type BootConfig struct {
	Target         BootTarget
	Enabled        BootEnabled
	Mode           BootMode
	UefiHTTPSource string
	HasHTTPBootURI bool
}

// StaticIPv4Config holds static host NIC settings for Redfish EthernetInterface.
type StaticIPv4Config struct {
	MAC        string
	Address    string
	SubnetMask string
	Gateway    string
	DNS        []string
}

const biosHTTPBootURIAttribute = "UrlBootFile"

const (
	biosDHCPv4Attribute         = "Dhcpv4"
	biosDHCPv4DisabledValue     = "Disabled"
	biosIPv4AddressAttribute    = "Ipv4Address"
	biosIPv4SubnetMaskAttribute = "Ipv4SubnetMask"
	biosIPv4GatewayAttribute    = "Ipv4Gateway"
	biosIPv4PrimaryDNSAttribute = "Ipv4PrimaryDNS"
)

// Client provides Redfish operations against a single BMC.
// Created via Pool.Get or Dial. Must be closed when no longer needed.
type Client struct {
	session    *bmcSession
	deviceID   string
	rack       *rackManager
	systemPath string
}

// Dial connects to a BMC and returns a ready-to-use Client.
// It creates a Redfish session (falling back to basic auth) and
// resolves the device ID. The caller must call Close when done.
func Dial(ctx context.Context, url, certSHA256, user, pass, deviceID string) (*Client, error) {
	if certSHA256 == "" {
		return nil, fmt.Errorf("no trusted Redfish certificate fingerprint: %w", errTLSCertPin)
	}

	if err := validateHTTPSURL(url); err != nil {
		return nil, err
	}

	httpClient := newVerifiedHTTPClient(certSHA256)
	s := &bmcSession{
		httpClient: httpClient,
		baseURL:    url,
		user:       user,
		pass:       pass,
	}

	rack, inconclusive, err := detectRackManager(ctx, s)
	if err != nil {
		httpClient.CloseIdleConnections()
		return nil, err
	}

	if rack != nil {
		return &Client{session: s, deviceID: rack.slot, rack: rack}, nil
	}

	token, location, err := createSession(ctx, httpClient, url, user, pass)
	if err != nil {
		slog.InfoContext(ctx, "Redfish session not available, using basic auth", "url", url, "err", err)
	} else {
		s.token = token
		s.location = location
	}

	id, systemPath, err := resolveSystem(ctx, s, deviceID)
	if err != nil {
		s.close()
		return nil, err
	}

	// Do not cache an unverified standard BMC after a transient rack probe failure.
	if inconclusive {
		if err := validateFallbackSystem(ctx, s, id); err != nil {
			s.close()
			httpClient.CloseIdleConnections()

			return nil, fmt.Errorf("validating standard BMC after inconclusive rack detection: %w", err)
		}
	}

	slog.InfoContext(ctx, "Redfish dialed BMC", "url", url, "device", id)

	return &Client{session: s, deviceID: id, systemPath: systemPath}, nil
}

// Close releases the client's Redfish session.
func (c *Client) Close() {
	c.session.close()

	if c.rack != nil {
		c.session.httpClient.CloseIdleConnections()
	}
}

// PowerState returns the current power state of the system.
func (c *Client) PowerState(ctx context.Context) (PowerState, error) {
	if c.rack != nil {
		return c.rackPowerState(ctx)
	}

	path := c.system()

	resp, err := c.session.send(ctx, http.MethodGet, path, nil, standardHeader(""))
	if err != nil {
		return "", err
	}

	if resp.status != http.StatusOK {
		return "", redfishResponseError(http.MethodGet, path, resp.status, resp.data, nil)
	}

	var result struct {
		PowerState PowerState `json:"PowerState"`
	}
	if err := json.Unmarshal(resp.data, &result); err != nil {
		return "", fmt.Errorf("parsing power state: %w", err)
	}

	slog.InfoContext(ctx, "Redfish read power state", "device", c.deviceID, "powerState", result.PowerState)

	return result.PowerState, nil
}

// Reset sends a ComputerSystem.Reset action.
func (c *Client) Reset(ctx context.Context, resetType ResetType) error {
	if c.rack != nil {
		if resetType != ResetForceOff && resetType != ResetOn {
			return ErrUnsupported
		}

		op := recoveryNone
		if resetType == ResetOn {
			op = recoveryResetOn
		}

		return c.rackMutate(ctx, http.MethodPost, rackSystemPath+"/Actions/ComputerSystem.Reset", map[string]ResetType{"ResetType": resetType}, op)
	}

	path, err := c.resetTarget(ctx, resetType)
	if err != nil {
		return err
	}

	body := map[string]ResetType{"ResetType": resetType}

	resp, err := c.modify(ctx, http.MethodPost, path, body)
	if err != nil {
		return err
	}

	if !isSuccessStatus(resp.status) || licenseRequired(resp.data) {
		return fmt.Errorf("reset %s failed: %w", resetType, actionError(http.MethodPost, path, resp))
	}

	slog.InfoContext(ctx, "Redfish reset", "device", c.deviceID, "resetType", resetType)

	return nil
}

// GetBootConfig returns the current boot source override configuration.
func (c *Client) GetBootConfig(ctx context.Context) (BootConfig, error) {
	if c.rack != nil {
		return c.rackBootConfig(ctx)
	}

	path := fmt.Sprintf("/redfish/v1/Systems/%s", c.deviceID)

	data, status, err := c.session.do(ctx, http.MethodGet, path, nil)
	if err != nil {
		return BootConfig{}, err
	}

	if status != http.StatusOK {
		return BootConfig{}, redfishResponseError(http.MethodGet, path, status, data, nil)
	}

	var system struct {
		Boot struct {
			BootSourceOverrideTarget  BootTarget      `json:"BootSourceOverrideTarget"`
			BootSourceOverrideEnabled BootEnabled     `json:"BootSourceOverrideEnabled"`
			BootSourceOverrideMode    BootMode        `json:"BootSourceOverrideMode"`
			HTTPBootURI               json.RawMessage `json:"HttpBootUri"`
		} `json:"Boot"`
	}
	if err := json.Unmarshal(data, &system); err != nil {
		return BootConfig{}, fmt.Errorf("parsing system boot config: %w", err)
	}

	config := BootConfig{
		Target:         system.Boot.BootSourceOverrideTarget,
		Enabled:        system.Boot.BootSourceOverrideEnabled,
		Mode:           system.Boot.BootSourceOverrideMode,
		HasHTTPBootURI: system.Boot.HTTPBootURI != nil,
	}
	if system.Boot.HTTPBootURI != nil && string(system.Boot.HTTPBootURI) != "null" {
		if err := json.Unmarshal(system.Boot.HTTPBootURI, &config.UefiHTTPSource); err != nil {
			return BootConfig{}, fmt.Errorf("parsing system HTTP boot URI: %w", err)
		}
	}

	slog.InfoContext(ctx, "Redfish read boot config", "device", c.deviceID, "target", config.Target, "enabled", config.Enabled, "mode", config.Mode)

	return config, nil
}

// SetBootOverride sets the boot source override target and enabled mode.
// Returns ErrUnsupported if the BMC does not support the PATCH.
func (c *Client) SetBootOverride(ctx context.Context, target BootTarget, enabled BootEnabled) error {
	if c.rack != nil {
		if target != BootTargetPxe && target != BootTargetHdd {
			return ErrUnsupported
		}

		if enabled == BootDisabled {
			return c.DisableBootOverride(ctx)
		}

		if enabled != BootContinuous && enabled != BootOnce {
			return ErrUnsupported
		}

		return c.rackSetBoot(ctx, string(target))
	}

	path := fmt.Sprintf("/redfish/v1/Systems/%s", c.deviceID)

	body := map[string]any{
		"Boot": map[string]string{
			"BootSourceOverrideTarget":  string(target),
			"BootSourceOverrideEnabled": string(enabled),
		},
	}

	data, status, err := c.session.do(ctx, http.MethodPatch, path, body)
	if err != nil {
		return err
	}

	if isUnsupportedStatus(status) {
		return redfishResponseError(http.MethodPatch, path, status, data, ErrUnsupported)
	}

	if !isSuccessStatus(status) {
		return redfishResponseError(http.MethodPatch, path, status, data, nil)
	}

	slog.InfoContext(ctx, "Redfish set boot override", "device", c.deviceID, "target", target, "enabled", enabled)

	return nil
}

// SetHTTPBootOverride sets a persistent Redfish UEFI HTTP boot override.
// Returns ErrUnsupported if the BMC does not support the PATCH.
func (c *Client) SetHTTPBootOverride(ctx context.Context, bootURL string) error {
	if c.rack != nil {
		return ErrUnsupported
	}

	path := fmt.Sprintf("/redfish/v1/Systems/%s", c.deviceID)

	body := map[string]any{
		"Boot": map[string]string{
			"BootSourceOverrideTarget":  string(BootTargetUefiHTTP),
			"BootSourceOverrideEnabled": string(BootContinuous),
			"BootSourceOverrideMode":    string(BootModeUEFI),
			"HttpBootUri":               bootURL,
		},
	}

	data, status, err := c.session.do(ctx, http.MethodPatch, path, body)
	if err != nil {
		return err
	}

	if isUnsupportedStatus(status) {
		return redfishResponseError(http.MethodPatch, path, status, data, ErrUnsupported)
	}

	if !isSuccessStatus(status) {
		return redfishResponseError(http.MethodPatch, path, status, data, nil)
	}

	slog.InfoContext(ctx, "Redfish set HTTP boot override", "device", c.deviceID, "bootURL", bootURL)

	return nil
}

// GetBIOSHTTPBootURI returns the pending BIOS UEFI HTTP boot URI.
// Returns ErrUnsupported if the BMC does not support BIOS settings.
func (c *Client) GetBIOSHTTPBootURI(ctx context.Context) (string, error) {
	if c.rack != nil {
		return "", ErrUnsupported
	}

	path := fmt.Sprintf("/redfish/v1/Systems/%s/Bios/Settings", c.deviceID)

	data, status, err := c.session.do(ctx, http.MethodGet, path, nil)
	if err != nil {
		return "", err
	}

	if isUnsupportedStatus(status) {
		return "", redfishResponseError(http.MethodGet, path, status, data, ErrUnsupported)
	}

	if status != http.StatusOK {
		return "", redfishResponseError(http.MethodGet, path, status, data, nil)
	}

	var result struct {
		Attributes struct {
			HTTPBootURI string `json:"UrlBootFile"`
		} `json:"Attributes"`
	}
	if err := json.Unmarshal(data, &result); err != nil {
		return "", fmt.Errorf("parsing BIOS HTTP boot URI: %w", err)
	}

	slog.InfoContext(ctx, "Redfish read BIOS HTTP boot URI", "device", c.deviceID, "bootURI", result.Attributes.HTTPBootURI)

	return result.Attributes.HTTPBootURI, nil
}

// SetBIOSHTTPBootURI sets the pending BIOS UEFI HTTP boot URI.
// Returns ErrUnsupported if the BMC does not support BIOS settings.
func (c *Client) SetBIOSHTTPBootURI(ctx context.Context, bootURL string) error {
	if c.rack != nil {
		return ErrUnsupported
	}

	path := fmt.Sprintf("/redfish/v1/Systems/%s/Bios/Settings", c.deviceID)
	body := map[string]any{
		"Attributes": map[string]string{
			biosHTTPBootURIAttribute: bootURL,
		},
	}

	data, status, err := c.session.do(ctx, http.MethodPatch, path, body)
	if err != nil {
		return err
	}

	if isUnsupportedStatus(status) {
		return redfishResponseError(http.MethodPatch, path, status, data, ErrUnsupported)
	}

	if !isSuccessStatus(status) {
		return redfishResponseError(http.MethodPatch, path, status, data, nil)
	}

	slog.InfoContext(ctx, "Redfish set BIOS HTTP boot URI", "device", c.deviceID, "bootURL", bootURL)

	return nil
}

// SetBIOSStaticIPv4 sets pending BIOS UEFI HTTP boot IPv4 settings.
// Returns ErrUnsupported if the BMC does not support BIOS settings.
func (c *Client) SetBIOSStaticIPv4(ctx context.Context, config StaticIPv4Config) error {
	if c.rack != nil {
		return ErrUnsupported
	}

	if err := ValidateStaticIPv4Config(config); err != nil {
		return err
	}

	path := fmt.Sprintf("/redfish/v1/Systems/%s/Bios/Settings", c.deviceID)

	attributes := map[string]string{
		biosDHCPv4Attribute:         biosDHCPv4DisabledValue,
		biosIPv4AddressAttribute:    config.Address,
		biosIPv4SubnetMaskAttribute: config.SubnetMask,
		biosIPv4GatewayAttribute:    config.Gateway,
	}
	for _, dns := range config.DNS {
		if net.ParseIP(dns).To4() != nil {
			attributes[biosIPv4PrimaryDNSAttribute] = dns

			break
		}
	}

	body := map[string]any{
		"Attributes": attributes,
	}

	data, status, err := c.session.do(ctx, http.MethodPatch, path, body)
	if err != nil {
		return err
	}

	if isUnsupportedStatus(status) {
		return redfishResponseError(http.MethodPatch, path, status, data, ErrUnsupported)
	}

	if !isSuccessStatus(status) {
		return redfishResponseError(http.MethodPatch, path, status, data, nil)
	}

	slog.InfoContext(ctx, "Redfish set BIOS static IPv4", "device", c.deviceID, "address", config.Address)

	return nil
}

// SetStaticIPv4 configures a host EthernetInterface with static IPv4 settings.
// The interface is selected by MACAddress or PermanentMACAddress.
// Returns ErrUnsupported if the BMC does not expose writable EthernetInterface resources.
func (c *Client) SetStaticIPv4(ctx context.Context, config StaticIPv4Config) error {
	if c.rack != nil {
		return ErrUnsupported
	}

	mac, err := normalizeMAC(config.MAC)
	if err != nil {
		return err
	}

	if err := ValidateStaticIPv4Config(config); err != nil {
		return err
	}

	path, err := c.findEthernetInterfacePath(ctx, mac)
	if err != nil {
		return err
	}

	address := map[string]string{
		"Address":    config.Address,
		"SubnetMask": config.SubnetMask,
	}
	if config.Gateway != "" {
		address["Gateway"] = config.Gateway
	}

	body := map[string]any{
		"DHCPv4": map[string]bool{
			"DHCPEnabled": false,
		},
		"IPv4StaticAddresses": []map[string]string{address},
	}
	if len(config.DNS) > 0 {
		body["StaticNameServers"] = config.DNS
	}

	data, status, err := c.session.do(ctx, http.MethodPatch, path, body)
	if err != nil {
		return err
	}

	if isUnsupportedStatus(status) {
		return redfishResponseError(http.MethodPatch, path, status, data, ErrUnsupported)
	}

	if !isSuccessStatus(status) {
		return redfishResponseError(http.MethodPatch, path, status, data, nil)
	}

	slog.InfoContext(ctx, "Redfish set static IPv4", "device", c.deviceID, "mac", mac, "address", config.Address, "path", path)

	return nil
}

// DisableBootOverride disables the boot source override.
// Returns ErrUnsupported if the BMC does not support disabling.
func (c *Client) DisableBootOverride(ctx context.Context) error {
	if c.rack != nil {
		return c.rackSetBoot(ctx, "None")
	}

	path := fmt.Sprintf("/redfish/v1/Systems/%s", c.deviceID)

	body := map[string]any{
		"Boot": map[string]string{
			"BootSourceOverrideEnabled": string(BootDisabled),
		},
	}

	data, status, err := c.session.do(ctx, http.MethodPatch, path, body)
	if err != nil {
		return err
	}

	if isUnsupportedStatus(status) {
		return redfishResponseError(http.MethodPatch, path, status, data, ErrUnsupported)
	}

	if !isSuccessStatus(status) {
		return redfishResponseError(http.MethodPatch, path, status, data, nil)
	}

	slog.InfoContext(ctx, "Redfish disabled boot override", "device", c.deviceID)

	return nil
}

// ClearPowerCap clears a latched out-of-band power cap by cycling the slot's
// static power limit on and back off at limitWatts (or
// DefaultPowerCapLimitWatts when limitWatts is zero). Returns ErrUnsupported
// on BMCs that do not expose rack-manager power-limit actions, and
// ErrPowerCapRefused when the rack or slot reports an active power limit,
// alert, throttle, or unhealthy power shelf.
func (c *Client) ClearPowerCap(ctx context.Context, limitWatts int) error {
	if c.rack == nil {
		return ErrUnsupported
	}

	return c.rackClearPowerCap(ctx, limitWatts)
}

func (c *Client) findEthernetInterfacePath(ctx context.Context, mac string) (string, error) {
	systemPath := fmt.Sprintf("/redfish/v1/Systems/%s", c.deviceID)

	data, status, err := c.session.do(ctx, http.MethodGet, systemPath, nil)
	if err != nil {
		return "", err
	}

	if status != http.StatusOK {
		return "", redfishResponseError(http.MethodGet, systemPath, status, data, nil)
	}

	var system struct {
		EthernetInterfaces struct {
			ODataID string `json:"@odata.id"`
		} `json:"EthernetInterfaces"`
	}
	if err := json.Unmarshal(data, &system); err != nil {
		return "", fmt.Errorf("parsing system EthernetInterfaces link: %w", err)
	}

	collectionPath, err := redfishPathFromODataID(system.EthernetInterfaces.ODataID, systemPath)
	if err != nil {
		return "", fmt.Errorf("system EthernetInterfaces link missing: %w", ErrUnsupported)
	}

	data, status, err = c.session.do(ctx, http.MethodGet, collectionPath, nil)
	if err != nil {
		return "", err
	}

	if isUnsupportedStatus(status) {
		return "", redfishResponseError(http.MethodGet, collectionPath, status, data, ErrUnsupported)
	}

	if status != http.StatusOK {
		return "", redfishResponseError(http.MethodGet, collectionPath, status, data, nil)
	}

	var collection struct {
		Members []struct {
			ODataID string `json:"@odata.id"`
		} `json:"Members"`
	}
	if err := json.Unmarshal(data, &collection); err != nil {
		return "", fmt.Errorf("parsing EthernetInterfaces collection: %w", err)
	}

	for _, member := range collection.Members {
		interfacePath, err := redfishPathFromODataID(member.ODataID, collectionPath)
		if err != nil {
			return "", fmt.Errorf("parsing EthernetInterface member link: %w", err)
		}

		data, status, err = c.session.do(ctx, http.MethodGet, interfacePath, nil)
		if err != nil {
			return "", err
		}

		if status != http.StatusOK {
			return "", redfishResponseError(http.MethodGet, interfacePath, status, data, nil)
		}

		var ethernetInterface struct {
			MACAddress          string `json:"MACAddress"`
			PermanentMACAddress string `json:"PermanentMACAddress"`
		}
		if err := json.Unmarshal(data, &ethernetInterface); err != nil {
			return "", fmt.Errorf("parsing EthernetInterface %s: %w", interfacePath, err)
		}

		if macMatches(mac, ethernetInterface.MACAddress) || macMatches(mac, ethernetInterface.PermanentMACAddress) {
			return interfacePath, nil
		}
	}

	return "", fmt.Errorf("no Redfish Ethernet interface found for MAC %s", mac)
}

// ValidateStaticIPv4Config validates the IP fields in a static network configuration.
func ValidateStaticIPv4Config(config StaticIPv4Config) error {
	if err := validateIPv4Field("address", config.Address, true); err != nil {
		return err
	}

	if err := validateIPv4Field("subnet mask", config.SubnetMask, true); err != nil {
		return err
	}

	if err := validateIPv4Field("gateway", config.Gateway, false); err != nil {
		return err
	}

	for _, dns := range config.DNS {
		if err := validateIPField("DNS server", dns); err != nil {
			return err
		}
	}

	return nil
}

func validateIPv4Field(name, value string, required bool) error {
	if value == "" && !required {
		return nil
	}

	if ip := net.ParseIP(value); ip == nil || ip.To4() == nil {
		return fmt.Errorf("invalid static IPv4 %s %q", name, value)
	}

	return nil
}

func validateIPField(name, value string) error {
	if ip := net.ParseIP(value); ip == nil {
		return fmt.Errorf("invalid IP %s %q", name, value)
	}

	return nil
}

func macMatches(target, candidate string) bool {
	candidate, err := normalizeMAC(candidate)
	if err != nil {
		return false
	}

	return candidate == target
}

func normalizeMAC(value string) (string, error) {
	mac, err := net.ParseMAC(value)
	if err != nil {
		return "", fmt.Errorf("invalid MAC address %q: %w", value, err)
	}

	return mac.String(), nil
}

func redfishPathFromODataID(id, basePath string) (string, error) {
	id = strings.TrimSpace(id)
	if id == "" {
		return "", fmt.Errorf("empty @odata.id")
	}

	u, err := url.Parse(id)
	if err != nil {
		return "", err
	}

	if !u.IsAbs() && !strings.HasPrefix(id, "/") {
		base, err := url.Parse(basePath)
		if err != nil {
			return "", err
		}

		u = base.ResolveReference(u)
	}

	path := u.EscapedPath()
	if path == "" {
		return "", fmt.Errorf("empty @odata.id path")
	}

	if u.RawQuery != "" {
		path += "?" + u.RawQuery
	}

	if !strings.HasPrefix(path, "/") {
		path = "/" + path
	}

	return path, nil
}

func validateHTTPSURL(rawURL string) error {
	u, err := url.Parse(rawURL)
	if err != nil {
		return fmt.Errorf("parsing Redfish URL: %w", err)
	}

	if u.Scheme != "https" {
		return fmt.Errorf("redfish URL must use https")
	}

	if u.Hostname() == "" {
		return fmt.Errorf("redfish URL must include a host")
	}

	return nil
}

// ObserveUntrustedCertificate performs a TLS handshake with the Redfish endpoint and
// returns the SHA-256 fingerprint of its certificate. It does not send an
// HTTP request or credentials, and it does not verify the certificate. The
// result is untrusted until an administrator copies it into the Machine spec.
func ObserveUntrustedCertificate(ctx context.Context, rawURL string) (string, error) {
	if err := validateHTTPSURL(rawURL); err != nil {
		return "", err
	}

	u, err := url.Parse(rawURL)
	if err != nil {
		return "", fmt.Errorf("parsing Redfish URL: %w", err)
	}

	port := u.Port()
	if port == "" {
		port = "443"
	}

	var observedFingerprint string

	dialer := &tls.Dialer{
		NetDialer: &net.Dialer{Timeout: 30 * time.Second},
		Config: &tls.Config{
			// Observation deliberately accepts any certificate. The caller
			// records the fingerprint for an administrator to verify.
			InsecureSkipVerify: true, //nolint:gosec // Deliberate trust discovery.
			VerifyConnection: func(cs tls.ConnectionState) error {
				if len(cs.PeerCertificates) == 0 {
					return fmt.Errorf("no TLS peer certificates")
				}

				observedFingerprint = v1alpha3.SHA256Fingerprint(cs.PeerCertificates[0].Raw)

				return nil
			},
		},
	}

	dialCtx, cancel := context.WithTimeout(ctx, 30*time.Second)
	defer cancel()

	conn, err := dialer.DialContext(dialCtx, "tcp", net.JoinHostPort(u.Hostname(), port))
	if err != nil {
		return "", fmt.Errorf("connecting to Redfish endpoint: %w", err)
	}
	defer conn.Close() //nolint:errcheck // Best-effort close of TLS connection.

	if observedFingerprint == "" {
		return "", fmt.Errorf("no TLS peer certificates")
	}

	fingerprint := observedFingerprint

	slog.InfoContext(ctx, "Redfish observed TLS cert fingerprint", "url", rawURL, "fingerprint", fingerprint)

	return fingerprint, nil
}

// newVerifiedHTTPClient returns an *http.Client that only trusts the certificate
// with the given SHA-256 fingerprint.
func newVerifiedHTTPClient(certSHA256 string) *http.Client {
	return &http.Client{
		Timeout: 30 * time.Second,
		Transport: &http.Transport{
			TLSClientConfig: &tls.Config{
				InsecureSkipVerify: true,
				VerifyConnection: func(cs tls.ConnectionState) error {
					if len(cs.PeerCertificates) == 0 {
						return fmt.Errorf("no TLS peer certificates: %w", errTLSCertPin)
					}

					fp := v1alpha3.SHA256Fingerprint(cs.PeerCertificates[0].Raw)
					if fp != certSHA256 {
						return fmt.Errorf("TLS cert SHA256 mismatch: got %s, want %s: %w", fp, certSHA256, errTLSCertPin)
					}

					return nil
				},
			},
		},
	}
}

func validateFallbackSystem(ctx context.Context, s *bmcSession, deviceID string) error {
	path := fmt.Sprintf("/redfish/v1/Systems/%s", deviceID)

	data, status, err := s.do(ctx, http.MethodGet, path, nil)
	if err != nil {
		return err
	}

	if status != http.StatusOK {
		return redfishResponseError(http.MethodGet, path, status, data, nil)
	}

	var system struct {
		ID      string          `json:"Id"`
		ODataID string          `json:"@odata.id"`
		Error   json.RawMessage `json:"error"`
	}
	if err := json.Unmarshal(data, &system); err != nil {
		return fmt.Errorf("parsing fallback system: %w", err)
	}

	if system.Error != nil || (strings.TrimSpace(system.ID) == "" && strings.TrimSpace(system.ODataID) == "") {
		return fmt.Errorf("invalid fallback system response from %s", path)
	}

	return nil
}

// resolveSystem follows the first advertised ComputerSystem unless an ID is set.
func resolveSystem(ctx context.Context, s *bmcSession, deviceID string) (string, string, error) {
	if deviceID != "" {
		return deviceID, "/redfish/v1/Systems/" + deviceID, nil
	}

	resp, err := s.send(ctx, http.MethodGet, "/redfish/v1/Systems", nil, standardHeader(""))
	if err != nil {
		return "", "", err
	}

	if resp.status != http.StatusOK {
		return "", "", redfishResponseError(http.MethodGet, "/redfish/v1/Systems", resp.status, resp.data, nil)
	}

	var collection struct {
		Members []struct {
			ODataID string `json:"@odata.id"`
		} `json:"Members"`
	}
	if err := json.Unmarshal(resp.data, &collection); err != nil {
		return "", "", fmt.Errorf("parsing Systems collection: %w", err)
	}

	if len(collection.Members) == 0 {
		return "", "", fmt.Errorf("no members in /redfish/v1/Systems")
	}

	path, err := resourcePath(collection.Members[0].ODataID, "/redfish/v1/Systems")
	if err != nil {
		return "", "", fmt.Errorf("parsing Systems member link: %w", err)
	}

	idPath, _, _ := strings.Cut(resourceRequestPath(path), "?")

	id := idPath[strings.LastIndex(idPath, "/")+1:]
	if id == "" {
		return "", "", fmt.Errorf("invalid Systems member link %q", collection.Members[0].ODataID)
	}

	return id, path, nil
}

// isSuccessStatus returns true for HTTP status codes indicating success.
func isSuccessStatus(code int) bool {
	return code == http.StatusOK || code == http.StatusNoContent || code == http.StatusAccepted
}

// isUnsupportedStatus returns true for HTTP status codes that indicate the BMC
// permanently does not support the requested resource or operation. Per the
// Redfish specification (DSP0266 §8.3):
//   - 400: request body contains unsupported property values
//   - 404: resource does not exist
//   - 405: resource exists but does not support the HTTP method
//   - 410: resource has been permanently removed
//   - 501: service does not implement the HTTP method at all
func isUnsupportedStatus(code int) bool {
	return code == http.StatusBadRequest ||
		code == http.StatusNotFound ||
		code == http.StatusMethodNotAllowed ||
		code == http.StatusGone ||
		code == http.StatusNotImplemented
}
