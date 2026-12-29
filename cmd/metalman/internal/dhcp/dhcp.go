// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package dhcp

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"strings"
	"time"

	"github.com/insomniacslk/dhcp/dhcpv4"
	"github.com/insomniacslk/dhcp/dhcpv4/server4"
	"sigs.k8s.io/controller-runtime/pkg/client"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/metalman/internal/indexing"
	"github.com/Azure/unbounded/cmd/metalman/internal/netboot"
)

type Server struct {
	Interface         string
	Port              int
	Reader            client.Reader
	ServerIP          net.IP
	OCICache          *netboot.OCICache
	ServeURL          string
	DefaultNetbootRef string
}

func (s *Server) NeedLeaderElection() bool {
	// Responding to unicast packets is always safe.
	// But we need election when binding to an interface (e.g. listening for multicast)
	return s.Interface != ""
}

func (s *Server) Start(ctx context.Context) error {
	port := s.Port
	if port == 0 {
		port = 67
	}

	// Bind to an interface if configured
	var conn net.PacketConn

	if s.Interface != "" {
		srv, err := server4.NewServer(s.Interface, &net.UDPAddr{IP: net.IPv4zero, Port: port}, s.handler)
		if err != nil {
			return fmt.Errorf("creating DHCP server: %w", err)
		}

		go func() {
			<-ctx.Done()
			srv.Close() //nolint:errcheck // Best-effort shutdown of DHCP server.
		}()

		slog.Info("starting DHCP server", "interface", s.Interface, "port", port)

		return srv.Serve()
	}

	// Bind to a port if not bound to an interface
	var err error

	conn, err = net.ListenPacket("udp4", fmt.Sprintf(":%d", port))
	if err != nil {
		return fmt.Errorf("creating DHCP listener: %w", err)
	}

	go func() {
		<-ctx.Done()
		conn.Close() //nolint:errcheck // Best-effort shutdown of DHCP listener.
	}()

	slog.Info("starting DHCP server (relay only)", "port", port)
	s.serve(conn)

	return nil
}

func (s *Server) serve(conn net.PacketConn) {
	defer conn.Close() //nolint:errcheck // Best-effort close of DHCP connection.

	buf := make([]byte, 4096)
	for {
		n, peer, err := conn.ReadFrom(buf)
		if err != nil {
			if errors.Is(err, net.ErrClosed) {
				return
			}

			slog.Error("reading DHCP packet", "err", err)
			time.Sleep(50 * time.Millisecond)

			continue
		}

		m, err := dhcpv4.FromBytes(buf[:n])
		if err != nil {
			slog.Error("parsing DHCP packet", "err", err)
			continue
		}

		go s.handler(conn, peer, m)
	}
}

func (s *Server) handler(conn net.PacketConn, peer net.Addr, m *dhcpv4.DHCPv4) {
	if m.MessageType() != dhcpv4.MessageTypeDiscover && m.MessageType() != dhcpv4.MessageTypeRequest {
		return
	}

	// In relay-only mode (no interface configured), only respond to packets
	// forwarded by a DHCP relay agent. Relay agents set the GatewayIPAddr
	// (giaddr) field; direct client packets leave it zeroed.
	if s.Interface == "" && (m.GatewayIPAddr == nil || m.GatewayIPAddr.IsUnspecified()) {
		return
	}

	mac := strings.ToLower(m.ClientHWAddr.String())
	log := slog.With("mac", mac, "type", m.MessageType().String())

	// A DHCPREQUEST naming another server identifier means the client chose
	// that server's offer (RFC 2131 section 4.3.2, SELECTING state). Stay out
	// of it so the client binds to the server it selected.
	if m.MessageType() == dhcpv4.MessageTypeRequest {
		if sid := m.ServerIdentifier(); sid != nil && !sid.IsUnspecified() && s.ServerIP != nil && !sid.Equal(s.ServerIP) {
			log.Debug("ignoring DHCP request for another server", "serverIdentifier", sid.String())
			return
		}
	}

	ctx := context.Background()

	var list v1alpha3.MachineList
	if err := s.Reader.List(ctx, &list, client.MatchingFields{indexing.IndexNodeByMAC: mac}); err != nil {
		log.Error("listing Machines by MAC", "err", err)
		return
	}

	if len(list.Items) == 0 {
		return
	}

	node := &list.Items[0]
	if node.Spec.Netboot() == nil {
		return
	}

	var lease *v1alpha3.DHCPLease

	for i := range node.Spec.Netboot().DHCPLeases {
		if strings.EqualFold(node.Spec.Netboot().DHCPLeases[i].MAC, mac) {
			lease = &node.Spec.Netboot().DHCPLeases[i]
			break
		}
	}

	if lease == nil {
		return
	}

	// For held leases, the installed OS runs a DHCP client only to keep the
	// lease with the site DHCP server. Answer only boot firmware (PXE or UEFI
	// HTTP boot), so the OS client binds to the site server instead of us.
	// GRUB and the installer initramfs use firmware and static addressing and
	// do not send their own DHCP requests.
	if lease.HoldLease && !isBootFirmwareRequest(m) {
		log.Debug("ignoring non-firmware DHCP request for held lease", "node", node.Name, "vendorClass", m.ClassIdentifier())
		return
	}

	clientIP := net.ParseIP(lease.IPv4).To4()
	if clientIP == nil {
		log.Error("invalid IPv4 on lease", "ipv4", lease.IPv4)
		return
	}

	nextServer := s.ServerIP
	if node.Spec.Netboot().TargetBootProtocol() == v1alpha3.PXEBootProtocolVirtualMedia {
		nextServer = net.IPv4zero
	}

	resp, err := dhcpv4.NewReplyFromRequest(
		m,
		dhcpv4.WithYourIP(clientIP),
		dhcpv4.WithServerIP(nextServer),
		dhcpv4.WithOption(dhcpv4.OptSubnetMask(net.IPMask(net.ParseIP(lease.SubnetMask).To4()))),
		dhcpv4.WithOption(dhcpv4.OptServerIdentifier(s.ServerIP)),
		dhcpv4.WithOption(dhcpv4.OptIPAddressLeaseTime(86400*time.Second)),
	)
	if err != nil {
		log.Error("building DHCP response", "err", err)
		return
	}

	if gw := net.ParseIP(lease.Gateway).To4(); gw != nil {
		resp.UpdateOption(dhcpv4.OptRouter(gw))
	}

	if len(lease.DNS) > 0 {
		dnsIPs := make([]net.IP, 0, len(lease.DNS))
		for _, s := range lease.DNS {
			if ip := net.ParseIP(s).To4(); ip != nil {
				dnsIPs = append(dnsIPs, ip)
			}
		}

		if len(dnsIPs) > 0 {
			resp.UpdateOption(dhcpv4.OptDNS(dnsIPs...))
		}
	}

	netbootImage := node.Spec.Netboot().NetbootImage
	if netbootImage == "" {
		netbootImage = s.DefaultNetbootRef
	}

	if netbootImage != "" && s.OCICache != nil && node.Spec.Netboot().TargetBootProtocol() != v1alpha3.PXEBootProtocolVirtualMedia {
		architecture := node.Spec.Netboot().TargetArchitecture()

		meta, err := s.OCICache.MetadataForRefArchitecture(netbootImage, architecture)
		if err != nil {
			log.Warn("OCI image metadata not available", "image", netbootImage, "architecture", architecture, "err", err)
		} else if node.Spec.Netboot().TargetBootProtocol() == v1alpha3.PXEBootProtocolHTTP {
			if isHTTPClientRequest(m) {
				bootURL, err := netboot.JoinServeURLPath(s.ServeURL, netboot.HTTPBootPathFromMetadata(meta))
				if err != nil {
					log.Warn("HTTP boot URL not available", "image", netbootImage, "architecture", architecture, "err", err)
				} else {
					resp.UpdateOption(dhcpv4.OptBootFileName(bootURL))
				}
			}
		} else if meta.DHCPBootImageName != "" {
			resp.UpdateOption(dhcpv4.OptTFTPServerName(s.ServerIP.String()))
			resp.UpdateOption(dhcpv4.OptBootFileName(meta.DHCPBootImageName))
			resp.ServerIPAddr = s.ServerIP
		}
	}

	switch m.MessageType() {
	case dhcpv4.MessageTypeDiscover:
		resp.UpdateOption(dhcpv4.OptMessageType(dhcpv4.MessageTypeOffer))
	case dhcpv4.MessageTypeRequest:
		resp.UpdateOption(dhcpv4.OptMessageType(dhcpv4.MessageTypeAck))
	}

	var dest net.Addr
	if !m.GatewayIPAddr.IsUnspecified() && m.GatewayIPAddr != nil {
		dest = &net.UDPAddr{IP: m.GatewayIPAddr, Port: 67}
	} else {
		dest = peer
	}

	log.Info("sending DHCP response", "node", node.Name, "ip", lease.IPv4, "response", resp.MessageType().String())

	if _, err := conn.WriteTo(resp.ToBytes(), dest); err != nil {
		log.Error("sending DHCP response", "err", err)
	}
}

func isBootFirmwareRequest(m *dhcpv4.DHCPv4) bool {
	return strings.HasPrefix(m.ClassIdentifier(), "PXEClient") || isHTTPClientRequest(m)
}

func isHTTPClientRequest(m *dhcpv4.DHCPv4) bool {
	return strings.HasPrefix(m.ClassIdentifier(), "HTTPClient")
}
