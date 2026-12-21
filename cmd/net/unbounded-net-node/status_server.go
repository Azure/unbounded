// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"bytes"
	"context"
	"crypto/tls"
	"crypto/x509"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"reflect"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/coder/websocket"
	"github.com/vishvananda/netlink"
	"golang.org/x/sys/unix"
	"golang.zx2c4.com/wireguard/wgctrl/wgtypes"
	"google.golang.org/protobuf/proto"
	"k8s.io/client-go/kubernetes"
	"k8s.io/client-go/tools/cache"
	"k8s.io/klog/v2"

	unboundednetv1alpha1 "github.com/Azure/unbounded/api/net/v1alpha1"
	"github.com/Azure/unbounded/cmd/net/internal/metrics"
	unboundednetnetlink "github.com/Azure/unbounded/cmd/net/internal/netlink"
	statusproto "github.com/Azure/unbounded/cmd/net/internal/status/proto"
	statusv1alpha1 "github.com/Azure/unbounded/cmd/net/internal/status/v1alpha1"
)

const routingTableRefreshBackstop = 30 * time.Second

var routeSubscribeWithOptions = netlink.RouteSubscribeWithOptions

// nodeHealthState holds the shared state for health and status endpoints
type nodeHealthState struct {
	statusServer          *nodeStatusServer      // Set once WireGuard state is available
	informersSynced       []cache.InformerSynced // Informer HasSynced funcs for readiness
	gatewayInformersReady func() (bool, string)

	nodeName          string
	siteName          string
	pubKey            string
	podCIDRs          []string
	verifiedIPAMCIDRs []string
	isGateway         bool

	cniManaged            bool
	cniReady              bool
	cniReason             string
	cniLastLogTime        time.Time
	transientErrors       []NodeError
	statusTransportWg     *sync.WaitGroup
	statusTransportCancel context.CancelFunc
	statusTransportStop   sync.Once
	details               *nodeDetailState
	mu                    sync.RWMutex
}

func (h *nodeHealthState) setStatusServer(srv *nodeStatusServer) {
	h.mu.Lock()
	defer h.mu.Unlock()

	h.statusServer = srv
}

func (h *nodeHealthState) getStatusServer() *nodeStatusServer {
	h.mu.RLock()
	defer h.mu.RUnlock()

	return h.statusServer
}

func (h *nodeHealthState) setStatusTransportLifecycle(wg *sync.WaitGroup, cancel context.CancelFunc) {
	h.mu.Lock()
	defer h.mu.Unlock()

	h.statusTransportWg = wg
	h.statusTransportCancel = cancel
}

func (h *nodeHealthState) stopStatusPublishers() {
	h.statusTransportStop.Do(func() {
		h.mu.RLock()
		cancel := h.statusTransportCancel
		wg := h.statusTransportWg
		h.mu.RUnlock()

		if cancel != nil {
			cancel()
		}

		if wg != nil {
			wg.Wait()
		}

		h.mu.RLock()
		details := h.details
		h.mu.RUnlock()

		if details != nil {
			details.stop()
		}
	})
}

func (h *nodeHealthState) setBootstrapSnapshot(nodeName, siteName, pubKey string, podCIDRs []string, isGateway bool) {
	h.mu.Lock()
	defer h.mu.Unlock()

	h.nodeName = nodeName
	h.siteName = siteName
	h.pubKey = pubKey

	h.podCIDRs = append([]string(nil), podCIDRs...)
	h.isGateway = isGateway
}

func (h *nodeHealthState) beginManagedCNI(bridgeName string) {
	h.mu.Lock()
	defer h.mu.Unlock()

	h.cniManaged = true
	h.cniReady = false
	h.cniReason = fmt.Sprintf("CNI configuration pending; remaining unready bridge=%s", bridgeName)
}

func (h *nodeHealthState) setCNIAssignment(podCIDRs []string) {
	h.mu.Lock()
	defer h.mu.Unlock()

	h.podCIDRs = append([]string(nil), podCIDRs...)
}

func (h *nodeHealthState) beginCNIWrite(bridgeName string, podCIDRs []string) {
	h.mu.Lock()
	defer h.mu.Unlock()

	h.podCIDRs = append([]string(nil), podCIDRs...)

	h.cniManaged = true
	if h.cniReady || h.cniReason == "" {
		h.cniReason = fmt.Sprintf("CNI configuration pending; remaining unready bridge=%s", bridgeName)
	}

	h.cniReady = false
}

func (h *nodeHealthState) setCNIBlocked(reason string) {
	h.mu.Lock()

	now := time.Now()
	changed := h.cniReason != reason
	h.cniManaged = true
	h.cniReady = false
	h.cniReason = reason

	shouldLog := changed || h.cniLastLogTime.IsZero() || now.Sub(h.cniLastLogTime) >= cniBlockReminderInterval
	if shouldLog {
		h.cniLastLogTime = now
	}
	h.mu.Unlock()

	if shouldLog {
		klog.Warning(reason)
	}
}

func (h *nodeHealthState) setCNIReady(bridgeName string, podCIDRs []string) {
	h.mu.Lock()
	wasBlocked := h.cniManaged && !h.cniReady
	previousReason := h.cniReason
	h.cniManaged = true
	h.cniReady = true
	h.cniReason = ""
	h.cniLastLogTime = time.Time{}

	h.podCIDRs = append([]string(nil), podCIDRs...)
	h.verifiedIPAMCIDRs = append([]string(nil), podCIDRs...)
	h.mu.Unlock()

	if wasBlocked {
		klog.Infof("CNI configuration recovered; readiness restored: bridge=%s assignedPodCIDRs=%v previousReason=%q", bridgeName, podCIDRs, previousReason)
	}
}

func (h *nodeHealthState) markCNIUnmanaged() {
	h.mu.Lock()
	defer h.mu.Unlock()

	h.cniManaged = false
	h.cniReady = true
	h.cniReason = ""
}

func (h *nodeHealthState) cniReadiness() (ready bool, reason string) {
	h.mu.RLock()
	defer h.mu.RUnlock()

	if !h.cniManaged {
		return true, ""
	}

	return h.cniReady, h.cniReason
}

func (h *nodeHealthState) cniNeedsWrite() bool {
	ready, _ := h.cniReadiness()

	return !ready
}

func (h *nodeHealthState) getStatusSnapshot() *NodeStatusResponse {
	h.mu.RLock()
	srv := h.statusServer
	nodeName := h.nodeName
	siteName := h.siteName
	pubKey := h.pubKey
	podCIDRs := append([]string(nil), h.podCIDRs...)
	isGateway := h.isGateway
	cniManaged := h.cniManaged
	cniReady := h.cniReady
	cniReason := h.cniReason
	transientErrors := append([]NodeError(nil), h.transientErrors...)
	h.mu.RUnlock()

	var status *NodeStatusResponse
	if srv != nil {
		status = srv.getNodeStatus()
	} else {
		status = &NodeStatusResponse{
			Timestamp: time.Now(),
			NodeInfo: NodeInfo{
				Name:      nodeName,
				SiteName:  siteName,
				IsGateway: isGateway,
				PodCIDRs:  podCIDRs,
				BuildInfo: nodeAgentBuildInfo(),
			},
		}
		if pubKey != "" {
			status.NodeInfo.WireGuard = &WireGuardStatusInfo{PublicKey: pubKey}
		}
	}

	status.NodeErrors = mergeNodeErrors(status.NodeErrors, filterExpiredNodeErrors(transientErrors, time.Now(), time.Minute))

	status.NodeErrors = removeNodeErrorsByType(status.NodeErrors, configPodCIDRGuard)
	if cniManaged && !cniReady && cniReason != "" {
		status.NodeErrors = append(status.NodeErrors, NodeError{Type: configPodCIDRGuard, Message: cniReason})
	}

	return status
}

func mergeNodeErrors(existing, additions []NodeError) []NodeError {
	result := append([]NodeError(nil), existing...)

	for _, addition := range additions {
		replaced := false

		for i := range result {
			if result[i].Type == addition.Type && result[i].Message == addition.Message {
				result[i] = addition
				replaced = true

				break
			}
		}

		if !replaced {
			result = append(result, addition)
		}
	}

	return result
}

func removeNodeErrorsByType(errors []NodeError, errorType string) []NodeError {
	filtered := make([]NodeError, 0, len(errors))
	for _, nodeError := range errors {
		if nodeError.Type != errorType {
			filtered = append(filtered, nodeError)
		}
	}

	return filtered
}

const (
	serviceAccountTokenPath = "/var/run/secrets/kubernetes.io/serviceaccount/token"
	hmacTokenEndpointPath   = "/apis/status.net.unbounded-cloud.io/v1alpha1/token/node"
	directHMACTokenPath     = "/token/node"
	nodeIdentityTokenHeader = "X-Unbounded-Node-Token"
)

// hmacTokenManager manages the HMAC authentication token for the node agent.
// It prefers direct controller exchange with aggregated API fallback and
// refreshes tokens before expiry or on 401 responses.
type hmacTokenManager struct {
	mu          sync.Mutex
	token       string
	issuedAt    time.Time
	expiresAt   time.Time
	nodeName    string
	saTokenPath string
	tokenURLs   []string
	client      *http.Client
}

// hmacTokenResponse is the JSON response from the token endpoint.
type hmacTokenResponse struct {
	Token     string    `json:"token"`
	ExpiresAt time.Time `json:"expiresAt"`
	NodeName  string    `json:"nodeName"`
}

// newHMACTokenManager creates a token manager that prefers direct controller
// token exchange and falls back to the aggregated API endpoint.
func newHMACTokenManager(nodeName string) *hmacTokenManager {
	tokenURLs := make([]string, 0, 2)

	if host := strings.TrimSpace(os.Getenv("UNBOUNDED_NET_CONTROLLER_SERVICE_HOST")); host != "" {
		port := strings.TrimSpace(os.Getenv("UNBOUNDED_NET_CONTROLLER_SERVICE_PORT"))
		if port == "" {
			port = "9999"
		}

		tokenURLs = append(tokenURLs, "https://"+net.JoinHostPort(host, port)+directHMACTokenPath)
	}

	host := strings.TrimSpace(os.Getenv("KUBERNETES_SERVICE_HOST"))

	port := strings.TrimSpace(os.Getenv("KUBERNETES_SERVICE_PORT"))
	if port == "" {
		port = "443"
	}

	if host != "" {
		tokenURLs = append(tokenURLs, "https://"+net.JoinHostPort(host, port)+hmacTokenEndpointPath)
	}

	return &hmacTokenManager{
		nodeName:    nodeName,
		saTokenPath: serviceAccountTokenPath,
		tokenURLs:   tokenURLs,
		client:      newTokenExchangeHTTPClient(),
	}
}

func newTokenExchangeHTTPClient() *http.Client {
	client := newStatusPushHTTPClient(10 * time.Second)
	client.CheckRedirect = func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }

	return client
}

// getToken returns the current HMAC token, requesting a new one if needed.
func (tm *hmacTokenManager) getToken() (string, error) {
	tm.mu.Lock()
	defer tm.mu.Unlock()

	if tm.token != "" && !tm.expiresAt.IsZero() {
		// Refresh when 75% of the token lifetime has elapsed (i.e., only
		// 25% of the lifetime remains).
		lifetime := tm.expiresAt.Sub(tm.issuedAt)

		refreshAt := tm.issuedAt.Add(lifetime * 3 / 4)
		if time.Now().Before(refreshAt) {
			return tm.token, nil
		}
	}

	if err := tm.requestToken(); err != nil {
		// If we have a cached token that hasn't expired yet, use it.
		if tm.token != "" && time.Now().Before(tm.expiresAt) {
			klog.V(2).Infof("HMAC token refresh failed, using cached token: %v", err)
			return tm.token, nil
		}

		return "", err
	}

	return tm.token, nil
}

// invalidate marks the current token as expired, forcing a re-request.
func (tm *hmacTokenManager) invalidate() {
	tm.mu.Lock()
	defer tm.mu.Unlock()

	tm.token = ""
	tm.issuedAt = time.Time{}
	tm.expiresAt = time.Time{}
}

// requestToken calls the token endpoint to get a new HMAC token.
// Must be called with tm.mu held.
func (tm *hmacTokenManager) requestToken() error {
	saToken, err := os.ReadFile(tm.saTokenPath)
	if err != nil {
		return fmt.Errorf("read service account token: %w", err)
	}

	body, err := json.Marshal(map[string]string{
		"serviceAccountToken": strings.TrimSpace(string(saToken)),
	})
	if err != nil {
		return fmt.Errorf("marshal token request: %w", err)
	}

	if len(tm.tokenURLs) == 0 {
		return fmt.Errorf("no HMAC token endpoints are configured")
	}

	var endpointErrors []string

	for _, tokenURL := range tm.tokenURLs {
		req, err := http.NewRequest(http.MethodPost, tokenURL, bytes.NewReader(body))
		if err != nil {
			endpointErrors = append(endpointErrors, fmt.Sprintf("%s: create request: %v", tokenURL, err))
			continue
		}

		req.Header.Set("Content-Type", "application/json")
		req.Header.Set("Authorization", "Bearer "+strings.TrimSpace(string(saToken)))

		resp, err := tm.client.Do(req)
		if err != nil {
			endpointErrors = append(endpointErrors, fmt.Sprintf("%s: %v", tokenURL, err))
			continue
		}

		respBody, readErr := io.ReadAll(resp.Body)
		closeErr := resp.Body.Close()

		if readErr != nil {
			endpointErrors = append(endpointErrors, fmt.Sprintf("%s: read response: %v", tokenURL, readErr))
			continue
		}

		if closeErr != nil {
			endpointErrors = append(endpointErrors, fmt.Sprintf("%s: close response: %v", tokenURL, closeErr))
			continue
		}

		if resp.StatusCode != http.StatusOK {
			endpointErrors = append(endpointErrors, fmt.Sprintf("%s: returned %d: %s", tokenURL, resp.StatusCode, strings.TrimSpace(string(respBody))))
			continue
		}

		var tokenResp hmacTokenResponse
		if err := json.Unmarshal(respBody, &tokenResp); err != nil {
			endpointErrors = append(endpointErrors, fmt.Sprintf("%s: unmarshal response: %v", tokenURL, err))
			continue
		}

		if tokenResp.Token == "" {
			endpointErrors = append(endpointErrors, fmt.Sprintf("%s: returned empty token", tokenURL))
			continue
		}

		if tokenResp.NodeName != tm.nodeName {
			endpointErrors = append(endpointErrors, fmt.Sprintf("%s: returned token for node %q, expected %q", tokenURL, tokenResp.NodeName, tm.nodeName))
			continue
		}

		tm.token = tokenResp.Token
		tm.issuedAt = time.Now()
		tm.expiresAt = tokenResp.ExpiresAt
		klog.V(2).Infof("HMAC token acquired from %s, expires at %s", tokenURL, tm.expiresAt.Format(time.RFC3339))

		return nil
	}

	return fmt.Errorf("all HMAC token endpoints failed: %s", strings.Join(endpointErrors, "; "))
}

func newHealthMux(healthState *nodeHealthState) *http.ServeMux {
	mux := http.NewServeMux()

	metrics.Register(mux)

	// /healthz - liveness probe: is the process alive and serving?
	mux.HandleFunc("/healthz", func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)

		if _, err := w.Write([]byte("ok")); err != nil {
			klog.V(4).Infof("healthz write failed: %v", err)
		}
	})

	// /readyz - readiness probe: informers synced and route manager ready
	mux.HandleFunc("/readyz", func(w http.ResponseWriter, _ *http.Request) {
		for _, synced := range healthState.informersSynced {
			if !synced() {
				w.WriteHeader(http.StatusServiceUnavailable)

				if _, err := w.Write([]byte("informer caches not synced")); err != nil {
					klog.V(4).Infof("readyz write failed: %v", err)
				}

				return
			}
		}

		if healthState.gatewayInformersReady != nil {
			if ready, reason := healthState.gatewayInformersReady(); !ready {
				w.WriteHeader(http.StatusServiceUnavailable)

				if _, err := w.Write([]byte(reason)); err != nil {
					klog.V(4).Infof("readyz write failed: %v", err)
				}

				return
			}
		}

		if ready, reason := healthState.cniReadiness(); !ready {
			w.WriteHeader(http.StatusServiceUnavailable)

			if _, err := w.Write([]byte(reason)); err != nil {
				klog.V(4).Infof("readyz write failed: %v", err)
			}

			return
		}

		w.WriteHeader(http.StatusOK)

		if _, err := w.Write([]byte("ok")); err != nil {
			klog.V(4).Infof("readyz write failed: %v", err)
		}
	})

	// /status/json - JSON status endpoint
	mux.HandleFunc("/status/json", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")

		if err := json.NewEncoder(w).Encode(healthState.getStatusSnapshot()); err != nil {
			klog.V(4).Infof("status json encode failed: %v", err)
		}
	})

	// /status - JSON status endpoint (same as /status/json)
	mux.HandleFunc("/status", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")

		if err := json.NewEncoder(w).Encode(healthState.getStatusSnapshot()); err != nil {
			klog.V(4).Infof("status json encode failed: %v", err)
		}
	})

	// Same local routing and authentication policy as the full status endpoint.
	mux.HandleFunc("/status/summary", healthState.handleStatusSummary)

	return mux
}

func startHealthServer(port int, healthState *nodeHealthState) {
	addr := fmt.Sprintf(":%d", port)
	klog.Infof("Starting health server on %s", addr)

	httpMiddleware := metrics.NewHTTPMiddleware("unbounded_cni_node")

	server := &http.Server{
		Addr:              addr,
		Handler:           httpMiddleware.Wrap("all", localStatusOnly(newHealthMux(healthState))),
		ReadHeaderTimeout: 10 * time.Second,
	}
	if err := server.ListenAndServe(); err != nil && err != http.ErrServerClosed {
		klog.Errorf("Health server error: %v", err)
	}
}

const (
	statusWSAPIServerModeNever    = "never"
	statusWSAPIServerModeFallback = "fallback"
	// Preferred is a compatibility alias for direct-first fallback behavior.
	statusWSAPIServerModePreferred     = "preferred"
	defaultAggregatedNodeStatusWSURL   = "wss://$(KUBERNETES_SERVICE_HOST)/apis/status.net.unbounded-cloud.io/v1alpha1/status/nodews"
	defaultAggregatedNodeStatusPushURL = "https://$(KUBERNETES_SERVICE_HOST)/apis/status.net.unbounded-cloud.io/v1alpha1/status/push"
	directRecoveryProbeMultiplier      = 3
	serviceAccountCACertPath           = "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt"
	legacyAggregatedStatusAPIPath      = "/apis/net.unbounded-cloud.io/v1alpha1/status/"
	currentAggregatedStatusAPIPath     = "/apis/status.net.unbounded-cloud.io/v1alpha1/status/"
	statusWSModeNone                   = int32(0)
	statusWSModeDirect                 = int32(1)
	statusWSModeFallback               = int32(2)
)

func startStatusPublishers(ctx context.Context, cfg *config, healthState *nodeHealthState) *sync.WaitGroup {
	publisherCtx, cancel := context.WithCancel(ctx)
	wsConnected := &atomic.Bool{}
	wsMode := &atomic.Int32{}
	fallbackWSEnabled := &atomic.Bool{}
	apiPushEnabled := &atomic.Bool{}
	closeFallbackWS := &atomic.Bool{}

	wg := &sync.WaitGroup{}
	wg.Add(2)
	healthState.setStatusTransportLifecycle(wg, cancel)
	healthState.detailState().start(publisherCtx, cfg.NodeName, healthState.getStatusSnapshot)

	go func() {
		defer wg.Done()

		startStatusWebSocketPusher(publisherCtx, cfg, healthState, wsConnected, wsMode, fallbackWSEnabled, apiPushEnabled, closeFallbackWS)
	}()
	go func() {
		defer wg.Done()

		startStatusPusher(publisherCtx, cfg, healthState, wsConnected, wsMode, fallbackWSEnabled, apiPushEnabled, closeFallbackWS)
	}()

	return wg
}

// newStatusPushHTTPClient trusts the mounted controller CA for direct HTTPS
// and the service account CA for API server fallback. Kubernetes replaces the
// projected CA file during rotation, so each new TLS request checks the mount.
func newStatusPushHTTPClient(timeout time.Duration) *http.Client {
	return newStatusPushHTTPClientWithCAPaths(timeout, nodeServingCAPath, serviceAccountCACertPath)
}

func newStatusPushHTTPClientWithCAPaths(timeout time.Duration, controllerCAPath, clusterCAPath string) *http.Client {
	return &http.Client{
		Timeout: timeout,
		Transport: &mountedCATransport{
			plain:            http.DefaultTransport.(*http.Transport).Clone(), //nolint:errcheck
			controllerCAPath: controllerCAPath,
			clusterCAPath:    clusterCAPath,
		},
	}
}

type mountedCATransport struct {
	mu               sync.Mutex
	plain            *http.Transport
	secure           *http.Transport
	controllerCAPath string
	clusterCAPath    string
	controllerCA     []byte
	clusterCA        []byte
}

func (t *mountedCATransport) RoundTrip(req *http.Request) (*http.Response, error) {
	if req.URL.Scheme != "https" {
		return t.plain.RoundTrip(req)
	}

	controllerCA, err := os.ReadFile(t.controllerCAPath)
	if err != nil {
		return nil, fmt.Errorf("read mounted controller CA: %w", err)
	}

	clusterCA, err := os.ReadFile(t.clusterCAPath)
	if err != nil && !os.IsNotExist(err) {
		return nil, fmt.Errorf("read service account CA: %w", err)
	}

	t.mu.Lock()
	if t.secure == nil || !bytes.Equal(t.controllerCA, controllerCA) || !bytes.Equal(t.clusterCA, clusterCA) {
		roots := x509.NewCertPool()
		if !roots.AppendCertsFromPEM(controllerCA) {
			t.mu.Unlock()
			return nil, fmt.Errorf("invalid mounted controller CA")
		}

		if len(clusterCA) > 0 && !roots.AppendCertsFromPEM(clusterCA) {
			t.mu.Unlock()
			return nil, fmt.Errorf("invalid service account CA")
		}

		secure := t.plain.Clone()

		secure.TLSClientConfig = &tls.Config{MinVersion: tls.VersionTLS12, RootCAs: roots}
		if t.secure != nil {
			t.secure.CloseIdleConnections()
		}

		t.secure = secure
		t.controllerCA = controllerCA
		t.clusterCA = clusterCA
	}

	secure := t.secure
	t.mu.Unlock()

	return secure.RoundTrip(req)
}

func expandKubernetesServiceHost(rawURL string) string {
	host := strings.TrimSpace(os.Getenv("KUBERNETES_SERVICE_HOST"))
	if host == "" {
		return rawURL
	}

	// JoinHostPort brackets IPv6 even when the template omits a port.
	urlHost := strings.TrimSuffix(net.JoinHostPort(host, ""), ":")

	return strings.NewReplacer(
		"[$(KUBERNETES_SERVICE_HOST)]", urlHost,
		"[${KUBERNETES_SERVICE_HOST}]", urlHost,
		"$(KUBERNETES_SERVICE_HOST)", urlHost,
		"${KUBERNETES_SERVICE_HOST}", urlHost,
	).Replace(rawURL)
}

func parseStatusWSAPIServerMode(mode string) (string, error) {
	normalized := strings.ToLower(strings.TrimSpace(mode))
	if normalized == "" {
		normalized = statusWSAPIServerModeFallback
	}

	switch normalized {
	case statusWSAPIServerModeNever, statusWSAPIServerModeFallback, statusWSAPIServerModePreferred:
		return normalized, nil
	default:
		return "", fmt.Errorf("invalid status websocket API server mode %q (expected never, fallback, preferred)", mode)
	}
}

// normalizeAggregatedStatusAPIURL rewrites legacy aggregated API group URLs to the current status group.
func normalizeAggregatedStatusAPIURL(rawURL string) string {
	if strings.Contains(rawURL, legacyAggregatedStatusAPIPath) {
		return strings.Replace(rawURL, legacyAggregatedStatusAPIPath, currentAggregatedStatusAPIPath, 1)
	}

	return rawURL
}

func setAggregatedNodeTokenHeaders(headers http.Header, token string) {
	if token == "" {
		return
	}

	headers.Set("Authorization", "Bearer "+token)
	headers.Set(nodeIdentityTokenHeader, token)
}

func resolveStatusPushAPIServerURL(cfg *config) string {
	if cfg.StatusWSAPIServerURL != "" {
		normalizedWSURL := normalizeAggregatedStatusAPIURL(cfg.StatusWSAPIServerURL)
		if normalizedWSURL != cfg.StatusWSAPIServerURL {
			klog.V(2).Infof("Status push: rewrote legacy aggregated API URL from %q to %q", cfg.StatusWSAPIServerURL, normalizedWSURL)
		}

		pushURL := strings.Replace(normalizedWSURL, "/status/nodews", "/status/push", 1)
		if strings.HasPrefix(pushURL, "wss://") {
			pushURL = "https://" + strings.TrimPrefix(pushURL, "wss://")
		} else if strings.HasPrefix(pushURL, "ws://") {
			pushURL = "http://" + strings.TrimPrefix(pushURL, "ws://")
		}

		return expandKubernetesServiceHost(pushURL)
	}

	return expandKubernetesServiceHost(defaultAggregatedNodeStatusPushURL)
}

// resolveDirectStatusPushURL resolves the direct controller push endpoint.
func resolveDirectStatusPushURL(cfg *config) string {
	if cfg.StatusPushURL != "" {
		return cfg.StatusPushURL
	}

	host := os.Getenv("UNBOUNDED_NET_CONTROLLER_SERVICE_HOST")
	port := os.Getenv("UNBOUNDED_NET_CONTROLLER_SERVICE_PORT")

	if host == "" {
		return ""
	}

	if port == "" {
		port = "9999"
	}

	return "https://" + net.JoinHostPort(host, port) + "/status/push"
}

// resolveDirectStatusWebSocketURL resolves the direct controller websocket endpoint.
func resolveDirectStatusWebSocketURL(cfg *config) string {
	if cfg.StatusWSURL != "" {
		return cfg.StatusWSURL
	}

	host := os.Getenv("UNBOUNDED_NET_CONTROLLER_SERVICE_HOST")
	port := os.Getenv("UNBOUNDED_NET_CONTROLLER_SERVICE_PORT")

	if host == "" {
		return ""
	}

	if port == "" {
		port = "9999"
	}

	return "wss://" + net.JoinHostPort(host, port) + "/status/nodews"
}

// statusDirectRecoveryProbeInterval returns how often fallback websocket sessions probe direct recovery.
func statusDirectRecoveryProbeInterval(statusPushInterval time.Duration) time.Duration {
	if statusPushInterval <= 0 {
		statusPushInterval = 10 * time.Second
	}

	return statusPushInterval * directRecoveryProbeMultiplier
}

// isAPIServerStatusWebSocketURL reports whether the websocket endpoint is the aggregated API server path.
func isAPIServerStatusWebSocketURL(endpointURL string) bool {
	return strings.Contains(endpointURL, "/apis/")
}

func isStatusAPIServerFallbackAllowed(startedAt, directDownSince, now time.Time, startupDelay time.Duration, hasDirectPath bool) bool {
	if !hasDirectPath || startupDelay <= 0 {
		return true
	}

	if directDownSince.IsZero() {
		return false
	}

	if now.Before(directDownSince) {
		return false
	}

	return now.Sub(directDownSince) >= startupDelay
}

func resolveStatusWebSocketURLs(cfg *config, allowAPIServerFallback bool) []string {
	if cfg.StatusWSURL != "" {
		return []string{cfg.StatusWSURL}
	}

	mode, err := parseStatusWSAPIServerMode(cfg.StatusWSAPIServerMode)
	if err != nil {
		klog.Warningf("Status websocket: %v; using fallback mode", err)

		mode = statusWSAPIServerModeFallback
	}

	if !allowAPIServerFallback {
		mode = statusWSAPIServerModeNever
	}

	urls := make([]string, 0, 2)

	if directURL := resolveDirectStatusWebSocketURL(cfg); directURL != "" {
		urls = append(urls, directURL)
	}

	apiserverURL := cfg.StatusWSAPIServerURL
	if apiserverURL == "" {
		apiserverURL = defaultAggregatedNodeStatusWSURL
	}

	apiserverURL = normalizeAggregatedStatusAPIURL(apiserverURL)
	apiserverURL = expandKubernetesServiceHost(apiserverURL)

	switch mode {
	case statusWSAPIServerModeNever:
		// Keep direct controller websocket only.
	default:
		if apiserverURL != "" {
			urls = append(urls, apiserverURL)
		}
	}

	seen := make(map[string]struct{}, len(urls))

	uniqueURLs := make([]string, 0, len(urls))
	for _, endpointURL := range urls {
		if endpointURL == "" {
			continue
		}

		if _, exists := seen[endpointURL]; exists {
			continue
		}

		seen[endpointURL] = struct{}{}
		uniqueURLs = append(uniqueURLs, endpointURL)
	}

	return uniqueURLs
}

func resolveFallbackStatusWebSocketURL(cfg *config, directWSURL string) string {
	urls := resolveStatusWebSocketURLs(cfg, true)
	for _, endpointURL := range urls {
		if endpointURL == "" || endpointURL == directWSURL {
			continue
		}

		return endpointURL
	}

	return ""
}

func stripPeerStats(status *NodeStatusResponse) *NodeStatusResponse {
	clone := *status
	clone.Timestamp = time.Time{}

	if status.HealthCheck != nil {
		health := *status.HealthCheck
		health.CheckedAt = time.Time{}
		clone.HealthCheck = &health
	}

	clone.Peers = make([]WireGuardPeerStatus, 0, len(status.Peers))
	for _, peer := range status.Peers {
		peerCopy := peer
		peerCopy.Tunnel.RxBytes = 0
		peerCopy.Tunnel.TxBytes = 0
		peerCopy.Tunnel.LastHandshake = time.Time{}

		if peer.HealthCheck != nil {
			health := *peer.HealthCheck
			health.Uptime, health.RTT = "", ""
			peerCopy.HealthCheck = &health
		}

		clone.Peers = append(clone.Peers, peerCopy)
	}

	return &clone
}

func peerStatsSnapshot(status *NodeStatusResponse) map[string][2]int64 {
	snapshot := make(map[string][2]int64, len(status.Peers))
	for _, peer := range status.Peers {
		key := peer.Name + "|" + peer.Tunnel.PublicKey + "|" + peer.Tunnel.Interface
		snapshot[key] = [2]int64{peer.Tunnel.RxBytes, peer.Tunnel.TxBytes}
	}

	return snapshot
}

const (
	nodeErrorTypeDirectPush      = "directPush"
	nodeErrorTypeDirectWebSocket = "directWebsocket"
	nodeErrorTypeFallbackPush    = "fallbackPush"
	nodeErrorTypeFallbackWS      = "fallbackWebsocket"
)

func appendNodeError(healthState *nodeHealthState, errorType, message string) {
	trimmedType := strings.TrimSpace(errorType)

	trimmedMessage := strings.TrimSpace(message)
	if trimmedType == "" || trimmedMessage == "" {
		return
	}

	healthState.mu.Lock()
	defer healthState.mu.Unlock()

	now := time.Now()

	// If the same error already exists, refresh its timestamp instead of appending.
	errors := healthState.transientErrors
	for i := range errors {
		if errors[i].Type == trimmedType && errors[i].Message == trimmedMessage {
			errors[i].Timestamp = now
			healthState.transientErrors = errors

			return
		}
	}

	const maxNodeErrors = 20

	errors = append(errors, NodeError{Type: trimmedType, Message: trimmedMessage, Timestamp: now})
	if len(errors) > maxNodeErrors {
		errors = append([]NodeError(nil), errors[len(errors)-maxNodeErrors:]...)
	}

	healthState.transientErrors = errors
}

// filterExpiredNodeErrors returns a copy of errors with entries older than
// maxAge removed. Errors without a timestamp are kept.
func filterExpiredNodeErrors(errors []NodeError, now time.Time, maxAge time.Duration) []NodeError {
	if len(errors) == 0 {
		return nil
	}

	result := make([]NodeError, 0, len(errors))
	for _, e := range errors {
		if !e.Timestamp.IsZero() && now.Sub(e.Timestamp) > maxAge {
			continue
		}

		result = append(result, e)
	}

	if len(result) == 0 {
		return nil
	}

	return result
}

func clearNodeErrorsByTypes(healthState *nodeHealthState, errorTypes ...string) {
	if len(errorTypes) == 0 {
		return
	}

	typeSet := make(map[string]struct{}, len(errorTypes))
	for _, errorType := range errorTypes {
		trimmed := strings.TrimSpace(errorType)
		if trimmed == "" {
			continue
		}

		typeSet[trimmed] = struct{}{}
	}

	if len(typeSet) == 0 {
		return
	}

	healthState.mu.Lock()

	if len(healthState.transientErrors) == 0 {
		healthState.mu.Unlock()
	} else {
		filtered := make([]NodeError, 0, len(healthState.transientErrors))
		for _, nodeError := range healthState.transientErrors {
			if _, remove := typeSet[nodeError.Type]; remove {
				continue
			}

			filtered = append(filtered, nodeError)
		}

		if len(filtered) == 0 {
			healthState.transientErrors = nil
		} else {
			healthState.transientErrors = filtered
		}
		healthState.mu.Unlock()
	}

	srv := healthState.getStatusServer()
	if srv == nil || srv.state == nil {
		return
	}

	srv.state.mu.Lock()
	defer srv.state.mu.Unlock()

	filtered := make([]NodeError, 0, len(srv.state.nodeErrors))
	for _, nodeError := range srv.state.nodeErrors {
		if _, remove := typeSet[nodeError.Type]; !remove {
			filtered = append(filtered, nodeError)
		}
	}

	srv.state.nodeErrors = filtered
}

func startStatusWebSocketPusher(
	ctx context.Context,
	cfg *config,
	healthState *nodeHealthState,
	wsConnected *atomic.Bool,
	wsMode *atomic.Int32,
	fallbackWSEnabled *atomic.Bool,
	apiPushEnabled *atomic.Bool,
	closeFallbackWS *atomic.Bool,
) {
	if !cfg.StatusWSEnabled {
		klog.Info("Status websocket push is disabled")

		if wsConnected != nil {
			wsConnected.Store(false)
		}

		if wsMode != nil {
			wsMode.Store(statusWSModeNone)
		}

		return
	}

	runStatusWebSocketPusher(ctx, cfg, healthState, wsConnected, wsMode, fallbackWSEnabled, apiPushEnabled, closeFallbackWS,
		newStatusPushHTTPClient(0), newHMACTokenManager(cfg.NodeName))
}

func runStatusWebSocketPusher(
	ctx context.Context,
	cfg *config,
	healthState *nodeHealthState,
	wsConnected *atomic.Bool,
	wsMode *atomic.Int32,
	fallbackWSEnabled *atomic.Bool,
	apiPushEnabled *atomic.Bool,
	closeFallbackWS *atomic.Bool,
	dialHTTPClient *http.Client,
	hmacMgr *hmacTokenManager,
) {
	details := healthState.detailState()
	// Reuse the push client's TLS trust setup so wss://KUBERNETES_SERVICE_HOST
	// can validate the cluster CA in fallback/preferred API server modes.
	// Keep timeout disabled for long-lived websocket connections.
	directWSURL := resolveDirectStatusWebSocketURL(cfg)

	// SA token reader for aggregated API server fallback paths.
	var (
		cachedSAToken string
		saTokenReadAt time.Time
	)

	const saTokenRefreshInterval = 5 * time.Minute

	getSAToken := func() string {
		if cachedSAToken != "" && time.Since(saTokenReadAt) < saTokenRefreshInterval {
			return cachedSAToken
		}

		data, err := os.ReadFile(serviceAccountTokenPath)
		if err != nil {
			klog.V(4).Infof("Status websocket: failed to read service account token: %v", err)
			return cachedSAToken
		}

		cachedSAToken = strings.TrimSpace(string(data))
		saTokenReadAt = time.Now()

		return cachedSAToken
	}

	// HMAC token manager for direct controller connections.
	getToken := func() string {
		token, err := hmacMgr.getToken()
		if err != nil {
			klog.V(2).Infof("Status websocket: failed to get HMAC token: %v", err)
			return ""
		}

		return token
	}

	criticalEvery := cfg.CriticalDeltaEvery
	if criticalEvery <= 0 {
		criticalEvery = time.Second
	}

	statsEvery := cfg.StatsDeltaEvery
	if statsEvery <= 0 {
		statsEvery = 15 * time.Second
	}

	fullSyncEvery := cfg.FullSyncEvery
	if fullSyncEvery <= 0 {
		fullSyncEvery = 2 * time.Minute
	}
	// criticalEvery and statsEvery are maximum publish rates -- we only send when
	// a snapshot actually changes; changes are batched until the next tick.
	// fullSyncEvery forces a complete status push regardless of changes.

	directBackoff := time.Second
	fallbackBackoff := time.Second

	var (
		nextDirectAttemptAt   time.Time
		nextFallbackAttemptAt time.Time
		directDownSince       time.Time
		recovered             *initializedStatusWebSocket
	)

	defer func() {
		if recovered != nil {
			recovered.cancel()

			if err := recovered.conn.CloseNow(); err != nil {
				klog.V(4).Infof("Status websocket: unused recovery connection close failed: %v", err)
			}
		}
	}()

	for {
		select {
		case <-ctx.Done():
			if wsConnected != nil {
				wsConnected.Store(false)
			}

			return
		default:
		}

		now := time.Now()

		allowAPIServerFallback := isStatusAPIServerFallbackAllowed(time.Time{}, directDownSince, now,
			cfg.StatusWSAPIServerStartupDelay, directWSURL != "")
		if !allowAPIServerFallback && fallbackWSEnabled != nil {
			allowAPIServerFallback = fallbackWSEnabled.Load()
		}

		fallbackWSURL := resolveFallbackStatusWebSocketURL(cfg, directWSURL)
		if directWSURL == "" && (!allowAPIServerFallback || fallbackWSURL == "") {
			if wsConnected != nil {
				wsConnected.Store(false)
			}

			if wsMode != nil {
				wsMode.Store(statusWSModeNone)
			}

			if allowAPIServerFallback && fallbackWSURL != "" {
				klog.Warning("Status websocket: no websocket endpoint configured, retrying")
			} else {
				klog.V(2).Infof("Status websocket: waiting %s before enabling API server fallback endpoint", cfg.StatusWSAPIServerStartupDelay)
			}

			select {
			case <-ctx.Done():
				return
			case <-time.After(5 * time.Second):
			}

			continue
		}

		type dialAttempt struct {
			url      string
			isDirect bool
			timeout  time.Duration
			headers  http.Header
		}

		type dialResult struct {
			url      string
			isDirect bool
			conn     *websocket.Conn
			err      error
		}

		attempts := make([]dialAttempt, 0, 2)

		if recovered == nil && directWSURL != "" && (nextDirectAttemptAt.IsZero() || !now.Before(nextDirectAttemptAt)) {
			h := http.Header{}
			if token := getToken(); token != "" {
				h.Set("Authorization", "Bearer "+token)
			}

			attempts = append(attempts, dialAttempt{url: directWSURL, isDirect: true, timeout: 5 * time.Second, headers: h})
		}

		if recovered == nil && allowAPIServerFallback && fallbackWSURL != "" && (nextFallbackAttemptAt.IsZero() || !now.Before(nextFallbackAttemptAt)) {
			h := http.Header{}
			setAggregatedNodeTokenHeaders(h, getSAToken())

			attempts = append(attempts, dialAttempt{url: fallbackWSURL, isDirect: false, timeout: 5 * time.Second, headers: h})
		}

		if len(attempts) == 0 && recovered == nil {
			nextAttemptAt := now.Add(time.Second)
			if !nextDirectAttemptAt.IsZero() && nextDirectAttemptAt.Before(nextAttemptAt) {
				nextAttemptAt = nextDirectAttemptAt
			}

			if !nextFallbackAttemptAt.IsZero() && nextFallbackAttemptAt.Before(nextAttemptAt) {
				nextAttemptAt = nextFallbackAttemptAt
			}

			if !allowAPIServerFallback && fallbackWSURL != "" && !directDownSince.IsZero() {
				fallbackAllowedAt := directDownSince.Add(cfg.StatusWSAPIServerStartupDelay)
				if fallbackAllowedAt.Before(nextAttemptAt) {
					nextAttemptAt = fallbackAllowedAt
				}
			}

			wait := time.Until(nextAttemptAt)
			if wait < 100*time.Millisecond {
				wait = 100 * time.Millisecond
			}

			select {
			case <-ctx.Done():
				if wsConnected != nil {
					wsConnected.Store(false)
				}

				return
			case <-time.After(wait):
			}

			continue
		}

		resultsCh := make(chan dialResult, len(attempts))
		// Use a context detached from the parent for dialing so the
		// connection survives parent cancellation long enough to send
		// a graceful close frame during shutdown.
		connCtx, connCancel := context.WithCancel(context.WithoutCancel(ctx))

		for _, attempt := range attempts {
			attempt := attempt

			go func() {
				dialCtx, cancel := context.WithTimeout(connCtx, attempt.timeout)
				defer cancel()

				candidateConn, response, dialErr := websocket.Dial(dialCtx, attempt.url, &websocket.DialOptions{
					HTTPHeader:      attempt.headers,
					HTTPClient:      dialHTTPClient,
					CompressionMode: websocket.CompressionContextTakeover,
				})
				if attempt.isDirect && response != nil && response.StatusCode == http.StatusUnauthorized {
					hmacMgr.invalidate()
				}

				resultsCh <- dialResult{url: attempt.url, isDirect: attempt.isDirect, conn: candidateConn, err: dialErr}
			}()
		}

		var (
			conn           *websocket.Conn
			wsURL          string
			directErr      error
			fallbackErr    error
			directTried    bool
			fallbackTried  bool
			successes      []dialResult
			initialStatus  *NodeStatusResponse
			initialSummary *NodeStatusOverview
		)

		if recovered != nil {
			connCancel()

			connCtx, connCancel = recovered.ctx, recovered.cancel
			initialStatus = recovered.status
			initialSummary = recovered.summary
			successes = append(successes, dialResult{url: directWSURL, isDirect: true, conn: recovered.conn})
			recovered = nil
		}

		for range attempts {
			result := <-resultsCh
			if result.isDirect {
				directTried = true

				if result.err != nil {
					directErr = result.err
				}
			} else {
				fallbackTried = true

				if result.err != nil {
					fallbackErr = result.err
				}
			}

			if result.err == nil && result.conn != nil {
				successes = append(successes, result)
			}
		}

		for _, success := range successes {
			if success.isDirect {
				conn = success.conn
				wsURL = success.url

				break
			}
		}

		if conn == nil && len(successes) > 0 {
			conn = successes[0].conn
			wsURL = successes[0].url
		}

		for _, success := range successes {
			if conn != nil && success.conn == conn {
				continue
			}

			_ = success.conn.Close(websocket.StatusNormalClosure, "alternate endpoint not selected") //nolint:errcheck
		}

		if directTried && (conn == nil || wsURL != directWSURL) {
			if directDownSince.IsZero() {
				directDownSince = now
			}

			nextDirectAttemptAt = now.Add(directBackoff)
			directBackoff = nextExponentialBackoff(directBackoff, 15*time.Second)
		}

		if fallbackTried && (conn == nil || wsURL != fallbackWSURL) {
			nextFallbackAttemptAt = now.Add(fallbackBackoff)
			fallbackBackoff = nextExponentialBackoff(fallbackBackoff, 15*time.Second)
		}

		if conn == nil {
			if wsConnected != nil {
				wsConnected.Store(false)
			}

			if wsMode != nil {
				wsMode.Store(statusWSModeNone)
			}

			klog.V(2).Infof("Status websocket: connect failed (direct=%v fallback=%v)", directErr, fallbackErr)
			connCancel()

			continue
		}

		klog.Infof("Status websocket connected: %s", wsURL)
		connectedViaAPIServer := isAPIServerStatusWebSocketURL(wsURL)
		directRecoveryBackoff := time.Second

		var (
			directRecoveryTimer *time.Timer
			directRecoveryCh    <-chan time.Time
		)

		if connectedViaAPIServer && directWSURL != "" {
			directRecoveryTimer = time.NewTimer(directRecoveryBackoff)
			directRecoveryCh = directRecoveryTimer.C
		}

		var (
			lastSentStatus       *NodeStatusResponse
			lastSentSummary      *NodeStatusOverview
			lastCriticalSnapshot *NodeStatusResponse
			acks                 statusAckState
			lastAckTimeNs        atomic.Int64
			lastWriteTime        time.Time
		)

		lastAckTimeNs.Store(time.Now().UnixNano())

		if initialStatus != nil || initialSummary != nil {
			acks.pending.Store(true)

			lastWriteTime = time.Now()
		}

		readCtx, readCancel := context.WithCancel(connCtx)

		go func() {
			defer readCancel()

			for {
				_, data, readErr := conn.Read(readCtx)
				if readErr != nil {
					klog.V(2).Infof("Status websocket: read loop closed: %v", readErr)
					return
				}

				ack, err := decodeNodeStatusAck(data)
				if err != nil {
					continue
				}

				details.receive(ack)

				if ack.IsPublicationAck() && cfg.StatusDetailMode == "summary" && !ack.SummarySupported {
					appendNodeError(healthState, nodeErrorSummaryUnsupported, "controller does not advertise summary support; full publication is disabled in summary mode")
					return
				}

				if acks.acceptAck(ack) {
					lastAckTimeNs.Store(time.Now().UnixNano())

					clearNodeErrorsByTypes(healthState, nodeErrorSummaryUnsupported)
				}
			}
		}()

		sendSummary := func(onlyChanged bool) error {
			summary := publicationSummary(healthState)
			if onlyChanged && equalPublicationSummaries(lastSentSummary, summary) {
				return nil
			}

			payload, err := marshalStatusWebSocketSummary(summary, acks.revision.Load())
			if err != nil {
				return err
			}

			acks.resync.Store(false)
			acks.pending.Store(true)

			lastWriteTime = time.Now()

			if err := conn.Write(connCtx, websocket.MessageBinary, payload); err != nil {
				return err
			}

			lastSentSummary = summary

			clearNodeErrorsByTypes(healthState, nodeErrorTypeDirectPush, nodeErrorTypeDirectWebSocket, nodeErrorTypeFallbackPush, nodeErrorTypeFallbackWS)

			return nil
		}

		sendFull := func() error {
			if cfg.StatusDetailMode == "summary" {
				return sendSummary(false)
			}

			status, payload, err := marshalStatusWebSocketFull(healthState)
			if err != nil {
				return err
			}

			acks.resync.Store(false)
			acks.pending.Store(true)

			lastWriteTime = time.Now()

			if err := conn.Write(connCtx, websocket.MessageBinary, payload); err != nil {
				return err
			}
			// A successful websocket status write confirms controller communication is healthy.
			clearNodeErrorsByTypes(healthState, nodeErrorTypeDirectPush, nodeErrorTypeDirectWebSocket, nodeErrorTypeFallbackPush, nodeErrorTypeFallbackWS)

			lastSentStatus = status
			lastCriticalSnapshot = stripPeerStats(status)

			return nil
		}

		var initialSendErr error

		if initialStatus != nil || initialSummary != nil {
			// The recovery candidate already sent its initial snapshot. Preserve its
			// delta base and let the reader consume its queued ACK without resending.
			lastSentStatus = initialStatus
			lastSentSummary = initialSummary

			if initialStatus != nil {
				lastCriticalSnapshot = stripPeerStats(initialStatus)
			}

			clearNodeErrorsByTypes(healthState, nodeErrorTypeDirectPush, nodeErrorTypeDirectWebSocket, nodeErrorTypeFallbackPush, nodeErrorTypeFallbackWS)
		} else {
			initialSendErr = sendFull()
		}

		initialSendOk := initialSendErr == nil
		if initialSendErr != nil {
			klog.V(2).Infof("Status websocket: initial full send failed: %v", initialSendErr)
		}

		if !initialSendOk {
			if wsURL == directWSURL {
				if directDownSince.IsZero() {
					directDownSince = now
				}

				nextDirectAttemptAt = time.Now().Add(directBackoff)
				directBackoff = nextExponentialBackoff(directBackoff, 15*time.Second)
			} else {
				nextFallbackAttemptAt = time.Now().Add(fallbackBackoff)
				fallbackBackoff = nextExponentialBackoff(fallbackBackoff, 15*time.Second)
			}

			if wsConnected != nil {
				wsConnected.Store(false)
			}

			if wsMode != nil {
				wsMode.Store(statusWSModeNone)
			}

			if directRecoveryTimer != nil {
				directRecoveryTimer.Stop()
			}

			readCancel()

			_ = conn.Close(websocket.StatusInternalError, "initial full send failed") //nolint:errcheck

			connCancel()

			continue
		}

		if wsURL == directWSURL {
			directBackoff = time.Second
			nextDirectAttemptAt = time.Time{}
			directDownSince = time.Time{}

			if fallbackWSEnabled != nil {
				fallbackWSEnabled.Store(false)
			}

			if closeFallbackWS != nil {
				closeFallbackWS.Store(false)
			}
		} else {
			fallbackBackoff = time.Second
			nextFallbackAttemptAt = time.Time{}
		}

		if apiPushEnabled != nil {
			apiPushEnabled.Store(false)
		}

		if wsMode != nil {
			if wsURL == directWSURL {
				wsMode.Store(statusWSModeDirect)
			} else {
				wsMode.Store(statusWSModeFallback)
			}
		}

		if wsConnected != nil {
			wsConnected.Store(true)
		}

		criticalTicker := time.NewTicker(criticalEvery)
		statsTicker := time.NewTicker(statsEvery)
		fullSyncTicker := time.NewTicker(fullSyncEvery)

		var (
			keepaliveTicker *time.Ticker
			keepaliveCh     <-chan time.Time
		)

		keepaliveFailures := 0

		if cfg.StatusWSKeepaliveInterval > 0 {
			keepaliveTicker = time.NewTicker(cfg.StatusWSKeepaliveInterval)
			keepaliveCh = keepaliveTicker.C
		}

		fallbackCloseTicker := time.NewTicker(500 * time.Millisecond)
		sendDetails := func() error {
			delivery := details.take(time.Now())
			if delivery == nil {
				return nil
			}
			defer details.finish(delivery.id)

			detailCtx, cancel := context.WithDeadline(ctx, delivery.deadline)
			defer cancel()

			return conn.Write(detailCtx, websocket.MessageBinary, details.wsPayload(cfg.NodeName, delivery))
		}

		details.wake()

	loop:
		for {
			select {
			case <-ctx.Done():
				break loop
			case <-readCtx.Done():
				break loop
			case <-details.wsWake:
				if err := sendDetails(); err != nil {
					klog.V(2).Infof("Status websocket: detail reply write failed: %v", err)
					break loop
				}
			case <-criticalTicker.C:
				if acks.pending.Load() {
					continue
				}

				if cfg.StatusDetailMode == "summary" {
					if err := sendSummary(!acks.resync.Load()); err != nil {
						break loop
					}

					continue
				}

				if acks.resync.Load() || lastSentStatus == nil {
					if err := sendFull(); err != nil {
						klog.V(2).Infof("Status websocket: resync full send failed: %v", err)
						break loop
					}

					continue
				}

				current := healthState.getStatusSnapshot()

				criticalSnapshot := stripPeerStats(current)
				if reflect.DeepEqual(lastCriticalSnapshot, criticalSnapshot) {
					continue
				}

				published := criticalStatus(lastSentStatus, current)

				delta := typedStatusDelta(lastSentStatus, published, acks.compact.Load(), false)
				if delta == nil {
					continue
				}

				message := &statusproto.NodeStatusMessage{
					Type:            "node_status_delta",
					NodeName:        current.NodeInfo.Name,
					BaseRevision:    acks.revision.Load(),
					Delta:           delta,
					SupportsDetails: true,
				}

				payload, err := proto.Marshal(message)
				if err != nil {
					continue
				}

				acks.pending.Store(true)

				lastWriteTime = time.Now()

				if err := conn.Write(connCtx, websocket.MessageBinary, payload); err != nil {
					klog.V(2).Infof("Status websocket: critical delta write failed: %v", err)
					break loop
				}

				lastSentStatus = published
				lastCriticalSnapshot = criticalSnapshot
			case <-statsTicker.C:
				if acks.pending.Load() {
					continue
				}

				if cfg.StatusDetailMode == "summary" {
					if err := sendSummary(false); err != nil {
						break loop
					}

					continue
				}

				if acks.resync.Load() || lastSentStatus == nil {
					if err := sendFull(); err != nil {
						klog.V(2).Infof("Status websocket: stats resync failed: %v", err)
						break loop
					}

					continue
				}
				// Always send a delta on the stats interval even if stats
				// appear unchanged, so the controller sees fresh timestamps.
				current := healthState.getStatusSnapshot()

				delta := typedStatusDelta(lastSentStatus, current, acks.compact.Load(), true)
				if delta == nil {
					// No computable delta -- fall back to full send.
					if err := sendFull(); err != nil {
						klog.V(2).Infof("Status websocket: stats fallback full send failed: %v", err)
						break loop
					}

					continue
				}

				wsMsg := &statusproto.NodeStatusMessage{
					Type:            "node_status_delta",
					NodeName:        current.NodeInfo.Name,
					BaseRevision:    acks.revision.Load(),
					Delta:           delta,
					SupportsDetails: true,
				}

				payload, err := proto.Marshal(wsMsg)
				if err != nil {
					continue
				}

				acks.pending.Store(true)

				lastWriteTime = time.Now()

				if err := conn.Write(connCtx, websocket.MessageBinary, payload); err != nil {
					klog.V(2).Infof("Status websocket: stats delta write failed: %v", err)
					break loop
				}

				lastSentStatus = current
				lastCriticalSnapshot = stripPeerStats(current)
			case <-fullSyncTicker.C:
				if acks.pending.Load() {
					continue
				}
				// Forced full status sync to ensure the controller has
				// complete status regardless of delta accumulation.
				if err := sendFull(); err != nil {
					klog.V(2).Infof("Status websocket: full sync send failed: %v", err)
					break loop
				}
			case <-keepaliveCh:
				// Skip ping if we received an ack recently
				lastAck := time.Unix(0, lastAckTimeNs.Load())
				if time.Since(lastAck) < cfg.StatusWSKeepaliveInterval {
					keepaliveFailures = 0
					continue
				}

				pingCtx, pingCancel := context.WithTimeout(ctx, 5*time.Second)
				pingErr := conn.Ping(pingCtx)

				pingCancel()

				if pingErr != nil {
					keepaliveFailures++
					klog.V(2).Infof("Status websocket: keepalive ping failed (node=%s): %v (consecutive failures=%d/%d)", cfg.NodeName, pingErr, keepaliveFailures, cfg.StatusWSKeepaliveFailureCount)

					if keepaliveFailures >= cfg.StatusWSKeepaliveFailureCount {
						break loop
					}

					continue
				}

				if keepaliveFailures > 0 {
					klog.V(4).Infof("Status websocket: keepalive recovered (node=%s), resetting failure count", cfg.NodeName)

					keepaliveFailures = 0
				}
			case <-directRecoveryCh:
				recovered = tryDirectRecoveryProbe(ctx, healthState, dialHTTPClient, getToken, hmacMgr.invalidate, directWSURL, cfg.NodeName, cfg.StatusDetailMode)
				if recovered != nil {
					klog.V(2).Info("Status websocket: promoting initialized direct connection from API server fallback")
					break loop
				}

				directRecoveryBackoff = nextExponentialBackoff(directRecoveryBackoff, 30*time.Second)
				if directRecoveryTimer != nil {
					directRecoveryTimer.Reset(directRecoveryBackoff)
				}
			case <-fallbackCloseTicker.C:
				if err := sendDetails(); err != nil {
					break loop
				}

				if acks.pending.Load() && time.Since(lastWriteTime) > 30*time.Second {
					klog.V(2).Info("Status websocket: status acknowledgment timed out")
					break loop
				}

				if wsURL == fallbackWSURL && closeFallbackWS != nil && closeFallbackWS.Load() {
					closeFallbackWS.Store(false)

					recovered = tryDirectRecoveryProbe(ctx, healthState, dialHTTPClient, getToken, hmacMgr.invalidate, directWSURL, cfg.NodeName, cfg.StatusDetailMode)
					if recovered != nil {
						klog.V(2).Info("Status websocket: promoting initialized direct connection after HTTP recovery")

						break loop
					}
				}
			}
		}

		if wsURL == directWSURL && ctx.Err() == nil {
			if directDownSince.IsZero() {
				directDownSince = time.Now()
			}

			nextDirectAttemptAt = time.Now().Add(directBackoff)
			directBackoff = nextExponentialBackoff(directBackoff, 15*time.Second)
		}

		criticalTicker.Stop()
		statsTicker.Stop()
		fullSyncTicker.Stop()
		fallbackCloseTicker.Stop()

		if keepaliveTicker != nil {
			keepaliveTicker.Stop()
		}

		if directRecoveryTimer != nil {
			directRecoveryTimer.Stop()
		}

		readCancel()

		if wsConnected != nil {
			wsConnected.Store(false)
		}

		if wsMode != nil {
			wsMode.Store(statusWSModeNone)
		}

		details.wake()
		// Send a graceful WebSocket close frame. Use StatusNormalClosure
		// for clean shutdown and StatusGoingAway for reconnect scenarios.
		// conn.Close has its own 5s timeout for the close handshake.
		closeCode := websocket.StatusGoingAway
		closeReason := "reconnect"

		if ctx.Err() != nil {
			closeCode = websocket.StatusNormalClosure
			closeReason = "shutdown"
		}

		_ = conn.Close(closeCode, closeReason) //nolint:errcheck

		connCancel() // tear down the detached connection context after graceful close

		if cfg.StatusDetailMode == "summary" && !acks.summary.Load() {
			if wsURL == directWSURL {
				nextDirectAttemptAt = time.Now().Add(5 * time.Second)
			} else {
				nextFallbackAttemptAt = time.Now().Add(5 * time.Second)
			}
		}

		klog.V(4).Info("Status websocket disconnected")
	}
}

func marshalStatusWebSocketFull(healthState *nodeHealthState) (*NodeStatusResponse, []byte, error) {
	status := healthState.getStatusSnapshot()
	status.NodeErrors = publicationNodeErrors(status.NodeErrors)

	payload, err := proto.Marshal(&statusproto.NodeStatusMessage{
		Type:            "node_status_full",
		NodeName:        status.NodeInfo.Name,
		Status:          nodeStatusToProto(status),
		SupportsDetails: true,
	})

	return status, payload, err
}

func marshalStatusWebSocketSummary(summary *NodeStatusOverview, revision uint64) ([]byte, error) {
	return proto.Marshal(&statusproto.NodeStatusMessage{
		Type: statusv1alpha1.NodeStatusSummaryType, NodeName: summary.NodeInfo.Name,
		BaseRevision: revision, Summary: nodeSummaryToProto(summary), SupportsDetails: true,
	})
}

type initializedStatusWebSocket struct {
	conn    *websocket.Conn
	ctx     context.Context
	cancel  context.CancelFunc
	status  *NodeStatusResponse
	summary *NodeStatusOverview
}

// tryDirectRecoveryProbe prepares the connection that will replace fallback.
// Like normal initialization, success means the initial write completed, not that
// the controller ACKed it. The publisher owns the returned connection and ACK.
func tryDirectRecoveryProbe(
	ctx context.Context,
	healthState *nodeHealthState,
	dialHTTPClient *http.Client,
	getToken func() string,
	invalidateToken func(),
	directWSURL string,
	nodeName string,
	detailMode string,
) *initializedStatusWebSocket {
	if directWSURL != "" {
		headers := http.Header{}
		if token := getToken(); token != "" {
			headers.Set("Authorization", "Bearer "+token)
		}

		probeCtx, probeCancel := context.WithTimeout(ctx, 5*time.Second)
		defer probeCancel()

		conn, response, err := websocket.Dial(probeCtx, directWSURL, &websocket.DialOptions{
			HTTPHeader:      headers,
			HTTPClient:      dialHTTPClient,
			CompressionMode: websocket.CompressionContextTakeover,
		})

		if response != nil && response.StatusCode == http.StatusUnauthorized && invalidateToken != nil {
			invalidateToken()
		}

		if err == nil {
			var (
				status  *NodeStatusResponse
				summary *NodeStatusOverview
				payload []byte
				sendErr error
			)
			if detailMode == "summary" {
				summary = publicationSummary(healthState)
				payload, sendErr = marshalStatusWebSocketSummary(summary, 0)
			} else {
				status, payload, sendErr = marshalStatusWebSocketFull(healthState)
			}

			if sendErr == nil {
				sendErr = conn.Write(probeCtx, websocket.MessageBinary, payload)
			}

			if sendErr == nil {
				connCtx, connCancel := context.WithCancel(context.WithoutCancel(ctx))

				clearNodeErrorsByTypes(healthState, nodeErrorTypeDirectPush, nodeErrorTypeDirectWebSocket)

				return &initializedStatusWebSocket{conn: conn, ctx: connCtx, cancel: connCancel, status: status, summary: summary}
			}

			if closeErr := conn.CloseNow(); closeErr != nil {
				klog.V(4).Infof("Status websocket: failed recovery connection close failed: %v", closeErr)
			}

			klog.V(4).Infof("Status websocket: direct recovery initial full send failed (node=%s): %v", nodeName, sendErr)

			return nil
		}

		klog.V(4).Infof("Status websocket: direct websocket recovery probe failed for %s: %v", directWSURL, err)
		// Don't append node errors for failed recovery probes -- the fallback
		// WS is working and these probe failures are expected during startup
		// or when the direct path is temporarily unavailable.
		return nil
	}

	// No direct websocket URL means there is no higher-priority direct path to recover to.
	return nil
}

func nextExponentialBackoff(current, max time.Duration) time.Duration {
	if current <= 0 {
		current = time.Second
	}

	if max <= 0 {
		max = 30 * time.Second
	}

	next := current * 2
	if next > max {
		return max
	}

	return next
}

func websocketHostScopeKey(wsURLs []string) string {
	hosts := make([]string, 0, len(wsURLs))
	for _, endpointURL := range wsURLs {
		parsed, err := url.Parse(endpointURL)
		if err != nil || parsed.Host == "" {
			hosts = append(hosts, endpointURL)
			continue
		}

		hosts = append(hosts, parsed.Host)
	}

	return strings.Join(hosts, ",")
}

// startStatusPusher periodically pushes this node's status to the controller.
// It acts as fallback when websocket transport is unavailable.
func startStatusPusher(
	ctx context.Context,
	cfg *config,
	healthState *nodeHealthState,
	wsConnected *atomic.Bool,
	wsMode *atomic.Int32,
	fallbackWSEnabled *atomic.Bool,
	apiPushEnabled *atomic.Bool,
	closeFallbackWS *atomic.Bool,
) {
	if !cfg.StatusPushEnabled {
		klog.Info("Status push is disabled")
		return
	}

	directPushURL := resolveDirectStatusPushURL(cfg)

	apiserverPushURL := resolveStatusPushAPIServerURL(cfg)

	wsAPIServerMode, modeErr := parseStatusWSAPIServerMode(cfg.StatusWSAPIServerMode)
	if modeErr != nil {
		klog.Warningf("Status push: %v; defaulting mode to fallback", modeErr)

		wsAPIServerMode = statusWSAPIServerModeFallback
	}

	if directPushURL == "" && wsAPIServerMode == statusWSAPIServerModeNever {
		klog.Warning("Status push: no direct controller push URL and API server mode is never; disabling status push")
		return
	}

	klog.Infof("Status push enabled: directURL=%q, apiserverURL=%q, interval=%s, apiserverInterval=%s, mode=%s, delta=%t", directPushURL, apiserverPushURL, cfg.StatusPushInterval, cfg.StatusPushAPIServerInterval, wsAPIServerMode, cfg.StatusPushDelta)

	if directPushURL == "" {
		if fallbackWSEnabled != nil {
			fallbackWSEnabled.Store(true)
		}

		if apiPushEnabled != nil {
			apiPushEnabled.Store(true)
		}
	}

	client := newStatusPushHTTPClient(5 * time.Second)

	// SA token reader for aggregated API server fallback pushes.
	var (
		cachedSAToken string
		saTokenReadAt time.Time
	)

	const saTokenRefreshInterval = 5 * time.Minute

	getSAToken := func() string {
		if cachedSAToken != "" && time.Since(saTokenReadAt) < saTokenRefreshInterval {
			return cachedSAToken
		}

		data, err := os.ReadFile(serviceAccountTokenPath)
		if err != nil {
			klog.V(4).Infof("Status push: failed to read service account token: %v", err)
			return cachedSAToken // return stale token if available
		}

		cachedSAToken = strings.TrimSpace(string(data))
		saTokenReadAt = time.Now()

		return cachedSAToken
	}

	// HMAC token manager for direct controller pushes.
	hmacMgr := newHMACTokenManager(cfg.NodeName)
	getHMACToken := func() string {
		token, err := hmacMgr.getToken()
		if err != nil {
			klog.V(2).Infof("Status push: failed to get HMAC token: %v", err)
			return ""
		}

		return token
	}

	var lastAckRevision uint64

	forceFullPush := true

	var (
		lastSentStatus            *NodeStatusResponse
		pushStateMu               sync.Mutex
		lastAPIServerPushUnix     atomic.Int64
		lastDirectPushSuccessUnix atomic.Int64
	)

	startedAt := time.Now()
	lastDirectPushSuccessUnix.Store(startedAt.UnixNano())

	var directPushDownSince time.Time

	// pushInFlight prevents overlapping pushes.
	var (
		pushInFlight atomic.Bool
		requests     sync.WaitGroup
	)
	defer requests.Wait()

	details := healthState.detailState()
	events := statusPushEvents(ctx, cfg.StatusPushInterval, details.httpWake)

	for {
		select {
		case <-ctx.Done():
			return
		case detailOnly := <-events:
			currentWSMode := statusWSModeNone
			if wsMode != nil {
				currentWSMode = wsMode.Load()
			}

			if currentWSMode == statusWSModeDirect {
				if fallbackWSEnabled != nil {
					fallbackWSEnabled.Store(false)
				}

				if apiPushEnabled != nil {
					apiPushEnabled.Store(false)
				}

				if closeFallbackWS != nil {
					closeFallbackWS.Store(false)
				}

				pushStateMu.Lock()
				directPushDownSince = time.Time{}
				pushStateMu.Unlock()
				// Clear any push errors from before the WS connected
				clearNodeErrorsByTypes(healthState, nodeErrorTypeDirectPush, nodeErrorTypeFallbackPush)

				continue
			}

			if pushInFlight.Load() {
				klog.V(3).Info("Status push: previous push still in flight, skipping this tick")
				continue
			}

			if detailOnly && currentWSMode != statusWSModeNone {
				continue
			}

			// Collect status and prepare the request body synchronously.
			collectStart := time.Now()

			var delivery *nodeDetailDelivery
			if currentWSMode == statusWSModeNone {
				delivery = details.take(time.Now())
			}

			if detailOnly && delivery == nil {
				continue
			}

			pushStateMu.Lock()
			currentForceFull := forceFullPush
			currentRevision := lastAckRevision
			previousStatus := lastSentStatus
			pushStateMu.Unlock()

			var (
				nodeStatus *NodeStatusResponse
				data       []byte
				mode       string
			)
			if delivery != nil {
				data, mode = delivery.payload, statusv1alpha1.NodeStatusDetailsType
			} else {
				var protoMsg *statusproto.NodeStatusMessage

				protoMsg, nodeStatus = collectPublication(healthState, cfg, previousStatus, currentForceFull, currentRevision)

				var err error

				data, err = proto.Marshal(protoMsg)
				if err != nil {
					klog.V(3).Infof("Status push: failed to marshal protobuf status: %v", err)
					continue
				}

				mode = protoMsg.Type
			}

			collectDuration := time.Since(collectStart)
			marshalStart := time.Now()

			body, err := details.httpBody(cfg.NodeName, delivery, data)
			if err != nil {
				if delivery != nil {
					details.finish(delivery.id)
				}

				klog.V(3).Infof("Status push: failed to gzip status: %v", err)

				continue
			}

			prepareDuration := time.Since(marshalStart)

			if collectDuration > 2*time.Second {
				klog.Warningf("Status push: getNodeStatus() took %v (marshal+gzip: %v, body: %d bytes, mode=%s)", collectDuration, prepareDuration, len(body), mode)
			} else {
				klog.V(4).Infof("Status push: collected in %v, prepared in %v (%d bytes, mode=%s)", collectDuration, prepareDuration, len(body), mode)
			}

			// Send HTTP POST in background so slow network doesn't block the ticker.
			// The ticker loop stays responsive and can fire the next push on time.
			pushInFlight.Store(true)
			requests.Add(1)

			go func(mode string, statusCopy *NodeStatusResponse) {
				defer requests.Done()
				defer func() {
					if delivery != nil {
						details.finish(delivery.id)
					}

					pushInFlight.Store(false)
					details.wake()
				}()

				postStart := time.Now()

				isAPIServerPushAllowed := func() bool {
					if wsAPIServerMode == statusWSAPIServerModeNever || apiserverPushURL == "" {
						return false
					}

					if apiPushEnabled != nil && !apiPushEnabled.Load() {
						return false
					}

					if wsMode != nil && wsMode.Load() == statusWSModeFallback {
						return false
					}

					pushStateMu.Lock()
					currentDirectPushDownSince := directPushDownSince
					pushStateMu.Unlock()

					if !isStatusAPIServerFallbackAllowed(startedAt, currentDirectPushDownSince, time.Now(), cfg.StatusWSAPIServerStartupDelay, directPushURL != "") {
						return false
					}

					if delivery != nil {
						return true
					}

					interval := cfg.StatusPushAPIServerInterval
					if interval <= 0 {
						interval = 30 * time.Second
					}

					last := lastAPIServerPushUnix.Load()
					if last == 0 {
						return true
					}

					return time.Since(time.Unix(0, last)) >= interval
				}

				postTo := func(targetURL, targetLabel string) (bool, bool) {
					pushStart := time.Now()
					requestCtx := ctx

					if delivery != nil {
						var cancel context.CancelFunc

						requestCtx, cancel = context.WithDeadline(ctx, delivery.deadline)
						defer cancel()
					}

					req, err := http.NewRequestWithContext(requestCtx, http.MethodPost, targetURL, bytes.NewReader(body))
					if err != nil {
						klog.V(2).Infof("Status push: failed to create %s request: %v", targetLabel, err)

						if targetLabel == "direct" {
							pushStateMu.Lock()
							if directPushDownSince.IsZero() {
								directPushDownSince = time.Now()
							}
							pushStateMu.Unlock()

							errorType := nodeErrorTypeDirectPush
							if targetLabel == "apiserver" {
								errorType = nodeErrorTypeFallbackPush
							}

							appendNodeError(healthState, errorType, fmt.Sprintf("request build failed: %v", err))
						}

						return false, false
					}

					req.Header.Set("Content-Type", "application/x-protobuf")
					req.Header.Set("Content-Encoding", "gzip")
					// Direct paths use HMAC token; aggregated API paths use SA token.
					if targetLabel == "direct" {
						if token := getHMACToken(); token != "" {
							req.Header.Set("Authorization", "Bearer "+token)
						}
					} else {
						setAggregatedNodeTokenHeaders(req.Header, getSAToken())
					}

					resp, err := client.Do(req)
					if err != nil {
						klog.V(2).Infof("Status push: %s request failed after %v: %v", targetLabel, time.Since(postStart).Round(time.Millisecond), err)

						if targetLabel == "direct" {
							pushStateMu.Lock()
							if directPushDownSince.IsZero() {
								directPushDownSince = time.Now()
							}
							pushStateMu.Unlock()

							fallbackSince := time.Unix(0, lastDirectPushSuccessUnix.Load())
							if cfg.StatusWSAPIServerStartupDelay <= 0 || time.Since(fallbackSince) >= cfg.StatusWSAPIServerStartupDelay {
								if fallbackWSEnabled != nil {
									fallbackWSEnabled.Store(true)
								}

								if wsMode != nil && wsMode.Load() != statusWSModeFallback && apiPushEnabled != nil {
									apiPushEnabled.Store(true)
								}
							}

							errorType := nodeErrorTypeDirectPush
							if targetLabel == "apiserver" {
								errorType = nodeErrorTypeFallbackPush
							}

							appendNodeError(healthState, errorType, fmt.Sprintf("request failed: %v", err))
						}

						return false, false
					}

					defer func() { _ = resp.Body.Close() }() //nolint:errcheck

					ack := &statusv1alpha1.NodeStatusAck{}

					respBody, readErr := io.ReadAll(io.LimitReader(resp.Body, 64*1024+1))
					if readErr != nil {
						klog.V(4).Infof("Status push: failed to read %s response body: %v", targetLabel, readErr)
					} else if decoded, err := decodeNodeStatusAck(respBody); err == nil && len(respBody) <= 64*1024 {
						ack = decoded
					}

					if resp.StatusCode == http.StatusTooManyRequests && delivery == nil &&
						ack.DetailRequestID == "" && ack.Status != statusv1alpha1.DetailRequestStatus {
						details.receive(ack)
						pushStateMu.Lock()
						forceFullPush = true
						lastAckRevision = ack.Revision
						pushStateMu.Unlock()
						klog.V(3).Infof("Status push: controller requested full resync via %s (mode=%s, revision=%d)", targetLabel, mode, ack.Revision)

						return false, true
					}

					// Invalidate HMAC token on 401 so next attempt re-requests.
					if resp.StatusCode == http.StatusUnauthorized && targetLabel == "direct" {
						hmacMgr.invalidate()
						klog.V(2).Infof("Status push: 401 from direct endpoint, invalidated HMAC token")
					}

					if resp.StatusCode != http.StatusOK {
						klog.V(2).Infof("Status push: unexpected %s status %d in %v", targetLabel, resp.StatusCode, time.Since(postStart).Round(time.Millisecond))

						switch targetLabel {
						case "direct":
							pushStateMu.Lock()
							if directPushDownSince.IsZero() {
								directPushDownSince = time.Now()
							}
							pushStateMu.Unlock()

							fallbackSince := time.Unix(0, lastDirectPushSuccessUnix.Load())
							if cfg.StatusWSAPIServerStartupDelay <= 0 || time.Since(fallbackSince) >= cfg.StatusWSAPIServerStartupDelay {
								if fallbackWSEnabled != nil {
									fallbackWSEnabled.Store(true)
								}

								if wsMode != nil && wsMode.Load() != statusWSModeFallback && apiPushEnabled != nil {
									apiPushEnabled.Store(true)
								}
							}

							errorType := nodeErrorTypeDirectPush
							if targetLabel == "apiserver" {
								errorType = nodeErrorTypeFallbackPush
							}

							appendNodeError(healthState, errorType, fmt.Sprintf("unexpected HTTP status: %d", resp.StatusCode))
						}

						return false, false
					}

					if delivery != nil && (ack.DetailRequestID != delivery.id || ack.Status != "ok") {
						appendNodeError(healthState, "status-details", "controller did not acknowledge the correlated detail response")
						return false, false
					}

					details.receive(ack)

					legacyEmptyACK := ack.Status == "" && ack.DetailRequestID == "" && ack.DetailRequest == nil
					if delivery == nil && cfg.StatusDetailMode == "summary" &&
						(ack.IsPublicationAck() || legacyEmptyACK) && !ack.SummarySupported {
						appendNodeError(healthState, nodeErrorSummaryUnsupported, "controller does not advertise summary support; full publication is disabled in summary mode")
						return false, true
					}

					if delivery == nil && ack.IsPublicationAck() && ack.SummarySupported {
						clearNodeErrorsByTypes(healthState, nodeErrorSummaryUnsupported)
					} else if delivery != nil {
						clearNodeErrorsByTypes(healthState, "status-details")
					}

					pushStateMu.Lock()

					if delivery == nil && (ack.IsPublicationAck() || legacyEmptyACK) {
						if ack.Revision > 0 {
							lastAckRevision = ack.Revision
						}

						lastSentStatus = statusCopy
						forceFullPush = ack.Status == "resync_required"
					}
					pushStateMu.Unlock()
					clearNodeErrorsByTypes(healthState, nodeErrorTypeDirectPush, nodeErrorTypeFallbackPush)

					switch targetLabel {
					case "apiserver":
						if delivery == nil {
							lastAPIServerPushUnix.Store(time.Now().UnixNano())
						}
					case "direct":
						pushStateMu.Lock()
						directPushDownSince = time.Time{}
						pushStateMu.Unlock()
						lastDirectPushSuccessUnix.Store(time.Now().UnixNano())

						if fallbackWSEnabled != nil {
							fallbackWSEnabled.Store(false)
						}

						if apiPushEnabled != nil {
							apiPushEnabled.Store(false)
						}

						if closeFallbackWS != nil {
							closeFallbackWS.Store(true)
						}
					}

					klog.V(5).Infof("Status push: %s OK in %v", targetLabel, time.Since(postStart).Round(time.Millisecond))
					nodeStatusPushTotal.WithLabelValues("http", "success").Inc()
					nodeStatusPushDuration.WithLabelValues("http").Observe(time.Since(pushStart).Seconds())
					nodeStatusPushBytes.WithLabelValues("http", "gzip").Observe(float64(len(body)))

					return true, false
				}

				if directPushURL != "" {
					if ok, resync := postTo(directPushURL, "direct"); ok || resync {
						return
					}
				}

				if fallbackWSEnabled != nil && fallbackWSEnabled.Load() && wsMode != nil && wsMode.Load() != statusWSModeFallback && apiPushEnabled != nil {
					apiPushEnabled.Store(true)
				}

				if isAPIServerPushAllowed() {
					klog.V(2).Info("Status push: falling back to API server endpoint after direct push failure")

					_, _ = postTo(apiserverPushURL, "apiserver")
				}
			}(mode, nodeStatus)
		}
	}
}

// nodeStatusServer provides HTTP endpoints for node status information
// It is started after WireGuard state is available
type nodeStatusServer struct {
	state     *wireGuardState
	cfg       *config
	pubKey    string
	clientset kubernetes.Interface

	// Informers for route annotation context (best-effort, may be nil).
	siteInformer        cache.SharedIndexInformer
	sliceInformer       cache.SharedIndexInformer
	gatewayPoolInformer cache.SharedIndexInformer
	sitePeeringInformer cache.SharedIndexInformer
	gatewayInformers    *gatewayInformerLifecycle

	routingTableRefreshMu sync.Mutex
	routingTableCacheMu   sync.RWMutex
	routingTableCache     RoutingTableInfo
	routingTableCachedAt  time.Time
	routingTableDirty     atomic.Bool

	// netlinkOps is the set of netlink-level operations used by
	// collectRoutingTableFromKernel. Tests inject a fake to feed deterministic
	// route + link data through the production code path without depending on
	// the host kernel's actual routing table. Production callers leave this
	// nil and the helpers fall back to the real netlink package.
	netlinkOps statusServerNetlinkOps

	// Optional collector override for tests; summaries never invoke this.
	bpfCollector    func() []BpfEntry
	wireGuardDevice func(*unboundednetnetlink.WireGuardManager) (*wgtypes.Device, error)
}

func (s *nodeStatusServer) getWireGuardDevice(manager *unboundednetnetlink.WireGuardManager) (*wgtypes.Device, error) {
	if s.wireGuardDevice != nil {
		return s.wireGuardDevice(manager)
	}

	return manager.GetDevice()
}

// statusServerNetlinkOps abstracts the netlink reads that
// collectRoutingTableFromKernel needs. Real production code uses the
// netlink package directly via the zero-value fallbacks in the methods
// below; tests construct a fake that returns canned data.
type statusServerNetlinkOps interface {
	RouteList(family int) ([]netlink.Route, error)
	RouteListFiltered(family, table int) ([]netlink.Route, error)
	LinkByIndex(index int) (netlink.Link, error)
}

func (s *nodeStatusServer) routeList(family int) ([]netlink.Route, error) {
	if s.netlinkOps != nil {
		return s.netlinkOps.RouteList(family)
	}

	return netlink.RouteList(nil, family)
}

func (s *nodeStatusServer) routeListFiltered(family, table int) ([]netlink.Route, error) {
	if s.netlinkOps != nil {
		return s.netlinkOps.RouteListFiltered(family, table)
	}

	return netlink.RouteListFiltered(family,
		&netlink.Route{Table: table}, netlink.RT_FILTER_TABLE)
}

func (s *nodeStatusServer) linkByIndex(index int) (netlink.Link, error) {
	if s.netlinkOps != nil {
		return s.netlinkOps.LinkByIndex(index)
	}

	return netlink.LinkByIndex(index)
}

func (s *nodeStatusServer) handleStatusJSON(w http.ResponseWriter, _ *http.Request) {
	defer func() {
		if r := recover(); r != nil {
			klog.Errorf("PANIC in handleStatusJSON: %v", r)
			http.Error(w, "internal error", http.StatusInternalServerError)
		}
	}()

	status := s.getNodeStatus()

	w.Header().Set("Content-Type", "application/json")

	data, err := json.Marshal(status)
	if err != nil {
		klog.Errorf("status json marshal failed: %v", err)
		http.Error(w, fmt.Sprintf("json marshal error: %v", err), http.StatusInternalServerError)

		return
	}

	if _, err := w.Write(data); err != nil {
		klog.V(4).Infof("status json write failed: %v", err)
	}
}

// startRouteChangeWatcher subscribes to kernel route notifications and marks
// the routing-table cache dirty so getNodeStatus can refresh on demand.
func (s *nodeStatusServer) startRouteChangeWatcher(ctx context.Context) {
	s.routingTableDirty.Store(true)

	updates := make(chan netlink.RouteUpdate, 64)

	done := make(chan struct{})
	if err := routeSubscribeWithOptions(updates, done, netlink.RouteSubscribeOptions{
		ErrorCallback: func(err error) {
			klog.V(3).Infof("Route change watcher error: %v", err)
			s.routingTableDirty.Store(true)
		},
	}); err != nil {
		klog.Warningf("Failed to start route change watcher, falling back to periodic route polling: %v", err)
		return
	}

	go func() {
		defer close(done)

		for {
			select {
			case <-ctx.Done():
				return
			case _, ok := <-updates:
				if !ok {
					return
				}

				s.routingTableDirty.Store(true)
			}
		}
	}()
}

type nodeStatusFacts struct {
	Timestamp   time.Time
	NodeInfo    NodeInfo
	NodeErrors  []NodeError
	HealthCheck *HealthCheckStatus
}

// inspectNodePeers visits peers without retaining an outbound peer array.
// The visitor must not acquire state.mu: non-WireGuard peers are visited under it.
func (s *nodeStatusServer) inspectNodePeers(visit func(WireGuardPeerStatus)) *nodeStatusFacts {
	// Snapshot state under the lock - copy all fields we need, then release.
	// Expensive operations (WireGuard GetDevice, collectRoutingTable) happen outside the lock.
	lockStart := time.Now()

	s.state.mu.Lock()
	lockWait := time.Since(lockStart)

	status := &nodeStatusFacts{
		Timestamp: time.Now(),
		NodeInfo: NodeInfo{
			Name:      s.cfg.NodeName,
			SiteName:  s.state.siteName,
			IsGateway: s.state.isGatewayNode,
			PodCIDRs:  s.state.nodePodCIDRs,
			BuildInfo: nodeAgentBuildInfo(),
			WireGuard: &WireGuardStatusInfo{
				Interface: wireGuardInterfaceName(s.cfg, s.cfg.WireGuardPort),
				PublicKey: s.pubKey,
			},
		},
		NodeErrors: filterExpiredNodeErrors(s.state.nodeErrors, time.Now(), time.Minute),
	}

	// Append kube-proxy health warning if the health check is failing.
	if s.state.kubeProxyMonitor != nil {
		if w := s.state.kubeProxyMonitor.GetWarning(); w != "" {
			status.NodeErrors = append(status.NodeErrors, NodeError{Type: "kube-proxy", Message: w})
		}
	}

	// Use cached node IPs (fetched once at startup, no API call)
	status.NodeInfo.InternalIPs = s.state.nodeInternalIPs
	status.NodeInfo.ExternalIPs = s.state.nodeExternalIPs

	// Snapshot WireGuard manager reference
	wgManager := s.state.wireguardManager

	// Build maps of public key -> peer metadata for lookup.
	peerNameMap := make(map[string]string, len(s.state.peers))
	peerSiteNameMap := make(map[string]string, len(s.state.peers))
	peerTunnelProtoMap := make(map[string]string, len(s.state.peers))
	peerOverlayIPsMap := make(map[string][]string, len(s.state.peers))
	peerHealthCheckEnabledMap := make(map[string]bool, len(s.state.meshPeerHealthCheckEnabled))
	peerSkipPodCIDRMap := make(map[string]bool, len(s.state.peers))
	gatewaySkipPodCIDRByName := make(map[string]bool, len(s.state.gatewayPeers))

	gatewayTunnelProtoByName := make(map[string]string, len(s.state.gatewayPeers))

	type assignmentSnapshot struct {
		manager       *unboundednetnetlink.WireGuardManager
		peers         map[string][]meshPeerInfo
		healthEnabled map[string]bool
	}

	assignments := make(map[string]*assignmentSnapshot)

	for _, p := range s.state.peers {
		if p.TransitPoolName != "" {
			if p.TunnelProtocol == "WireGuard" {
				ifaceName := wireGuardInterfaceName(s.cfg, int(p.TransitWireguardPort))

				snapshot := assignments[ifaceName]
				if snapshot == nil {
					snapshot = &assignmentSnapshot{
						manager:       s.state.gatewayWireguardManagers[ifaceName],
						peers:         make(map[string][]meshPeerInfo),
						healthEnabled: make(map[string]bool),
					}
					assignments[ifaceName] = snapshot
				}

				snapshot.peers[p.WireGuardPublicKey] = append(snapshot.peers[p.WireGuardPublicKey], p)
				snapshot.healthEnabled[p.Name] = s.state.meshPeerHealthCheckEnabled[p.Name]
			}

			continue
		}

		peerNameMap[p.WireGuardPublicKey] = p.Name
		peerSiteNameMap[p.WireGuardPublicKey] = p.SiteName
		peerTunnelProtoMap[p.WireGuardPublicKey] = p.TunnelProtocol

		overlayIPs := getHealthIPsFromPodCIDRs(p.PodCIDRs)
		if len(overlayIPs) > 0 {
			peerOverlayIPsMap[p.WireGuardPublicKey] = overlayIPs
		}

		peerSkipPodCIDRMap[p.WireGuardPublicKey] = p.SkipPodCIDRRoutes
	}

	for _, peer := range s.state.peers {
		if peer.TransitPoolName != "" {
			continue
		}

		peerHealthCheckEnabledMap[peer.WireGuardPublicKey] = s.state.meshPeerHealthCheckEnabled[peer.Name]
	}

	for _, p := range s.state.gatewayPeers {
		gatewaySkipPodCIDRByName[p.Name] = p.SkipPodCIDRRoutes
		gatewayTunnelProtoByName[p.Name] = p.TunnelProtocol
	}

	// Snapshot gateway state: copy maps so we can iterate outside the lock
	type gwSnapshot struct {
		ifaceName          string
		overlayIP          string
		overlayIPs         []string
		healthCheckEnabled bool
		skipPodCIDR        bool
		gatewayName        string
		siteName           string
		routes             []string
		routeDistances     map[string]int
		wgManager          *unboundednetnetlink.WireGuardManager
	}

	gwSnapshots := make([]gwSnapshot, 0, len(s.state.gatewayNames))
	for ifaceName := range s.state.gatewayNames {
		overlayIP := s.state.gatewayHealthEndpoints[ifaceName]
		overlayIPs := getHealthIPsFromPodCIDRs(s.state.gatewayPodCIDRs[ifaceName])

		if overlayIP != "" {
			present := false

			for _, ip := range overlayIPs {
				if ip == overlayIP {
					present = true
					break
				}
			}

			if !present {
				overlayIPs = append([]string{overlayIP}, overlayIPs...)
			}
		}

		snap := gwSnapshot{
			ifaceName:          ifaceName,
			overlayIP:          overlayIP,
			overlayIPs:         overlayIPs,
			healthCheckEnabled: s.state.gatewayPeerHealthCheckEnabled[ifaceName],
			skipPodCIDR:        gatewaySkipPodCIDRByName[s.state.gatewayNames[ifaceName]],
			gatewayName:        s.state.gatewayNames[ifaceName],
			siteName:           s.state.gatewaySiteNames[ifaceName],
			routes:             s.state.gatewayRoutes[ifaceName],
			routeDistances:     copyStringIntMap(s.state.gatewayRouteDistances[ifaceName]),
			wgManager:          s.state.gatewayWireguardManagers[ifaceName],
		}
		gwSnapshots = append(gwSnapshots, snap)
	}

	s.state.mu.Unlock()

	snapshotDuration := time.Since(lockStart) // includes lock wait + snapshot

	// === Expensive operations outside the lock ===
	expensiveStart := time.Now()

	// Collect healthcheck status (if manager is available)
	healthCheckMgr := s.state.healthCheckManager
	if healthCheckMgr != nil {
		allStatuses := healthCheckMgr.GetAllPeerStatuses()
		status.HealthCheck = &HealthCheckStatus{
			Healthy:   true,
			PeerCount: len(allStatuses),
			CheckedAt: time.Now(),
		}
		unhealthyCount := 0

		for _, ps := range allStatuses {
			if ps.State != 1 { // StateUp
				unhealthyCount++
			}
		}

		if unhealthyCount > 0 {
			status.HealthCheck.Healthy = false
			status.HealthCheck.Summary = fmt.Sprintf("%d of %d peers unhealthy", unhealthyCount, len(allStatuses))
		} else {
			status.HealthCheck.Summary = "all peers healthy"
		}
	}

	// Get WireGuard device info if available (netlink syscall)
	if wgManager != nil {
		if device, err := s.getWireGuardDevice(wgManager); err == nil {
			status.NodeInfo.WireGuard.ListenPort = device.ListenPort
			status.NodeInfo.WireGuard.PeerCount = len(device.Peers)

			// Map WireGuard peers to our peer status (mesh = intra-site peers)
			for _, wgPeer := range device.Peers {
				pubKey := wgPeer.PublicKey.String()
				hcEnabled := peerHealthCheckEnabledMap[pubKey]
				peer := WireGuardPeerStatus{
					PeerType:          "site",
					SkipPodCIDRRoutes: peerSkipPodCIDRMap[pubKey],
					Tunnel: PeerTunnelStatus{
						Interface:     wireGuardInterfaceName(s.cfg, s.cfg.WireGuardPort),
						PublicKey:     pubKey,
						LastHandshake: wgPeer.LastHandshakeTime,
						RxBytes:       wgPeer.ReceiveBytes,
						TxBytes:       wgPeer.TransmitBytes,
					},
				}

				// Convert AllowedIPs to strings
				for _, ip := range wgPeer.AllowedIPs {
					peer.Tunnel.AllowedIPs = append(peer.Tunnel.AllowedIPs, ip.String())
				}

				// Set endpoint if available
				if wgPeer.Endpoint != nil {
					peer.Tunnel.Endpoint = wgPeer.Endpoint.String()
				}

				// Find the peer name and overlay IP from our peer info
				if name, ok := peerNameMap[pubKey]; ok {
					peer.Name = name
				}

				if siteName, ok := peerSiteNameMap[pubKey]; ok {
					peer.SiteName = siteName
				}

				if tunnelProto, ok := peerTunnelProtoMap[pubKey]; ok && tunnelProto != "" {
					peer.Tunnel.Protocol = tunnelProto
				} else {
					peer.Tunnel.Protocol = "WireGuard"
				}

				overlayIPs := peerOverlayIPsMap[pubKey]
				if len(overlayIPs) > 0 {
					peer.PodCIDRGateways = append([]string(nil), overlayIPs...)
				}

				if hcEnabled && healthCheckMgr != nil {
					// Try to find healthcheck status by peer name
					if name, ok := peerNameMap[pubKey]; ok {
						if ps, err := healthCheckMgr.GetPeerStatus(name); err == nil && ps != nil {
							peer.HealthCheck = &HealthCheckPeerStatus{
								Enabled: true,
								Status:  ps.State.String(),
								Uptime:  formatDuration(time.Since(ps.Since)),
								RTT:     formatRTTMillis(ps.LastRTT),
							}
						} else {
							peer.HealthCheck = &HealthCheckPeerStatus{Enabled: true, Status: "down"}
						}
					}
				}

				visit(peer)
			}
		}
	}

	for ifaceName, assignment := range assignments {
		if assignment.manager == nil {
			continue
		}

		device, err := s.getWireGuardDevice(assignment.manager)
		if err != nil {
			continue
		}

		for _, wgPeer := range device.Peers {
			for _, info := range assignment.peers[wgPeer.PublicKey.String()] {
				name, _, _ := strings.Cut(info.Name, "/")

				peer := WireGuardPeerStatus{
					PeerID: info.Name,
					Name:   name, PeerType: "site", SiteName: info.SiteName,
					SkipPodCIDRRoutes: info.SkipPodCIDRRoutes,
					PodCIDRGateways:   getHealthIPsFromPodCIDRs(info.PodCIDRs),
					Tunnel: PeerTunnelStatus{
						Protocol: "WireGuard", Interface: ifaceName, PublicKey: wgPeer.PublicKey.String(),
						LastHandshake: wgPeer.LastHandshakeTime, RxBytes: wgPeer.ReceiveBytes, TxBytes: wgPeer.TransmitBytes,
					},
				}
				if wgPeer.Endpoint != nil {
					peer.Tunnel.Endpoint = wgPeer.Endpoint.String()
				}

				for _, prefix := range wgPeer.AllowedIPs {
					peer.Tunnel.AllowedIPs = append(peer.Tunnel.AllowedIPs, prefix.String())
				}

				if assignment.healthEnabled[info.Name] && healthCheckMgr != nil {
					if ps, err := healthCheckMgr.GetPeerStatus(info.Name); err == nil && ps != nil {
						peer.HealthCheck = &HealthCheckPeerStatus{
							Enabled: true, Status: ps.State.String(),
							Uptime: formatDuration(time.Since(ps.Since)), RTT: formatRTTMillis(ps.LastRTT),
						}
					} else {
						peer.HealthCheck = &HealthCheckPeerStatus{Enabled: true, Status: "down"}
					}
				}

				visit(peer)
			}
		}
	}

	// Collect gateway peer status (WireGuard GetDevice calls outside lock)
	addedPeerNames := make(map[string]bool)

	for _, gw := range gwSnapshots {
		// Get WireGuard peer info for this gateway interface (netlink syscall)
		if gw.wgManager != nil {
			if device, err := s.getWireGuardDevice(gw.wgManager); err == nil && len(device.Peers) > 0 {
				wgPeer := device.Peers[0] // Each gateway interface has one peer

				name, _, _ := strings.Cut(gw.gatewayName, "/")

				peer := WireGuardPeerStatus{
					PeerID:            gw.gatewayName,
					Name:              name,
					PeerType:          "gateway",
					SiteName:          gw.siteName,
					SkipPodCIDRRoutes: gw.skipPodCIDR,
					PodCIDRGateways:   []string{gw.overlayIP},
					RouteDistances:    copyStringIntMap(gw.routeDistances),
					Tunnel: PeerTunnelStatus{
						Protocol:      gatewayTunnelProtoByName[gw.gatewayName],
						Interface:     gw.ifaceName,
						PublicKey:     wgPeer.PublicKey.String(),
						LastHandshake: wgPeer.LastHandshakeTime,
						RxBytes:       wgPeer.ReceiveBytes,
						TxBytes:       wgPeer.TransmitBytes,
					},
				}
				if wgPeer.Endpoint != nil {
					peer.Tunnel.Endpoint = wgPeer.Endpoint.String()
				}

				for _, ip := range wgPeer.AllowedIPs {
					peer.Tunnel.AllowedIPs = append(peer.Tunnel.AllowedIPs, ip.String())
				}
				// Merge healthcheck status by matching gateway name
				if len(gw.overlayIPs) > 0 {
					peer.PodCIDRGateways = append([]string(nil), gw.overlayIPs...)
				}

				if gw.healthCheckEnabled && healthCheckMgr != nil {
					if ps, err := healthCheckMgr.GetPeerStatus(gw.gatewayName); err == nil && ps != nil {
						peer.HealthCheck = &HealthCheckPeerStatus{
							Enabled: true,
							Status:  ps.State.String(),
							Uptime:  formatDuration(time.Since(ps.Since)),
							RTT:     formatRTTMillis(ps.LastRTT),
						}
					} else {
						peer.HealthCheck = &HealthCheckPeerStatus{Enabled: true, Status: "down"}
					}
				}

				visit(peer)

				addedPeerNames[gw.gatewayName] = true
			}
		}
	}

	// Add tunnel peers (GENEVE, IPIP, None) to the peer list. These are peers
	// that don't use WireGuard -- they don't appear in wgctrl device output
	// since they use separate tunnel interfaces (or no interface for None).
	// Healthcheck works identically: probes travel over the tunnel
	// and the healthcheck manager tracks peers by name.
	s.state.mu.Lock()
	for _, p := range s.state.peers {
		if (p.TunnelProtocol != "GENEVE" && p.TunnelProtocol != "IPIP" && p.TunnelProtocol != "None" && p.TunnelProtocol != "VXLAN") || len(p.InternalIPs) == 0 {
			continue
		}

		if addedPeerNames[p.Name] {
			continue
		}

		ifName := tunnelInterfaceName(s.cfg, p.TunnelProtocol)

		if ifName == "" {
			if name, _, err := unboundednetnetlink.DetectDefaultRouteInterfaceFromCache(s.state.netlinkCache); err == nil {
				ifName = name
			}
		}

		hcEnabled := s.state.meshPeerHealthCheckEnabled[p.Name]

		name, _, _ := strings.Cut(p.Name, "/")

		peer := WireGuardPeerStatus{
			PeerID:            p.Name,
			Name:              name,
			PeerType:          "site",
			SiteName:          p.SiteName,
			SkipPodCIDRRoutes: p.SkipPodCIDRRoutes,
			Tunnel: PeerTunnelStatus{
				Protocol:  p.TunnelProtocol,
				Interface: ifName,
				Endpoint:  p.InternalIPs[0],
			},
		}
		for _, cidr := range p.PodCIDRs {
			gwIP := getGatewayIPFromCIDR(cidr)
			if gwIP != nil {
				peer.PodCIDRGateways = append(peer.PodCIDRGateways, gwIP.String())
			}

			peer.Tunnel.AllowedIPs = append(peer.Tunnel.AllowedIPs, cidr)
		}

		if hcEnabled && healthCheckMgr != nil {
			if ps, err := healthCheckMgr.GetPeerStatus(p.Name); err == nil && ps != nil {
				peer.HealthCheck = &HealthCheckPeerStatus{
					Enabled: true,
					Status:  ps.State.String(),
					Uptime:  formatDuration(time.Since(ps.Since)),
					RTT:     formatRTTMillis(ps.LastRTT),
				}
			} else {
				peer.HealthCheck = &HealthCheckPeerStatus{Enabled: true, Status: "down"}
			}
		}

		visit(peer)
	}

	for _, gp := range s.state.gatewayPeers {
		if (gp.TunnelProtocol != "GENEVE" && gp.TunnelProtocol != "IPIP" && gp.TunnelProtocol != "None" && gp.TunnelProtocol != "VXLAN") || len(gp.InternalIPs) == 0 {
			continue
		}

		if addedPeerNames[gp.Name] {
			continue
		}

		ifName := tunnelInterfaceName(s.cfg, gp.TunnelProtocol)

		if ifName == "" {
			if name, _, err := unboundednetnetlink.DetectDefaultRouteInterfaceFromCache(s.state.netlinkCache); err == nil {
				ifName = name
			}
		}

		hcEnabled := s.state.gatewayPeerHealthCheckEnabled[ifName]

		name, _, _ := strings.Cut(gp.Name, "/")

		peer := WireGuardPeerStatus{
			PeerID:            gp.Name,
			Name:              name,
			PeerType:          "gateway",
			SiteName:          gp.SiteName,
			SkipPodCIDRRoutes: gp.SkipPodCIDRRoutes,
			RouteDistances:    copyStringIntMap(gp.RouteDistances),
			Tunnel: PeerTunnelStatus{
				Protocol:  gp.TunnelProtocol,
				Interface: ifName,
				Endpoint:  gp.InternalIPs[0],
			},
		}
		for _, cidr := range gp.PodCIDRs {
			gwIP := getGatewayIPFromCIDR(cidr)
			if gwIP != nil {
				peer.PodCIDRGateways = append(peer.PodCIDRGateways, gwIP.String())
			}
		}

		peer.Tunnel.AllowedIPs = append(peer.Tunnel.AllowedIPs, gp.RoutedCidrs...)
		if hcEnabled && healthCheckMgr != nil {
			if ps, err := healthCheckMgr.GetPeerStatus(gp.Name); err == nil && ps != nil {
				peer.HealthCheck = &HealthCheckPeerStatus{
					Enabled: true,
					Status:  ps.State.String(),
					Uptime:  formatDuration(time.Since(ps.Since)),
					RTT:     formatRTTMillis(ps.LastRTT),
				}
			} else {
				peer.HealthCheck = &HealthCheckPeerStatus{Enabled: true, Status: "down"}
			}
		}

		visit(peer)
	}
	s.state.mu.Unlock()

	expensiveDuration := time.Since(expensiveStart)

	totalDuration := time.Since(lockStart)
	if totalDuration > 2*time.Second {
		klog.Warningf("inspectNodePeers() slow: total=%v (lock_wait=%v, snapshot=%v, expensive=%v)",
			totalDuration, lockWait, snapshotDuration-lockWait, expensiveDuration)
	} else {
		klog.V(4).Infof("inspectNodePeers() timing: total=%v (lock_wait=%v, snapshot=%v, expensive=%v)",
			totalDuration, lockWait, snapshotDuration-lockWait, expensiveDuration)
	}

	return status
}

// getNodeStatus collects all status information about this node.
func (s *nodeStatusServer) getNodeStatus() *NodeStatusResponse {
	status := &NodeStatusResponse{}
	facts := s.inspectNodePeers(func(peer WireGuardPeerStatus) {
		status.Peers = append(status.Peers, peer)
	})
	status.Timestamp = facts.Timestamp
	status.NodeInfo = facts.NodeInfo
	status.NodeErrors = facts.NodeErrors
	status.HealthCheck = facts.HealthCheck

	sortStatusPeers(status.Peers)

	// Collect routing table from kernel via netlink
	status.RoutingTable = s.collectRoutingTableFromKernel()

	// Annotate routes with Expected/Present/PeerDestinations/Info
	if len(status.RoutingTable.Routes) > 0 {
		gatewayPoolInformer := s.gatewayPoolInformer
		if s.gatewayInformers != nil {
			gatewayPoolInformer = s.gatewayInformers.snapshot().pools
		}

		annotateNodeRoutes(status, s.cfg, s.siteInformer, s.sliceInformer, gatewayPoolInformer, s.sitePeeringInformer)
	}

	// Add managed route info from the unified route manager
	if s.state.routeManager != nil {
		installed := s.state.routeManager.GetInstalledRoutes()
		status.RoutingTable.ManagedRouteCount = len(installed)
	}

	// Append link stats warnings as node errors after peers are known so
	// benign WireGuard receive errors on healthy peers do not mark the node unhealthy.
	if s.state.linkStatsMonitor != nil {
		status.NodeErrors = append(status.NodeErrors, linkStatsWarningsAsNodeErrors(s.state.linkStatsMonitor.GetWarnings(), status.Peers, time.Now())...)
	}

	// Collect BPF trie entries.
	if s.bpfCollector != nil {
		status.BpfEntries = s.bpfCollector()
	} else {
		status.BpfEntries = s.collectBpfEntries()
	}

	return status
}

func linkStatsWarningsAsNodeErrors(warnings []string, peers []WireGuardPeerStatus, now time.Time) []NodeError {
	if len(warnings) == 0 {
		return nil
	}

	result := make([]NodeError, 0, len(warnings))
	for _, warning := range warnings {
		if suppressHealthyWireGuardRxErrors(warning, peers, now) {
			continue
		}

		result = append(result, NodeError{Type: "link-stats", Message: warning})
	}

	return result
}

func suppressHealthyWireGuardRxErrors(warning string, peers []WireGuardPeerStatus, now time.Time) bool {
	return suppressHealthyInterfaceRxErrors(warning, func(iface string) bool {
		matched := false

		for _, peer := range peers {
			if peer.Tunnel.Interface != iface {
				continue
			}

			matched = true

			if !peerStatusHealthy(peer, now) {
				return false
			}
		}

		return matched
	})
}

func suppressHealthyInterfaceRxErrors(warning string, healthy func(string) bool) bool {
	iface, deltas, ok := parseLinkStatsWarning(warning)
	if !ok || len(deltas) != 1 || !strings.HasPrefix(deltas[0], "rx_errors +") {
		return false
	}

	return healthy(iface)
}

func parseLinkStatsWarning(warning string) (string, []string, bool) {
	const prefix = "interface "

	warning = strings.TrimSpace(warning)
	if !strings.HasPrefix(warning, prefix) {
		return "", nil, false
	}

	rest := strings.TrimPrefix(warning, prefix)

	idx := strings.Index(rest, ":")
	if idx < 0 {
		return "", nil, false
	}

	iface := strings.TrimPrefix(strings.TrimSpace(rest[:idx]), "/")
	if iface == "" {
		return "", nil, false
	}

	rawDeltas := strings.Split(rest[idx+1:], ",")

	deltas := make([]string, 0, len(rawDeltas))
	for _, delta := range rawDeltas {
		trimmed := strings.TrimSpace(delta)
		if trimmed != "" {
			deltas = append(deltas, trimmed)
		}
	}

	return iface, deltas, len(deltas) > 0
}

func peerStatusHealthy(peer WireGuardPeerStatus, now time.Time) bool {
	if peer.HealthCheck != nil {
		status := strings.TrimSpace(peer.HealthCheck.Status)
		if peer.HealthCheck.Enabled || status != "" {
			return strings.EqualFold(status, "up")
		}
	}

	if peer.Tunnel.LastHandshake.IsZero() || peer.Tunnel.LastHandshake.Unix() <= 0 {
		return false
	}

	return now.Sub(peer.Tunnel.LastHandshake) < 3*time.Minute
}

// collectRoutingTableFromKernel reads routes from the kernel via netlink.
// Includes routes on tunnel interfaces (wg*, gn*, ip*, vxlan*) and routes
// on any interface whose destination matches a managed route from the route
// manager (for tunnelProtocol: None where routes go on the default interface).
// The table is refreshed on kernel route-change notifications and periodically
// (backstop) to avoid high-frequency polling from status reads.
func (s *nodeStatusServer) collectRoutingTableFromKernel() RoutingTableInfo {
	info := RoutingTableInfo{
		Routes: []RouteEntry{},
	}

	now := time.Now()

	s.routingTableCacheMu.RLock()
	cachedAt := s.routingTableCachedAt

	dirty := s.routingTableDirty.Load()
	if !cachedAt.IsZero() && !dirty && now.Sub(cachedAt) < routingTableRefreshBackstop {
		cached := s.routingTableCache
		s.routingTableCacheMu.RUnlock()

		return cached
	}

	s.routingTableCacheMu.RUnlock()

	s.routingTableRefreshMu.Lock()
	defer s.routingTableRefreshMu.Unlock()

	now = time.Now()

	s.routingTableCacheMu.RLock()
	cachedAt = s.routingTableCachedAt

	dirty = s.routingTableDirty.Load()
	if !cachedAt.IsZero() && !dirty && now.Sub(cachedAt) < routingTableRefreshBackstop {
		cached := s.routingTableCache
		s.routingTableCacheMu.RUnlock()

		return cached
	}

	s.routingTableCacheMu.RUnlock()

	s.inspectKernelRoutes(func(family, destination string, table int, hops []observedNextHop) {
		entry := RouteEntry{Destination: destination, Family: family, Table: table}
		for _, hop := range hops {
			entry.NextHops = append(entry.NextHops, NextHop{
				Gateway: hop.gateway, Device: hop.device, Distance: hop.distance, MTU: hop.mtu,
				RouteTypes: []RouteType{{Type: "kernel", Attributes: []string{"fib"}}},
			})
		}

		info.Routes = append(info.Routes, entry)
	})

	s.routingTableCacheMu.Lock()
	s.routingTableCache = info
	s.routingTableCachedAt = time.Now()
	s.routingTableCacheMu.Unlock()
	s.routingTableDirty.Store(false)

	return info
}

type observedNextHop struct {
	gateway  string
	device   string
	distance int
	mtu      int
}

// inspectKernelRoutes shares filtering and deduplication without constructing
// status routes, annotations, or a full-detail routing cache.
func (s *nodeStatusServer) inspectKernelRoutes(visit func(family, destination string, table int, hops []observedNextHop)) {
	// Build a set of managed route prefixes from the route manager so we can
	// include routes on non-tunnel interfaces (e.g. eth0 with tunnelProtocol: None).
	managedPrefixes := make(map[string]bool)

	if s.state.routeManager != nil {
		for _, ir := range s.state.routeManager.GetInstalledRoutes() {
			managedPrefixes[ir.Prefix] = true
		}
	}

	collect := func(family int, familyLabel string) {
		// Collect routes from the main table and, if configured, our dedicated table.
		// RouteList(nil, family) only returns routes from the main table, so we
		// explicitly request routes from our dedicated table via RouteListFiltered.
		var allRoutes []netlink.Route

		// Use the netlink cache for main table routes if available.
		if s.state.netlinkCache != nil {
			mainRoutes, err := s.state.netlinkCache.RouteList(nil, family)
			if err != nil {
				klog.V(4).Infof("Failed to list cached routes (family %d): %v", family, err)
			} else {
				for i := range mainRoutes {
					if mainRoutes[i].Table == 0 {
						mainRoutes[i].Table = unix.RT_TABLE_MAIN
					}
				}

				allRoutes = append(allRoutes, mainRoutes...)
			}
		} else {
			mainRoutes, err := s.routeList(family)
			if err != nil {
				klog.V(4).Infof("Failed to list kernel routes (family %d): %v", family, err)
			} else {
				for i := range mainRoutes {
					if mainRoutes[i].Table == 0 {
						mainRoutes[i].Table = unix.RT_TABLE_MAIN
					}
				}

				allRoutes = append(allRoutes, mainRoutes...)
			}
		}

		dedicatedTableID := s.state.routeTableID
		if dedicatedTableID != 0 && dedicatedTableID != unix.RT_TABLE_MAIN {
			tableRoutes, tErr := s.routeListFiltered(family, dedicatedTableID)
			if tErr != nil {
				klog.V(4).Infof("Failed to list kernel routes from table %d (family %d): %v",
					dedicatedTableID, family, tErr)
			} else {
				allRoutes = append(allRoutes, tableRoutes...)
			}
		}

		routes := allRoutes

		type nhKey struct {
			gateway string
			device  string
		}

		type destEntry struct {
			destination string
			table       int
			nexthops    map[nhKey]observedNextHop
			nhOrder     []nhKey
		}

		destMap := make(map[string]*destEntry)
		destOrder := []string{}

		for _, r := range routes {
			if r.Dst == nil {
				continue
			}
			// Skip kernel-generated address routes (proto kernel) -- these are
			// auto-created when IPs are assigned to interfaces and are not
			// routes we programmed.
			if r.Protocol == unix.RTPROT_KERNEL {
				continue
			}

			// Handle multipath (ECMP) routes -- these have r.MultiPath populated
			// instead of r.LinkIndex/r.Gw.
			if len(r.MultiPath) > 0 {
				type wgHop struct {
					devName string
					gwStr   string
				}

				var wgHops []wgHop

				for _, mp := range r.MultiPath {
					var (
						link    netlink.Link
						linkErr error
					)

					if s.state.netlinkCache != nil {
						link, linkErr = s.state.netlinkCache.LinkByIndex(mp.LinkIndex)
					} else {
						link, linkErr = s.linkByIndex(mp.LinkIndex)
					}

					if linkErr != nil || link == nil || link.Attrs() == nil {
						continue
					}

					devName := link.Attrs().Name
					if !isManagedTunnelInterface(s.cfg, devName) && !managedPrefixes[r.Dst.String()] {
						continue
					}

					gwStr := ""
					if mp.Gw != nil {
						gwStr = mp.Gw.String()
					}

					wgHops = append(wgHops, wgHop{devName, gwStr})
				}

				if len(wgHops) == 0 {
					continue
				}

				prefix := r.Dst.String()

				table := r.Table
				if table == 0 {
					table = unix.RT_TABLE_MAIN
				}

				mapKey := fmt.Sprintf("%d:%s", table, prefix)

				de, exists := destMap[mapKey]
				if !exists {
					de = &destEntry{destination: prefix, table: table, nexthops: make(map[nhKey]observedNextHop)}
					destMap[mapKey] = de
					destOrder = append(destOrder, mapKey)
				}

				for _, wh := range wgHops {
					nk := nhKey{gateway: wh.gwStr, device: wh.devName}
					if _, nhExists := de.nexthops[nk]; !nhExists {
						nh := observedNextHop{
							gateway: wh.gwStr, device: wh.devName, distance: r.Priority,
						}
						if r.MTU > 0 {
							nh.mtu = r.MTU
						}

						de.nexthops[nk] = nh
						de.nhOrder = append(de.nhOrder, nk)
					}
				}

				continue
			}

			// Single-path route -- include if on a tunnel interface or if it is a
			// managed route (tunnelProtocol: None puts routes on the default interface).
			var (
				link    netlink.Link
				linkErr error
			)

			if s.state.netlinkCache != nil {
				link, linkErr = s.state.netlinkCache.LinkByIndex(r.LinkIndex)
			} else {
				link, linkErr = s.linkByIndex(r.LinkIndex)
			}

			if linkErr != nil || link == nil || link.Attrs() == nil {
				continue
			}

			devName := link.Attrs().Name
			if !isManagedTunnelInterface(s.cfg, devName) && !managedPrefixes[r.Dst.String()] {
				continue
			}

			prefix := r.Dst.String()

			table := r.Table
			if table == 0 {
				table = unix.RT_TABLE_MAIN
			}

			mapKey := fmt.Sprintf("%d:%s", table, prefix)

			de, exists := destMap[mapKey]
			if !exists {
				de = &destEntry{destination: prefix, table: table, nexthops: make(map[nhKey]observedNextHop)}
				destMap[mapKey] = de
				destOrder = append(destOrder, mapKey)
			}

			gwStr := ""
			if r.Gw != nil {
				gwStr = r.Gw.String()
			}

			nk := nhKey{gateway: gwStr, device: devName}
			if _, nhExists := de.nexthops[nk]; !nhExists {
				nh := observedNextHop{
					gateway: gwStr, device: devName, distance: r.Priority,
				}
				if r.MTU > 0 {
					nh.mtu = r.MTU
				}

				de.nexthops[nk] = nh
				de.nhOrder = append(de.nhOrder, nk)
			}
		}

		for _, mapKey := range destOrder {
			de := destMap[mapKey]

			nhs := make([]observedNextHop, 0, len(de.nhOrder))
			for _, nk := range de.nhOrder {
				nhs = append(nhs, de.nexthops[nk])
			}

			visit(familyLabel, de.destination, de.table, nhs)
		}
	}

	collect(netlink.FAMILY_V4, "IPv4")
	collect(netlink.FAMILY_V6, "IPv6")
}

// isManagedTunnelInterface returns true for the interfaces created by the
// node agent: per-peer WireGuard devices (wg<port>) and the three shared
// flow-based tunnel devices (named via cfg.GeneveInterfaceName,
// cfg.VXLANInterfaceName, cfg.IPIPInterfaceName) plus the eBPF dummy
// devices. The legacy netlink dataplane used per-peer gn*, ip*, and
// vxlan* device names; those were removed in the eBPF-only refactor, so
// exact-name matches are now sufficient for the shared devices.
func isManagedTunnelInterface(cfg *config, name string) bool {
	return isWireGuardInterface(cfg, name) ||
		name == unbounded0DeviceName ||
		name == assignmentReturnDeviceName ||
		name == cfg.GeneveInterfaceName ||
		name == cfg.VXLANInterfaceName ||
		name == cfg.IPIPInterfaceName
}

// tunnelInterfaceName returns the shared tunnel interface name for a
// given protocol. All peers using the same protocol share one flow-based
// interface; the BPF program on unbounded0 selects the correct underlay
// endpoint per packet via the LPM trie. The runtime device names are
// configurable via the --geneve-interface / --vxlan-interface /
// --ipip-interface flags (and their YAML equivalents).
func tunnelInterfaceName(cfg *config, protocol string) string {
	switch unboundednetv1alpha1.TunnelProtocol(protocol) {
	case unboundednetv1alpha1.TunnelProtocolGENEVE:
		return cfg.GeneveInterfaceName
	case unboundednetv1alpha1.TunnelProtocolVXLAN:
		return cfg.VXLANInterfaceName
	case unboundednetv1alpha1.TunnelProtocolIPIP:
		return cfg.IPIPInterfaceName
	case unboundednetv1alpha1.TunnelProtocolNone:
		return "" // resolved to default route interface by caller
	default:
		return cfg.GeneveInterfaceName
	}
}

// formatDuration returns a human-readable duration string.
func formatDuration(d time.Duration) string {
	if d >= time.Hour {
		return fmt.Sprintf("%dh%dm", int(d.Hours()), int(d.Minutes())%60)
	}

	if d >= time.Minute {
		return fmt.Sprintf("%dm%ds", int(d.Minutes()), int(d.Seconds())%60)
	}

	return fmt.Sprintf("%ds", int(d.Seconds()))
}

// formatRTTMillis formats a duration as milliseconds with appropriate precision.
func formatRTTMillis(d time.Duration) string {
	ms := float64(d) / float64(time.Millisecond)
	if ms < 0.01 {
		return "0ms"
	}

	if ms < 1 {
		return fmt.Sprintf("%.2fms", ms)
	}

	if ms < 10 {
		return fmt.Sprintf("%.1fms", ms)
	}

	return fmt.Sprintf("%.0fms", ms)
}
