// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"context"
	"flag"
	"fmt"
	"os"
	"os/signal"
	"syscall"
	"time"

	"github.com/spf13/cobra"
	"github.com/spf13/pflag"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/dynamic"
	"k8s.io/client-go/dynamic/dynamicinformer"
	"k8s.io/client-go/informers"
	"k8s.io/client-go/kubernetes"
	"k8s.io/client-go/rest"
	"k8s.io/client-go/tools/cache"
	"k8s.io/client-go/tools/clientcmd"
	"k8s.io/klog/v2"
	apiregistrationclientset "k8s.io/kube-aggregator/pkg/client/clientset_generated/clientset"

	unboundednetv1alpha1 "github.com/Azure/unbounded/api/net/v1alpha1"
	"github.com/Azure/unbounded/cmd/net/contract"
	"github.com/Azure/unbounded/cmd/net/internal/authn"
	"github.com/Azure/unbounded/cmd/net/internal/certmanager"
	"github.com/Azure/unbounded/cmd/net/internal/config"
	"github.com/Azure/unbounded/cmd/net/internal/controller"
	"github.com/Azure/unbounded/cmd/net/internal/metrics"
	"github.com/Azure/unbounded/cmd/net/internal/webhook"
	"github.com/Azure/unbounded/internal/systemns"
	"github.com/Azure/unbounded/internal/version"
)

var gatewayPoolGVR = schema.GroupVersionResource{
	Group:    unboundednetv1alpha1.GroupName,
	Version:  "v1alpha1",
	Resource: "gatewaypools",
}

var sitePeeringGVR = schema.GroupVersionResource{
	Group:    unboundednetv1alpha1.GroupName,
	Version:  "v1alpha1",
	Resource: "sitepeerings",
}

var siteGatewayPoolAssignmentGVR = schema.GroupVersionResource{
	Group:    unboundednetv1alpha1.GroupName,
	Version:  "v1alpha1",
	Resource: "sitegatewaypoolassignments",
}

var gatewayPoolPeeringGVR = schema.GroupVersionResource{
	Group:    unboundednetv1alpha1.GroupName,
	Version:  "v1alpha1",
	Resource: "gatewaypoolpeerings",
}

func main() {
	// Initialize klog flags
	klog.InitFlags(nil)

	// Add klog flags to pflag
	pflag.CommandLine.AddGoFlagSet(flag.CommandLine)

	cfg := &config.Config{
		LeaderElection:                config.DefaultLeaderElectionConfig(),
		InformerResyncPeriod:          300 * time.Second,
		AzureTenantID:                 os.Getenv("AZURE_TENANT_ID"),
		RegisterAggregatedAPIServer:   true,
		RequireDashboardAuth:          true,
		StatusWSKeepaliveInterval:     10 * time.Second,
		StatusWSKeepaliveFailureCount: 2,
		StatusDetailCacheTTL:          config.DefaultStatusDetailCacheTTL,
		StatusDetailRequestTimeout:    config.DefaultStatusDetailRequestTimeout,
		ManagedKubeProxyEnabled:       true,
		NodeTokenLifetime:             4 * time.Hour,
		ViewerTokenLifetime:           30 * time.Minute,
	}
	configFile := "/etc/unbounded-net/config.yaml"
	forceNotLeader := false

	rootCmd := &cobra.Command{
		Use:   "unbounded-net-controller",
		Short: "Kubernetes controller for site-aware networking",
		Long: `unbounded-net-controller manages site-aware networking resources.

It watches for nodes and Site resources to label nodes, assign pod CIDRs based
on site configuration, and maintain SiteNodeSlice and GatewayPool status.`,
		Version: version.Version + " (commit: " + version.GitCommit + ")",
		PreRunE: func(cmd *cobra.Command, args []string) error {
			cfg.ConfigFile = configFile
			if err := applyControllerRuntimeConfig(cmd, cfg, configFile); err != nil {
				return err
			}

			if forceNotLeader && !cfg.LeaderElection.Enabled {
				return fmt.Errorf("--force-not-leader requires --leader-elect=true")
			}

			return cfg.Validate()
		},
		RunE: func(cmd *cobra.Command, args []string) error {
			return run(cfg, forceNotLeader)
		},
	}

	// Add flags
	flags := rootCmd.Flags()

	// Change version flag from -v to -V to avoid conflict with klog's -v flag
	rootCmd.Flags().BoolP("version", "V", false, "Print version information")
	rootCmd.SetVersionTemplate(`{{printf "%s\n" .Version}}`)

	// General flags
	flags.StringVar(&configFile, "config-file", "/etc/unbounded-net/config.yaml", "Path to runtime YAML config file")
	flags.BoolVar(&forceNotLeader, "force-not-leader", false, "Force this pod to stay standby and never become leader (requires --leader-elect=true)")
	flags.StringVar(&cfg.KubeconfigPath, "kubeconfig", "", "Path to kubeconfig file (uses in-cluster config if not specified)")
	flags.StringVar(&cfg.ApiserverURL, "apiserver-url", "", "Override Kubernetes API server URL (empty = use default from kubeconfig or in-cluster config)")
	flags.BoolVar(&cfg.DryRun, "dry-run", false, "Run single evaluation loop and print proposed changes without applying (not supported for site-based pod CIDR assignments)")
	flags.IntVar(&cfg.HealthPort, "health-port", 9999, "Port for health check HTTP server (0 to disable)")
	flags.IntVar(&cfg.NodeAgentHealthPort, "node-agent-health-port", 9998, "Port where node agents serve their health/status endpoints")
	flags.DurationVar(&cfg.StatusStaleThreshold, "status-stale-threshold", 90*time.Second, "Duration after which a node's pushed status is considered stale")
	flags.DurationVar(&cfg.StatusDetailCacheTTL, "status-detail-cache-ttl", config.DefaultStatusDetailCacheTTL, "Lifetime of received node details (positive duration)")
	flags.DurationVar(&cfg.StatusDetailRequestTimeout, "status-detail-request-timeout", config.DefaultStatusDetailRequestTimeout, "End-to-end node detail request timeout (positive duration)")
	flags.DurationVar(&cfg.StatusWSKeepaliveInterval, "status-ws-keepalive-interval", 10*time.Second, "Interval between websocket keepalive pings on controller node status streams (0 to disable)")
	flags.IntVar(&cfg.StatusWSKeepaliveFailureCount, "status-ws-keepalive-failure-count", 2, "Sequential websocket keepalive ping failures before closing node status websocket")
	flags.BoolVar(&cfg.RegisterAggregatedAPIServer, "register-aggregated-apiserver", true, "Serve node status push endpoints via aggregated API server paths")
	flags.BoolVar(&cfg.RequireDashboardAuth, "require-dashboard-auth", true, "Require authentication and RBAC authorization for dashboard and status endpoints")
	flags.StringVar(&cfg.OIDCIssuerURL, "oidc-issuer-url", "", "Kubernetes service account OIDC issuer URL (default: discover from controller token, then fall back to TokenReview)")
	flags.StringVar(&cfg.OIDCAudience, "oidc-audience", "", "Required audience for local token validation (default: mounted token audience during discovery, otherwise explicit issuer URL)")
	flags.DurationVar(&cfg.InformerResyncPeriod, "informer-resync-period", 300*time.Second, "Resync period for Kubernetes informers")
	flags.DurationVar(&cfg.KubeProxyHealthInterval, "kube-proxy-health-interval", 30*time.Second, "Interval between kube-proxy health checks on the controller node (0 to disable)")
	flags.BoolVar(&cfg.ManagedKubeProxyEnabled, "managed-kube-proxy", true, "Create kube-proxy DaemonSets for unbounded-managed site nodes not covered by provider kube-proxy")
	flags.StringVar(&cfg.ManagedKubeProxyImage, contract.ManagedKubeProxyImageFlag, "", "kube-proxy image for managed site DaemonSets. Tagged or digest references are used as-is; an unversioned reference inherits kube-system/kube-proxy's tag, or searches its registry for the API server version with the highest numeric maintenance suffix (default: the provider image, else registry.k8s.io/kube-proxy)")
	flags.DurationVar(&cfg.NodeTokenLifetime, "node-token-lifetime", 4*time.Hour, "Lifetime of HMAC tokens issued to node agents")
	flags.DurationVar(&cfg.ViewerTokenLifetime, "viewer-token-lifetime", 30*time.Minute, "Lifetime of HMAC tokens issued to dashboard viewers")

	// Leader election flags
	flags.BoolVar(&cfg.LeaderElection.Enabled, "leader-elect", true, "Enable leader election for controller manager")
	flags.DurationVar(&cfg.LeaderElection.LeaseDuration, "leader-elect-lease-duration", 30*time.Second, "Duration that non-leader candidates will wait to force acquire leadership")
	flags.DurationVar(&cfg.LeaderElection.RenewDeadline, "leader-elect-renew-deadline", 15*time.Second, "Duration that the acting leader will retry refreshing leadership before giving up")
	flags.DurationVar(&cfg.LeaderElection.RetryPeriod, "leader-elect-retry-period", 10*time.Second, "Duration the LeaderElector clients should wait between tries of actions")
	flags.StringVar(&cfg.LeaderElection.ResourceNamespace, "leader-elect-resource-namespace", systemns.Name(), "Namespace for leader election lease")
	flags.StringVar(&cfg.LeaderElection.ResourceName, "leader-elect-resource-name", "unbounded-net-controller", "Name of leader election lease")

	// Group the flags for better help output
	rootCmd.SetUsageTemplate(usageTemplate)

	if err := rootCmd.Execute(); err != nil {
		os.Exit(1)
	}
}

func applyControllerRuntimeConfig(cmd *cobra.Command, cfg *config.Config, configFile string) error {
	runtimeCfg, err := config.LoadRuntimeConfig(configFile)
	if err != nil {
		return err
	}

	flags := cmd.Flags()

	if !flags.Changed("status-detail-cache-ttl") && runtimeCfg.Controller.StatusDetailCacheTTL != "" {
		d, parseErr := config.ParsePositiveDurationField(runtimeCfg.Controller.StatusDetailCacheTTL, "controller.statusDetailCacheTTL")
		if parseErr != nil {
			return parseErr
		}

		cfg.StatusDetailCacheTTL = d
	}

	if !flags.Changed("status-detail-request-timeout") && runtimeCfg.Controller.StatusDetailRequestTimeout != "" {
		d, parseErr := config.ParsePositiveDurationField(runtimeCfg.Controller.StatusDetailRequestTimeout, "controller.statusDetailRequestTimeout")
		if parseErr != nil {
			return parseErr
		}

		cfg.StatusDetailRequestTimeout = d
	}

	if !flags.Changed("informer-resync-period") {
		if d, parseErr := config.ParseDurationField(runtimeCfg.Controller.InformerResyncPeriod, "controller.informerResyncPeriod"); parseErr != nil {
			return parseErr
		} else if d > 0 {
			cfg.InformerResyncPeriod = d
		}
	}

	if !flags.Changed("health-port") && runtimeCfg.Controller.HealthPort != nil {
		cfg.HealthPort = *runtimeCfg.Controller.HealthPort
	}

	if !flags.Changed("node-agent-health-port") && runtimeCfg.Controller.NodeAgentHealthPort != nil {
		cfg.NodeAgentHealthPort = *runtimeCfg.Controller.NodeAgentHealthPort
	}

	if !flags.Changed("status-stale-threshold") {
		if d, parseErr := config.ParseDurationField(runtimeCfg.Controller.StatusStaleThreshold, "controller.statusStaleThreshold"); parseErr != nil {
			return parseErr
		} else if d > 0 {
			cfg.StatusStaleThreshold = d
		}
	}

	if !flags.Changed("status-ws-keepalive-interval") && runtimeCfg.Controller.StatusWSKeepaliveInterval != "" {
		d, parseErr := config.ParseDurationField(runtimeCfg.Controller.StatusWSKeepaliveInterval, "controller.statusWebsocketKeepaliveInterval")
		if parseErr != nil {
			return parseErr
		}

		cfg.StatusWSKeepaliveInterval = d
	}

	if !flags.Changed("status-ws-keepalive-failure-count") && runtimeCfg.Controller.StatusWSKeepaliveFailCount != nil {
		cfg.StatusWSKeepaliveFailureCount = *runtimeCfg.Controller.StatusWSKeepaliveFailCount
	}

	if !flags.Changed("register-aggregated-apiserver") && runtimeCfg.Controller.RegisterAggregatedAPIServer != nil {
		cfg.RegisterAggregatedAPIServer = *runtimeCfg.Controller.RegisterAggregatedAPIServer
	}

	if !flags.Changed("require-dashboard-auth") && runtimeCfg.Controller.RequireDashboardAuth != nil {
		cfg.RequireDashboardAuth = *runtimeCfg.Controller.RequireDashboardAuth
	}

	if !flags.Changed("oidc-issuer-url") && runtimeCfg.Controller.OIDCIssuerURL != "" {
		cfg.OIDCIssuerURL = runtimeCfg.Controller.OIDCIssuerURL
	}

	if !flags.Changed("oidc-audience") && runtimeCfg.Controller.OIDCAudience != "" {
		cfg.OIDCAudience = runtimeCfg.Controller.OIDCAudience
	}

	if !flags.Changed("kube-proxy-health-interval") && runtimeCfg.Controller.KubeProxyHealthInterval != "" {
		if d, parseErr := config.ParseDurationField(runtimeCfg.Controller.KubeProxyHealthInterval, "controller.kubeProxyHealthInterval"); parseErr != nil {
			return parseErr
		} else {
			cfg.KubeProxyHealthInterval = d
		}
	}

	if !flags.Changed("managed-kube-proxy") && runtimeCfg.Controller.ManagedKubeProxy.Enabled != nil {
		cfg.ManagedKubeProxyEnabled = *runtimeCfg.Controller.ManagedKubeProxy.Enabled
	}

	if !flags.Changed(contract.ManagedKubeProxyImageFlag) && runtimeCfg.Controller.ManagedKubeProxy.Image != "" {
		cfg.ManagedKubeProxyImage = runtimeCfg.Controller.ManagedKubeProxy.Image
	}

	if !flags.Changed("leader-elect") && runtimeCfg.Controller.LeaderElection.Enabled != nil {
		cfg.LeaderElection.Enabled = *runtimeCfg.Controller.LeaderElection.Enabled
	}

	if !flags.Changed("leader-elect-lease-duration") {
		if d, parseErr := config.ParseDurationField(runtimeCfg.Controller.LeaderElection.LeaseDuration, "controller.leaderElection.leaseDuration"); parseErr != nil {
			return parseErr
		} else if d > 0 {
			cfg.LeaderElection.LeaseDuration = d
		}
	}

	if !flags.Changed("leader-elect-renew-deadline") {
		if d, parseErr := config.ParseDurationField(runtimeCfg.Controller.LeaderElection.RenewDeadline, "controller.leaderElection.renewDeadline"); parseErr != nil {
			return parseErr
		} else if d > 0 {
			cfg.LeaderElection.RenewDeadline = d
		}
	}

	if !flags.Changed("leader-elect-retry-period") {
		if d, parseErr := config.ParseDurationField(runtimeCfg.Controller.LeaderElection.RetryPeriod, "controller.leaderElection.retryPeriod"); parseErr != nil {
			return parseErr
		} else if d > 0 {
			cfg.LeaderElection.RetryPeriod = d
		}
	}

	if !flags.Changed("leader-elect-resource-namespace") && runtimeCfg.Controller.LeaderElection.ResourceNamespace != "" {
		cfg.LeaderElection.ResourceNamespace = runtimeCfg.Controller.LeaderElection.ResourceNamespace
	}

	if !flags.Changed("leader-elect-resource-name") && runtimeCfg.Controller.LeaderElection.ResourceName != "" {
		cfg.LeaderElection.ResourceName = runtimeCfg.Controller.LeaderElection.ResourceName
	}

	if runtimeCfg.Common.AzureTenantID != "" {
		cfg.AzureTenantID = runtimeCfg.Common.AzureTenantID
	}

	if !flags.Changed("apiserver-url") && runtimeCfg.Common.ApiserverURL != "" {
		cfg.ApiserverURL = runtimeCfg.Common.ApiserverURL
	}

	// Read node.mtu from the shared configmap so the controller can validate
	// that the configured MTU does not exceed any node's detected maximum.
	if runtimeCfg.Node.MTU != nil {
		cfg.NodeMTU = *runtimeCfg.Node.MTU
	}
	// Normalize: treat 0 the same as 1280 (matches node-agent behavior).
	if cfg.NodeMTU == 0 {
		cfg.NodeMTU = 1280
	}

	return nil
}

const usageTemplate = `Usage:{{if .Runnable}}
  {{.UseLine}}{{end}}{{if .HasAvailableSubCommands}}
  {{.CommandPath}} [command]{{end}}{{if gt (len .Aliases) 0}}

Aliases:
  {{.NameAndAliases}}{{end}}{{if .HasExample}}

Examples:
{{.Example}}{{end}}{{if .HasAvailableSubCommands}}{{$cmds := .Commands}}{{if eq (len .Groups) 0}}

Available Commands:{{range $cmds}}{{if (or .IsAvailableCommand (eq .Name "help"))}}
  {{rpad .Name .NamePadding }} {{.Short}}{{end}}{{end}}{{else}}{{range $group := .Groups}}

{{.Title}}{{range $cmds}}{{if (and (eq .GroupID $group.ID) (or .IsAvailableCommand (eq .Name "help")))}}
  {{rpad .Name .NamePadding }} {{.Short}}{{end}}{{end}}{{end}}{{if not .AllChildCommandsHaveGroup}}

Additional Commands:{{range $cmds}}{{if (and (eq .GroupID "") (or .IsAvailableCommand (eq .Name "help")))}}
  {{rpad .Name .NamePadding }} {{.Short}}{{end}}{{end}}{{end}}{{end}}{{end}}{{if .HasAvailableLocalFlags}}

General Flags:
	--config-file string                      Path to runtime YAML config file (default "/etc/unbounded-net/config.yaml")
	--apiserver-url string                    Override Kubernetes API server URL (empty = use default from kubeconfig or in-cluster config)
    --dry-run                                  Run single evaluation loop and print proposed changes without applying (not supported for site-based pod CIDR assignments)
	--force-not-leader                        Force this pod to stay standby and never become leader (requires --leader-elect=true)
	--health-port int                          Port for health check HTTP server (0 to disable) (default 9999)
	--informer-resync-period duration          Resync period for Kubernetes informers (default 5m0s)
      --kubeconfig string                        Path to kubeconfig file (uses in-cluster config if not specified)
	--node-agent-health-port int               Port where node agents serve their health/status endpoints (default 9998)
	--managed-kube-proxy                       Create kube-proxy DaemonSets for unbounded-managed site nodes not covered by provider kube-proxy (default true)
	--managed-kube-proxy-image string          kube-proxy image for managed site DaemonSets
      --status-stale-threshold duration          Duration after which a node's pushed status is considered stale (default 90s)
      --status-detail-cache-ttl duration         Lifetime of received node details (default 5m0s)
      --status-detail-request-timeout duration   End-to-end node detail request timeout (default 2m0s)
	--status-ws-keepalive-interval duration    Interval between websocket keepalive pings on controller node status streams (0 to disable) (default 10s)
	--status-ws-keepalive-failure-count int    Sequential websocket keepalive ping failures before closing node status websocket (default 2)

	--register-aggregated-apiserver            Serve node status push endpoints via aggregated API server paths (default true)
	--require-dashboard-auth                  Require authentication and RBAC authorization for dashboard and status endpoints (default true)

Leader Election Flags:
      --leader-elect                             Enable leader election for controller manager (default true)
      --leader-elect-lease-duration duration     Duration that non-leader candidates will wait to force acquire leadership (default 30s)
      --leader-elect-renew-deadline duration     Duration that the acting leader will retry refreshing leadership before giving up (default 15s)
      --leader-elect-resource-name string        Name of leader election lease (default "unbounded-net-controller")
      --leader-elect-resource-namespace string   Namespace for leader election lease (default "unbounded-system")
      --leader-elect-retry-period duration       Duration the LeaderElector clients should wait between tries of actions (default 10s)

Utility Flags:
  -h, --help                                     help for {{.Name}}
  -V, --version                                  Print version information
  -v, --v Level                                  number for the log level verbosity
      --add_dir_header                           If true, adds the file directory to the header of the log messages
      --alsologtostderr                          log to standard error as well as files (no effect when -logtostderr=true)
      --log_backtrace_at traceLocation           when logging hits line file:N, emit a stack trace (default :0)
      --log_dir string                           If non-empty, write log files in this directory (no effect when -logtostderr=true)
      --log_file string                          If non-empty, use this log file (no effect when -logtostderr=true)
      --log_file_max_size uint                   Defines the maximum size a log file can grow to (default 1800)
      --logtostderr                              log to standard error instead of files (default true)
      --one_output                               If true, only write logs to their native severity level
      --skip_headers                             If true, avoid header prefixes in the log messages
      --skip_log_headers                         If true, avoid headers when opening log files
      --stderrthreshold severity                 logs at or above this threshold go to stderr (default 2)
      --vmodule moduleSpec                       comma-separated list of pattern=N settings for file-filtered logging
{{end}}{{if .HasAvailableInheritedFlags}}

Global Flags:
{{.InheritedFlags.FlagUsages | trimTrailingWhitespaces}}{{end}}{{if .HasHelpSubCommands}}

Additional help topics:{{range .Commands}}{{if .IsAdditionalHelpTopicCommand}}
  {{rpad .CommandPath .CommandPathPadding}} {{.Short}}{{end}}{{end}}{{end}}{{if .HasAvailableSubCommands}}

Use "{{.CommandPath}} [command] --help" for more information about a command.{{end}}
`

func run(cfg *config.Config, forceNotLeader bool) error {
	klog.Infof("unbounded-net-controller version=%s commit=%s built=%s", version.Version, version.GitCommit, version.BuildTime)

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	// Handle shutdown signals
	sigCh := make(chan os.Signal, 1)
	signal.Notify(sigCh, syscall.SIGINT, syscall.SIGTERM)

	go func() {
		<-sigCh
		klog.Info("Received shutdown signal")
		cancel()
	}()

	// Watch the config file for dynamic log level changes.
	go config.WatchConfigLogLevel(ctx, cfg.ConfigFile)

	// Build Kubernetes client
	var (
		restConfig *rest.Config
		err        error
	)

	if cfg.KubeconfigPath != "" {
		restConfig, err = clientcmd.BuildConfigFromFlags(cfg.ApiserverURL, cfg.KubeconfigPath)
	} else {
		restConfig, err = rest.InClusterConfig()
		if err == nil && cfg.ApiserverURL != "" {
			restConfig.Host = cfg.ApiserverURL
		}
	}

	if err != nil {
		klog.Fatalf("Failed to build kubeconfig: %v", err)
	}

	if cfg.ApiserverURL != "" {
		klog.Infof("Using API server URL override: %s", cfg.ApiserverURL)
	}

	// The API aggregation controller requires v1 Endpoints; EndpointSlices alone
	// do not make the APIService available. Suppress only its known deprecation
	// warning while preserving every other warning from the API server.
	restConfig.WarningHandlerWithContext = newEndpointWarningHandler()

	// Wire client-go metrics into Prometheus before creating clients.
	metrics.RegisterClientGoMetrics()

	clientset, err := kubernetes.NewForConfig(restConfig)
	if err != nil {
		klog.Fatalf("Failed to create Kubernetes client: %v", err)
	}

	webhookServer, err := webhook.NewServer(clientset, restConfig, "")
	if err != nil {
		klog.Fatalf("Failed to create webhook server: %v", err)
	}

	controllerNamespace := systemns.Name()

	// Initialize the CertManager to obtain and rotate a cluster-CA-signed
	// serving certificate via the Kubernetes CSR API.
	certMgr := certmanager.NewCertManager(certmanager.Options{
		Clientset:   clientset,
		Namespace:   controllerNamespace,
		ServiceName: "unbounded-net-controller",
	})
	if err := certMgr.EnsureCertificate(ctx); err != nil {
		klog.Fatalf("Failed to ensure serving certificate: %v", err)
	}
	// Inject the CA bundle into webhook and APIService configurations so the
	// API server can verify the controller's self-signed serving certificate.
	if err := injectCABundle(ctx, clientset, restConfig, certMgr.CABundle(), controllerNamespace); err != nil {
		klog.Fatalf("Failed to inject CA bundle: %v", err)
	}

	go certMgr.RunRotationMonitor(ctx)

	// Create HMAC token issuer for node and viewer authentication.
	hmacKey := certMgr.HMACKey()
	if hmacKey == nil {
		klog.Fatalf("HMAC key not available from CertManager")
	}

	tokenIssuer, err := authn.NewTokenIssuer(hmacKey)
	if err != nil {
		klog.Fatalf("Failed to create token issuer: %v", err)
	}

	// Do not block serving health endpoints on RBAC or initial cache sync.
	// Local OIDC authentication fails closed until both caches are ready.
	nodeAuthCaches := newNodeAuthInformers(ctx, clientset, controllerNamespace, cfg.InformerResyncPeriod)
	nodeAuthCaches.start()
	podLister := nodeAuthCaches.pods.Lister()

	nodeTokenVerifier, err := initializeNodeTokenVerifier(ctx, clientset, cfg.OIDCIssuerURL, cfg.OIDCAudience, controllerServiceAccountTokenPath,
		nodeAuthCaches.wrapOIDCFactory(func(ctx context.Context, issuer, audience string) (serviceAccountTokenVerifier, error) {
			return authn.NewKubernetesOIDCVerifier(ctx, issuer, audience)
		}))
	if err != nil {
		klog.Fatalf("Failed to initialize node token verifier: %v", err)
	}

	// Create health state tracker
	healthState := &healthState{
		clientset:                     clientset,
		nodeAgentHealthPort:           cfg.NodeAgentHealthPort,
		nodeServingCA:                 certMgr,
		healthPort:                    cfg.HealthPort,
		azureTenantID:                 cfg.AzureTenantID,
		leaderElectionNS:              cfg.LeaderElection.ResourceNamespace,
		leaderElectionName:            cfg.LeaderElection.ResourceName,
		podIP:                         os.Getenv("POD_IP"),
		podName:                       os.Getenv("POD_NAME"),
		podUID:                        types.UID(os.Getenv("POD_UID")),
		nodeName:                      os.Getenv("NODE_NAME"),
		statusCache:                   NewNodeStatusCache(),
		staleThreshold:                cfg.StatusStaleThreshold,
		statusDetailCacheTTL:          cfg.StatusDetailCacheTTL,
		statusDetailRequestTimeout:    cfg.StatusDetailRequestTimeout,
		tokenAuth:                     newTokenAuthenticator(nodeTokenVerifier, []string{fmt.Sprintf("%s:unbounded-net-node", controllerNamespace)}),
		nodeServiceAccount:            fmt.Sprintf("%s:unbounded-net-node", controllerNamespace),
		nodeTokenVerifier:             nodeTokenVerifier,
		nodeAuthReady:                 nodeAuthCaches.readinessCheck(nodeTokenVerifier),
		registerAggregatedAPIServer:   cfg.RegisterAggregatedAPIServer,
		statusWSKeepaliveInterval:     cfg.StatusWSKeepaliveInterval,
		statusWSKeepaliveFailureCount: cfg.StatusWSKeepaliveFailureCount,
		nodeMTU:                       cfg.NodeMTU,
		maxPullConcurrency:            defaultMaxPullConcurrency,
		kubeProxyMonitor:              newKubeProxyMonitor(cfg.KubeProxyHealthInterval),
	}

	// Start kube-proxy health monitor in the background.
	go healthState.kubeProxyMonitor.Start(ctx)

	// Register all handlers on a unified mux and start the HTTPS server.
	startServer(ctx, cfg.HealthPort, cfg.RequireDashboardAuth, healthState, webhookServer, certMgr, tokenIssuer, tokenEndpointConfig{
		nodeTokenLifetime:   cfg.NodeTokenLifetime,
		viewerTokenLifetime: cfg.ViewerTokenLifetime,
		nodeServiceAccount:  healthState.nodeServiceAccount,
		verifier:            nodeTokenVerifier,
	})

	if cfg.DryRun {
		klog.Warning("Dry-run mode is not supported for site-based pod CIDR assignment; running normally")
	}

	// With leader election enabled, pod CIDR allocation is fenced to the period
	// in which this process has confirmed it holds the lease, so a deposed
	// leader that has not yet noticed cannot allocate CIDRs.
	var podCIDRFence *leaseFence
	if cfg.LeaderElection.Enabled {
		podCIDRFence = newLeaseFence(cfg.LeaderElection.RenewDeadline)
	}

	// runFunc creates and runs the controller - called only when becoming leader
	// This ensures the allocator and informer are created fresh with current state
	//
	// It blocks until ctx is canceled, and calls onReady once the site
	// controller has synced its caches and seeded its CIDR allocators. That
	// callback is what publishes this pod's Service endpoint, which the
	// operator waits for before registering the webhooks and the APIService.
	runFunc := func(ctx context.Context, onReady func()) {
		klog.Info("Creating informers and controllers")

		// Create informer factory
		informerFactory := informers.NewSharedInformerFactory(clientset, cfg.InformerResyncPeriod)

		var (
			gatewayPoolInformer cache.SharedIndexInformer
			sitePeeringInformer cache.SharedIndexInformer
			assignmentInformer  cache.SharedIndexInformer
			poolPeeringInformer cache.SharedIndexInformer
		)

		dynamicClient, err := dynamic.NewForConfig(restConfig)
		if err != nil {
			klog.Fatalf("Failed to create dynamic client: %v", err)
		}

		dynamicInformerFactory := dynamicinformer.NewDynamicSharedInformerFactory(dynamicClient, cfg.InformerResyncPeriod)
		gatewayPoolInformer = dynamicInformerFactory.ForResource(gatewayPoolGVR).Informer()
		sitePeeringInformer = dynamicInformerFactory.ForResource(sitePeeringGVR).Informer()
		assignmentInformer = dynamicInformerFactory.ForResource(siteGatewayPoolAssignmentGVR).Informer()
		poolPeeringInformer = dynamicInformerFactory.ForResource(gatewayPoolPeeringGVR).Informer()

		// Create and start site controller (shares the node informer factory)
		//
		// This is fatal rather than logged because the site controller is not
		// optional: it backs the mutating webhook's site resolver, and the
		// Service endpoint this pod publishes is only published once the site
		// controller reports ready. Continuing without it produces a leader
		// that holds the lease, passes its probes, and never publishes an
		// endpoint, so the operator withholds the webhook and APIService
		// registrations for as long as the pod lives. Exiting lets the pod
		// restart and the lease move, which is the same thing OnStoppedLeading
		// already does.
		siteCtrl, err := controller.NewSiteController(clientset, dynamicClient, dynamicInformerFactory, informerFactory)
		if err != nil {
			klog.Fatalf("Failed to create site controller: %v", err)
		}

		if podCIDRFence != nil {
			siteCtrl.SetLeaseFence(podCIDRFence)
		}

		webhookServer.SetNodeSiteResolver(siteCtrl)

		// Set informers in health state for efficient lookups in status endpoints
		healthState.setInformers(siteCtrl.GetNodeLister(), podLister, siteCtrl.GetSiteInformer(), gatewayPoolInformer, sitePeeringInformer, assignmentInformer, poolPeeringInformer)

		detailRequests, err := healthState.startDetailRequests(ctx, informerFactory.Core().V1().Nodes().Informer())
		if err != nil {
			klog.Errorf("Failed to start node detail requests: %v", err)

			return
		}
		defer detailRequests.Close()

		healthState.siteController = siteCtrl
		if healthState.clusterStatusCache != nil {
			healthState.clusterStatusCache.MarkFullRebuildNeeded()
		}

		// Register a node event handler to log MTU mismatches when a
		// node is added, updated (e.g. annotation change), or resynced.
		if cfg.NodeMTU > 0 {
			nodeMTU := cfg.NodeMTU

			if _, err := informerFactory.Core().V1().Nodes().Informer().AddEventHandler(cache.ResourceEventHandlerFuncs{
				AddFunc: func(obj interface{}) {
					if node, ok := obj.(*corev1.Node); ok {
						checkNodeMTUAnnotation(nodeMTU, node)
					}
				},
				UpdateFunc: func(_, newObj interface{}) {
					if node, ok := newObj.(*corev1.Node); ok {
						checkNodeMTUAnnotation(nodeMTU, node)
					}
				},
			}); err != nil {
				klog.Warningf("Failed to register node MTU watcher: %v", err)
			}
		}

		// Mark cluster status dirty when informer-watched resources change
		// so the pre-built status is refreshed.
		markDirty := func(_ interface{}) {
			if healthState.clusterStatusCache != nil {
				healthState.clusterStatusCache.MarkFullRebuildNeeded()
			}
		}
		dirtyHandler := cache.ResourceEventHandlerFuncs{
			AddFunc:    markDirty,
			UpdateFunc: func(_, newObj interface{}) { markDirty(newObj) },
			DeleteFunc: markDirty,
		}

		for _, inf := range []cache.SharedIndexInformer{
			siteCtrl.GetSiteInformer(), gatewayPoolInformer,
			sitePeeringInformer, assignmentInformer, poolPeeringInformer,
		} {
			if inf != nil {
				if _, err := inf.AddEventHandler(dirtyHandler); err != nil {
					klog.Warningf("Failed to register cluster status dirty watcher: %v", err)
				}
			}
		}

		nodeDirtyHandler := cache.ResourceEventHandlerFuncs{
			AddFunc: markDirty,
			UpdateFunc: func(oldObj, newObj interface{}) {
				oldNode, oldOK := oldObj.(*corev1.Node)

				newNode, newOK := newObj.(*corev1.Node)
				if !oldOK || !newOK || nodeUpdateAffectsClusterStatus(oldNode, newNode, time.Now()) {
					markDirty(newObj)
				}
			},
			DeleteFunc: markDirty,
		}

		if _, err := informerFactory.Core().V1().Nodes().Informer().AddEventHandler(nodeDirtyHandler); err != nil {
			klog.Warningf("Failed to register node dirty watcher for cluster status: %v", err)
		}

		// Trigger initial rebuild now that informers are set.
		if healthState.clusterStatusCache != nil {
			healthState.clusterStatusCache.MarkFullRebuildNeeded()
		}

		go func() {
			if err := siteCtrl.Run(ctx, 4); err != nil {
				klog.Errorf("Site controller error: %v", err)
			}
		}()

		go func() {
			select {
			case <-siteCtrl.Ready():
				onReady()
			case <-ctx.Done():
			}
		}()

		if cfg.ManagedKubeProxyEnabled {
			configuredImage := cfg.ManagedKubeProxyImage

			startManagedKubeProxyController(ctx, clientset, dynamicInformerFactory, informerFactory, controllerNamespace, func(ctx context.Context) (string, error) {
				return controller.ManagedKubeProxyImage(ctx, clientset, configuredImage)
			})
		} else {
			klog.Info("Managed kube-proxy controller disabled")
		}

		// Create and start gateway pool controller (shares the node informer factory)
		gatewayPoolCtrl, err := controller.NewGatewayPoolController(clientset, dynamicClient, dynamicInformerFactory, informerFactory)
		if err != nil {
			klog.Errorf("Failed to create gateway pool controller: %v", err)
		} else {
			go func() {
				if err := gatewayPoolCtrl.Run(ctx, 2); err != nil {
					klog.Errorf("Gateway pool controller error: %v", err)
				}
			}()
		}

		nodeAssignmentCtrl, err := controller.NewNodeAssignmentController(
			clientset,
			informerFactory.Core().V1().Nodes(),
			nodeAuthCaches.pods,
		)
		if err != nil {
			klog.Errorf("Failed to create Node assignment controller: %v", err)
		} else {
			go func() {
				if err := nodeAssignmentCtrl.Run(ctx, 2); err != nil {
					klog.Errorf("Node assignment controller error: %v", err)
				}
			}()
		}

		// Create and start peering aggregation controller
		peeringAggCtrl, err := controller.NewPeeringAggregationController(dynamicClient, dynamicInformerFactory)
		if err != nil {
			klog.Errorf("Failed to create peering aggregation controller: %v", err)
		} else {
			go func() {
				if err := peeringAggCtrl.Run(ctx, 2); err != nil {
					klog.Errorf("Peering aggregation controller error: %v", err)
				}
			}()
		}

		// Start the informers requested so far. Managed kube-proxy also starts
		// any informers it requests after image discovery completes.
		informerFactory.Start(ctx.Done())
		dynamicInformerFactory.Start(ctx.Done())

		if !cache.WaitForCacheSync(ctx.Done(), nodeAuthCaches.pods.Informer().HasSynced) {
			klog.Info("Leadership ended before the shared node Pod cache synced")
			return
		}

		<-ctx.Done()
	}

	// Run with or without leader election
	if cfg.LeaderElection.Enabled {
		if forceNotLeader {
			klog.Info("Force-not-leader enabled; staying in standby mode and skipping leader election acquisition")
			healthState.setLeader(false)
			<-ctx.Done()

			return nil
		}

		klog.Info("Leader election enabled, waiting for leadership...")
		runLeaderElection(ctx, cfg, clientset, healthState, podCIDRFence, runFunc)
	} else {
		klog.Info("Leader election disabled")
		runAsLeader(ctx, healthState, runFunc)
	}

	return nil
}

// startManagedKubeProxyController discovers the image and runs managed kube-proxy
// in the background so slow discovery cannot block the other controllers or
// shared informer startup. Failures are logged rather than returned.
func startManagedKubeProxyController(
	ctx context.Context,
	clientset kubernetes.Interface,
	dynamicInformerFactory dynamicinformer.DynamicSharedInformerFactory,
	informerFactory informers.SharedInformerFactory,
	namespace string,
	resolveImage func(context.Context) (string, error),
) {
	go func() {
		if ctx.Err() != nil {
			return
		}

		image, err := resolveImage(ctx)
		if err != nil {
			if ctx.Err() == nil {
				klog.Errorf("Managed kube-proxy controller not started: %v", err)
			}

			return
		}

		if ctx.Err() != nil {
			return
		}

		klog.Infof("Managed kube-proxy image: %s", image)

		kubeProxyCtrl, err := controller.NewManagedKubeProxyController(clientset, dynamicInformerFactory, informerFactory, controller.ManagedKubeProxyOptions{
			Namespace: namespace,
			Image:     image,
		})
		if err != nil {
			if ctx.Err() == nil {
				klog.Errorf("Failed to create managed kube-proxy controller: %v", err)
			}

			return
		}

		// Discovery may outlast the factories' initial Start. Start is
		// idempotent and also launches any informers the constructor just
		// requested, without depending on another controller's registrations.
		informerFactory.Start(ctx.Done())
		dynamicInformerFactory.Start(ctx.Done())

		if err := kubeProxyCtrl.Run(ctx, 2); err != nil && ctx.Err() == nil {
			klog.Errorf("Managed kube-proxy controller error: %v", err)
		}
	}()
}

// injectCABundle updates the webhook and APIService configurations with the
// controller's self-signed CA bundle so the API server can verify TLS
// connections to the webhook/aggregated API endpoints.
func injectCABundle(ctx context.Context, clientset kubernetes.Interface, restConfig *rest.Config, caBundle []byte, _ string) error {
	if len(caBundle) == 0 {
		return fmt.Errorf("CA bundle is empty")
	}

	// Update ValidatingWebhookConfiguration.
	vwc, err := clientset.AdmissionregistrationV1().ValidatingWebhookConfigurations().Get(ctx, "unbounded-net-validating-webhook", metav1.GetOptions{})
	if err != nil {
		klog.Warningf("Failed to get validating webhook configuration (may not be deployed yet): %v", err)
	} else {
		for i := range vwc.Webhooks {
			vwc.Webhooks[i].ClientConfig.CABundle = caBundle
		}

		if _, err := clientset.AdmissionregistrationV1().ValidatingWebhookConfigurations().Update(ctx, vwc, metav1.UpdateOptions{}); err != nil {
			return fmt.Errorf("failed to update validating webhook caBundle: %w", err)
		}

		klog.Infof("Updated validating webhook configuration caBundle")
	}

	// Update MutatingWebhookConfiguration.
	mwc, err := clientset.AdmissionregistrationV1().MutatingWebhookConfigurations().Get(ctx, "unbounded-net-mutating-webhook", metav1.GetOptions{})
	if err != nil {
		klog.Warningf("Failed to get mutating webhook configuration (may not be deployed yet): %v", err)
	} else {
		for i := range mwc.Webhooks {
			mwc.Webhooks[i].ClientConfig.CABundle = caBundle
		}

		if _, err := clientset.AdmissionregistrationV1().MutatingWebhookConfigurations().Update(ctx, mwc, metav1.UpdateOptions{}); err != nil {
			return fmt.Errorf("failed to update mutating webhook caBundle: %w", err)
		}

		klog.Infof("Updated mutating webhook configuration caBundle")
	}

	// Update APIService.
	apiRegClient, err := apiregistrationclientset.NewForConfig(restConfig)
	if err != nil {
		return fmt.Errorf("failed to create apiregistration client: %w", err)
	}

	apiSvc, err := apiRegClient.ApiregistrationV1().APIServices().Get(ctx, "v1alpha1.status.net.unbounded-cloud.io", metav1.GetOptions{})
	if err != nil {
		klog.Warningf("Failed to get APIService (may not be deployed yet): %v", err)
	} else {
		apiSvc.Spec.CABundle = caBundle
		if _, err := apiRegClient.ApiregistrationV1().APIServices().Update(ctx, apiSvc, metav1.UpdateOptions{}); err != nil {
			return fmt.Errorf("failed to update APIService caBundle: %w", err)
		}

		klog.Infof("Updated APIService caBundle")
	}

	return nil
}
