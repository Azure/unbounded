// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package commands

import (
	"fmt"
	"log/slog"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/spf13/cobra"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/kubernetes"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/cache"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/healthz"
	"sigs.k8s.io/controller-runtime/pkg/manager"
	metricsserver "sigs.k8s.io/controller-runtime/pkg/metrics/server"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/metalman/internal/attestation"
	"github.com/Azure/unbounded/cmd/metalman/internal/dhcp"
	"github.com/Azure/unbounded/cmd/metalman/internal/indexing"
	metalmachineops "github.com/Azure/unbounded/cmd/metalman/internal/machineops"
	"github.com/Azure/unbounded/cmd/metalman/internal/netboot"
	"github.com/Azure/unbounded/cmd/metalman/internal/redfish"
	"github.com/Azure/unbounded/internal/provision"
	"github.com/Azure/unbounded/internal/systemns"
	"github.com/Azure/unbounded/internal/version"
	"github.com/Azure/unbounded/pkg/agent/goalstates"
)

// DefaultNetbootImage is the default netboot OCI image used when a Machine
// omits spec.host.netboot.netbootImage. It is set at build time via -ldflags.
var DefaultNetbootImage = "netboot:latest"

// DefaultBootstrapArtifactsRef is the OCI artifact holding the offline agent
// bootstrap bundle, with {{.KubernetesVersion}} standing for the cluster's
// Kubernetes version. It is set at build time via -ldflags; empty disables
// pre-warming the bundle.
var DefaultBootstrapArtifactsRef = ""

// ServePXECmd returns a cobra.Command that runs PXE servers and the BMC control loop.
func ServePXECmd() *cobra.Command {
	var (
		site                           string
		cacheDir                       string
		bindAddress                    string
		httpPort                       int
		healthPort                     int
		dhcpInterface                  string
		dhcpAutoInterface              bool
		dhcpPort                       int
		serveURL                       string
		mediaTFTPServer                string
		leaseDuration                  time.Duration
		renewDeadline                  time.Duration
		retryPeriod                    time.Duration
		operationMaxConcurrentMachines int
		operationMaxAttempts           int32
		operationPollInterval          time.Duration
		defaultNetbootImage            string
		defaultNetbootPullSecret       string
		agentBaseURL                   string
		bootstrapArtifactsRef          string
		experimentalContainerIsolation bool
	)

	cmd := &cobra.Command{
		Use:   "serve-pxe",
		Short: "Run PXE servers and BMC control loop",
		RunE: func(cmd *cobra.Command, _ []string) error {
			ctx := ctrl.SetupSignalHandler()
			cfg := ctrl.GetConfigOrDie()

			selector, err := SiteSelector(site)
			if err != nil {
				return fmt.Errorf("building site selector: %w", err)
			}

			leID := LeaderElectionID(site)

			// Leader-election lease lives in the namespace metalman is
			// deployed into. systemns.Name() sources it from the
			// Downward API POD_NAMESPACE env (set by the deployment) so the
			// lease and its RBAC stay co-located even when the install
			// namespace is overridden, falling back to the default when unset.
			leaderElectionNamespace := systemns.Name()

			scheme := BuildScheme()

			mgr, err := ctrl.NewManager(cfg, manager.Options{
				Scheme:                        scheme,
				LeaderElection:                true,
				LeaderElectionID:              leID,
				LeaderElectionNamespace:       leaderElectionNamespace,
				LeaseDuration:                 &leaseDuration,
				RenewDeadline:                 &renewDeadline,
				RetryPeriod:                   &retryPeriod,
				LeaderElectionReleaseOnCancel: true,
				Metrics:                       metricsserver.Options{BindAddress: "0"},
				HealthProbeBindAddress:        fmt.Sprintf(":%d", healthPort),
				Cache: cache.Options{
					ByObject: map[client.Object]cache.ByObject{
						&v1alpha3.Machine{}: {Label: selector},
					},
				},
			})
			if err != nil {
				return fmt.Errorf("creating manager: %w", err)
			}

			if err := mgr.AddHealthzCheck("healthz", healthz.Ping); err != nil {
				return fmt.Errorf("adding healthz check: %w", err)
			}

			if err := mgr.AddReadyzCheck("readyz", healthz.Ping); err != nil {
				return fmt.Errorf("adding readyz check: %w", err)
			}

			if err := mgr.GetFieldIndexer().IndexField(ctx, &v1alpha3.Machine{}, indexing.IndexNodeByMAC,
				indexing.IndexNodeByMACFunc); err != nil {
				return fmt.Errorf("indexing by MAC: %w", err)
			}

			if err := mgr.GetFieldIndexer().IndexField(ctx, &v1alpha3.Machine{}, indexing.IndexNodeByIP,
				indexing.IndexNodeByIPFunc); err != nil {
				return fmt.Errorf("indexing by IP: %w", err)
			}

			if err := mgr.GetFieldIndexer().IndexField(ctx, &v1alpha3.Machine{}, indexing.IndexMachineByBootstrapCredentialID,
				indexing.IndexMachineByBootstrapCredentialIDFunc); err != nil {
				return fmt.Errorf("indexing by bootstrap credential ID: %w", err)
			}

			if err := os.MkdirAll(filepath.Join(cacheDir, "sha256"), 0o755); err != nil {
				return fmt.Errorf("creating cache dir: %w", err)
			}

			clientset, err := kubernetes.NewForConfig(cfg)
			if err != nil {
				return fmt.Errorf("creating clientset: %w", err)
			}

			// Detect cloud provider for default node labels. These are
			// static and resolved once at startup.
			var providerLabels map[string]string

			provider, err := provision.DetectClusterProvider(ctx, clientset)
			if err != nil {
				return fmt.Errorf("detect provider: %w", err)
			}

			if provider != nil {
				slog.Info("detected cloud provider", "provider", provider.Name)
				providerLabels = provider.NodeLabels
			}

			sv, err := clientset.Discovery().ServerVersion()
			if err != nil {
				return fmt.Errorf("resolving cluster Kubernetes version: %w", err)
			}

			kubeVersion := sv.GitVersion

			// Resolve cluster DNS from the kube-dns Service ClusterIP.
			dnsSvc, err := clientset.CoreV1().Services("kube-system").Get(ctx, "kube-dns", metav1.GetOptions{})
			if err != nil {
				return fmt.Errorf("resolving cluster DNS: %w", err)
			}

			clusterDNS := dnsSvc.Spec.ClusterIP
			if clusterDNS == "" {
				return fmt.Errorf("kube-dns Service has no ClusterIP")
			}

			// Watch the cluster-info ConfigMap in kube-public for API
			// server URL and CA certificate. This is the only watched
			// cluster-level resource; DNS and version are resolved once
			// at startup above.
			clusterInfoWatcher, err := NewClusterInfoWatcher(ctx, clientset, slog.Default())
			if err != nil {
				return fmt.Errorf("creating cluster-info watcher: %w", err)
			}

			if err := mgr.Add(clusterInfoWatcher); err != nil {
				return fmt.Errorf("adding cluster-info watcher: %w", err)
			}

			clusterCA := attestation.ClusterCAFromConfig(cfg)

			serverIP := net.ParseIP(bindAddress)
			if serveURL == "" {
				ip := serverIP
				if ip.IsUnspecified() {
					detected, err := OutboundIP()
					if err != nil {
						return fmt.Errorf("detecting outbound IP for --serve-url default: %w", err)
					}

					ip = detected
					serverIP = detected
				}

				serveURL = fmt.Sprintf("http://%s:%d", ip, httpPort)
			}

			defaultNetbootImage = strings.TrimSpace(defaultNetbootImage)
			defaultNetbootPullSecret = strings.TrimSpace(defaultNetbootPullSecret)
			agentBaseURL = strings.TrimSpace(agentBaseURL)

			renderedBootstrapArtifactsRef, err := renderBootstrapArtifactsRef(bootstrapArtifactsRef, kubeVersion)
			if err != nil {
				return err
			}

			defaultNetbootPullSecretRef, err := parseNamespacedSecretReference(defaultNetbootPullSecret)
			if err != nil {
				return err
			}

			ociCache := netboot.NewOCICache(cacheDir)
			if err := ociCache.LoadIndex(); err != nil {
				return fmt.Errorf("loading OCI cache index: %w", err)
			}

			agentArtifacts := &netboot.AgentArtifact{
				CacheDir:       cacheDir,
				DefaultBaseURL: agentBaseURL,
				DefaultVersion: version.Version,
			}

			if err := (&netboot.OCIReconciler{
				Client:                      mgr.GetClient(),
				Cache:                       ociCache,
				Site:                        site,
				ProviderLabels:              providerLabels,
				DefaultNetbootRef:           defaultNetbootImage,
				DefaultNetbootPullSecretRef: defaultNetbootPullSecretRef,
				BootstrapArtifactsRef:       renderedBootstrapArtifactsRef,
			}).SetupWithManager(mgr); err != nil {
				return fmt.Errorf("setting up OCI reconciler: %w", err)
			}

			redfishPool := redfish.NewPool()
			defer redfishPool.Close()

			statusQueue := &metalmachineops.StatusQueue{Client: mgr.GetClient(), Site: site}

			resolver := netboot.FileResolver{
				Cache:                          ociCache,
				Reader:                         mgr.GetClient(),
				Cluster:                        clusterInfoWatcher,
				ServeURL:                       serveURL,
				DefaultNetbootRef:              defaultNetbootImage,
				KubernetesVersion:              kubeVersion,
				ClusterDNS:                     clusterDNS,
				ProviderLabels:                 providerLabels,
				Agent:                          agentArtifacts,
				BootstrapArtifactsRef:          renderedBootstrapArtifactsRef,
				ExperimentalContainerIsolation: experimentalContainerIsolation,
			}

			directClient, err := client.New(cfg, client.Options{Scheme: mgr.GetScheme()})
			if err != nil {
				return fmt.Errorf("creating media API client: %w", err)
			}

			mediaTFTPServer, err = resolveMediaTFTPServer(mediaTFTPServer, serverIP)
			if err != nil {
				return err
			}

			media := &netboot.MediaProvider{
				Site:     site,
				Resolver: &resolver, Client: directClient, CacheDir: cacheDir, TFTPServer: mediaTFTPServer,
			}

			if err := (&redfish.Reconciler{Client: mgr.GetClient(), Pool: redfishPool, FileResolver: &resolver}).SetupWithManager(mgr); err != nil {
				return fmt.Errorf("setting up Redfish reconciler: %w", err)
			}

			if err := (&metalmachineops.Reconciler{
				Client:                mgr.GetClient(),
				APIReader:             mgr.GetAPIReader(),
				Site:                  site,
				PowerClients:          &metalmachineops.RedfishPowerClientFactory{Reader: mgr.GetClient(), Pool: redfishPool},
				HTTPBootURL:           resolver.HTTPBootURL,
				BootMedia:             media,
				MaxConcurrentMachines: operationMaxConcurrentMachines,
				MaxAttempts:           operationMaxAttempts,
				PollInterval:          operationPollInterval,

				ExperimentalContainerIsolation: experimentalContainerIsolation,
			}).SetupWithManager(mgr); err != nil {
				return fmt.Errorf("setting up MachineOperation reconciler: %w", err)
			}

			if dhcpInterface != "" && dhcpAutoInterface {
				return fmt.Errorf("--dhcp-interface and --dhcp-auto-interface are mutually exclusive")
			}

			dhcpServerIP := serverIP

			if dhcpAutoInterface {
				detected, err := InterfaceForIP(serverIP)
				if err != nil {
					return fmt.Errorf("detecting interface for server IP %s: %w", serverIP, err)
				}

				dhcpInterface = detected
			}

			if dhcpInterface != "" {
				ifIP, err := InterfaceIPv4(dhcpInterface)
				if err != nil {
					return fmt.Errorf("detecting IPv4 address of interface %s: %w", dhcpInterface, err)
				}

				dhcpServerIP = ifIP
			}

			dhcpServer := &dhcp.Server{
				Interface:         dhcpInterface,
				Port:              dhcpPort,
				Reader:            mgr.GetClient(),
				ServerIP:          dhcpServerIP,
				OCICache:          ociCache,
				ServeURL:          serveURL,
				DefaultNetbootRef: defaultNetbootImage,
			}
			if err := mgr.Add(dhcpServer); err != nil {
				return fmt.Errorf("adding DHCP server: %w", err)
			}

			if err := mgr.Add(statusQueue); err != nil {
				return fmt.Errorf("adding status queue: %w", err)
			}

			tftpServer := &netboot.TFTPServer{
				Media:          media,
				BindAddr:       bindAddress,
				FileResolver:   resolver,
				StatusRecorder: statusQueue,
			}
			if err := mgr.Add(tftpServer); err != nil {
				return fmt.Errorf("adding TFTP server: %w", err)
			}

			attestHandler := &attestation.Handler{
				Clientset:     clientset,
				ClusterCA:     clusterCA,
				LookupMachine: media.LookupAttestationMachine,
				StatusUpdater: &StatusUpdater{Client: mgr.GetClient()},
			}

			if err := (&attestation.CSRApprover{
				Client:     mgr.GetClient(),
				APIReader:  mgr.GetAPIReader(),
				KubeClient: clientset,
			}).SetupWithManager(mgr); err != nil {
				return fmt.Errorf("setting up kubelet CSR approver: %w", err)
			}

			httpMux := http.NewServeMux()
			httpMux.HandleFunc("POST /attest", attestHandler.Attest)

			httpServer := &netboot.HTTPServer{
				Media:          media,
				BindAddr:       bindAddress,
				Port:           httpPort,
				Client:         mgr.GetClient(),
				Mux:            httpMux,
				FileResolver:   resolver,
				StatusRecorder: statusQueue,
			}
			if err := mgr.Add(httpServer); err != nil {
				return fmt.Errorf("adding HTTP server: %w", err)
			}

			siteDisplay := site
			if siteDisplay == "" {
				siteDisplay = "(unlabeled nodes)"
			}

			PrintConfig("site", siteDisplay)
			PrintConfig("leader-election", leID)
			PrintConfig("serve-url", serveURL)
			PrintConfig("default-netboot-image", defaultNetbootImage)
			PrintConfig("cache-dir", cacheDir)
			PrintConfig("dhcp-interface", dhcpInterface)
			PrintConfig("dhcp-port", fmt.Sprintf("%d", dhcpPort))
			PrintConfig("experimental-container-isolation", fmt.Sprintf("%t", experimentalContainerIsolation))
			fmt.Println()

			if dhcpInterface != "" {
				PrintService("DHCP", fmt.Sprintf("%s:%d", dhcpInterface, dhcpPort))
			} else {
				PrintService("DHCP", fmt.Sprintf("0.0.0.0:%d (relay)", dhcpPort))
			}

			PrintService("TFTP", fmt.Sprintf("%s:69", bindAddress))
			PrintService("HTTP", fmt.Sprintf("%s:%d", bindAddress, httpPort))
			PrintService("Redfish", "reconciler")
			PrintReady()

			return mgr.Start(ctx)
		},
	}

	cmd.Flags().StringVar(&site, "site", "", "Site label value to select Machines")
	cmd.Flags().StringVar(&cacheDir, "cache-dir", DefaultCacheDir(), "Local directory for cached image artifacts")
	cmd.Flags().StringVar(&bindAddress, "bind-address", "0.0.0.0", "IP address to bind servers")
	cmd.Flags().IntVar(&httpPort, "http-port", 8880, "Port for the HTTP artifact server")
	cmd.Flags().IntVar(&healthPort, "health-port", 8081, "Port for the health/readiness probe server")
	cmd.Flags().StringVar(&dhcpInterface, "dhcp-interface", "", "Network interface for broadcast DHCP (omit for relay/unicast mode)")
	cmd.Flags().BoolVar(&dhcpAutoInterface, "dhcp-auto-interface", false, "Auto-detect the DHCP interface from the server IP")
	cmd.Flags().IntVar(&dhcpPort, "dhcp-port", 67, "UDP port for the DHCP server")
	cmd.Flags().StringVar(&serveURL, "serve-url", "", "External URL of this serve instance")
	cmd.Flags().StringVar(&mediaTFTPServer, "media-tftp-server", "", "Advertised IPv4 address for rack-manager virtual-media TFTP pulls (defaults to server IP)")
	cmd.Flags().DurationVar(&leaseDuration, "leader-elect-lease-duration", 15*time.Second, "Duration that non-leader candidates will wait before attempting to acquire leadership")
	cmd.Flags().DurationVar(&renewDeadline, "leader-elect-renew-deadline", 10*time.Second, "Duration the acting leader will retry refreshing leadership before giving up")
	cmd.Flags().DurationVar(&retryPeriod, "leader-elect-retry-period", 2*time.Second, "Duration between leader election retries")
	cmd.Flags().IntVar(&operationMaxConcurrentMachines, "operation-max-concurrent-machines", 10, "Maximum target Machines advanced concurrently within one MachineOperation")
	cmd.Flags().Int32Var(&operationMaxAttempts, "operation-max-attempts", 3, "Maximum Redfish action attempts per target Machine")
	cmd.Flags().DurationVar(&operationPollInterval, "operation-poll-interval", 5*time.Second, "Poll interval for in-progress MachineOperations")
	cmd.Flags().StringVar(&defaultNetbootImage, "default-netboot-image", DefaultNetbootImage, "Default OCI image containing PXE netboot artifacts")
	cmd.Flags().StringVar(&defaultNetbootPullSecret, "default-netboot-pull-secret", "", "Namespaced Secret reference (namespace/name) for pulling the default netboot OCI image")
	cmd.Flags().StringVar(&agentBaseURL, "agent-base-url", netboot.DefaultAgentBaseURL, "Base URL the unbounded-agent release tarball is downloaded from before it is served to hosts")
	cmd.Flags().StringVar(&bootstrapArtifactsRef, "bootstrap-artifacts-ref", DefaultBootstrapArtifactsRef,
		"OCI artifact holding the offline agent bootstrap bundle; {{.KubernetesVersion}} is replaced with the cluster version. Empty disables pre-warming")
	cmd.Flags().BoolVar(&experimentalContainerIsolation, "experimental-container-isolation", false,
		"Enable the experimental container isolation mode: opt every agent configuration in (Experimental.ContainerIsolation); "+
			"without it a Machine that declares spec.isolation container is not provisioned")

	return cmd
}

// renderBootstrapArtifactsRef substitutes the cluster Kubernetes version into
// the configured bootstrap artifact reference. An empty reference disables the
// offline bundle.
func renderBootstrapArtifactsRef(ref, kubernetesVersion string) (string, error) {
	ref = strings.TrimSpace(ref)
	if ref == "" {
		return "", nil
	}

	rendered, err := goalstates.RenderOfflineSource(ref, kubernetesVersion)
	if err != nil {
		return "", fmt.Errorf("rendering bootstrap artifacts ref: %w", err)
	}

	return strings.TrimSpace(rendered), nil
}

func resolveMediaTFTPServer(raw string, serverIP net.IP) (string, error) {
	if raw != "" {
		ip := net.ParseIP(raw)
		if ip == nil || ip.To4() == nil || ip.IsUnspecified() {
			return "", fmt.Errorf("--media-tftp-server must be an advertised IPv4 address")
		}

		return ip.To4().String(), nil
	}

	if ip := serverIP.To4(); ip != nil && !ip.IsUnspecified() {
		return ip.String(), nil
	}

	return "", nil
}

func parseNamespacedSecretReference(ref string) (*v1alpha3.NamespacedSecretReference, error) {
	if ref == "" {
		return nil, nil
	}

	namespace, name, ok := strings.Cut(ref, "/")
	if !ok || namespace == "" || name == "" || strings.Contains(name, "/") {
		return nil, fmt.Errorf("--default-netboot-pull-secret must use namespace/name")
	}

	return &v1alpha3.NamespacedSecretReference{Namespace: namespace, Name: name}, nil
}
