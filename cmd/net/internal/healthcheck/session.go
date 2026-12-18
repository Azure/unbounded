// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package healthcheck

import (
	"context"
	"crypto/rand"
	"encoding/binary"
	"errors"
	"net"
	"sync"
	"time"

	"google.golang.org/protobuf/proto"
	"k8s.io/klog/v2"

	pb "github.com/Azure/unbounded/cmd/net/internal/healthcheck/proto"
)

// stateEvent represents a session state transition to be delivered via the
// callback channel so that callbacks are serialized by callbackLoop.
type stateEvent struct {
	newState SessionState
	oldState SessionState
}

// flapWindowDuration is the sliding window over which state transitions
// (flaps) are counted for backoff calculation.
const flapWindowDuration = 5 * time.Minute

const maxOutstandingProbes = 16

// session tracks the health state of a single remote peer.
// It sends periodic probes and monitors for replies to determine
// if the peer is up.
type session struct {
	peerHostname   string
	remoteHostname string
	ownsConn       bool
	overlayIP      net.IP
	port           int
	localHost      string
	probePhaseSeed uint64

	mu                 sync.Mutex
	settings           HealthCheckSettings
	probeRevision      uint64
	state              SessionState
	stateSince         time.Time
	lastReceived       time.Time
	detectGraceUntil   time.Time
	lastRTT            time.Duration
	packetsSent        uint64
	packetsReceived    uint64
	consecutiveReplies int
	flapTimestamps     []time.Time
	pendingProbes      map[uint64]time.Time
	onStateChange      StateChangeFunc

	conn             net.PacketConn
	cancel           context.CancelFunc
	callbackCh       chan stateEvent
	probeSettingsCh  chan struct{}
	detectSettingsCh chan struct{}
	wg               sync.WaitGroup
	started          bool
}

// sessionConfig holds the parameters needed to create a new session.
type sessionConfig struct {
	peerHostname  string
	overlayIP     net.IP
	port          int
	localHostname string
	settings      HealthCheckSettings
	onChange      StateChangeFunc
	conn          net.PacketConn
	// Tests can inject the phase fraction, not an unchecked timer duration.
	probePhaseSeed *uint64
}

// newSession creates a new health check session for a remote peer.
func newSession(cfg sessionConfig) *session {
	now := time.Now()

	seed := peerProbePhaseSeed(cfg.localHostname, cfg.peerHostname)
	if cfg.probePhaseSeed != nil {
		seed = *cfg.probePhaseSeed
	}

	return &session{
		peerHostname:     cfg.peerHostname,
		overlayIP:        cfg.overlayIP,
		port:             cfg.port,
		localHost:        cfg.localHostname,
		probePhaseSeed:   seed,
		settings:         cfg.settings,
		state:            StateDown,
		stateSince:       now,
		pendingProbes:    make(map[uint64]time.Time),
		onStateChange:    cfg.onChange,
		conn:             cfg.conn,
		callbackCh:       make(chan stateEvent, 8),
		probeSettingsCh:  make(chan struct{}, 1),
		detectSettingsCh: make(chan struct{}, 1),
	}
}

// start begins sending probes and monitoring for timeouts.
func (s *session) start(ctx context.Context) {
	ctx, s.cancel = context.WithCancel(ctx)
	s.started = true
	s.wg.Add(3)

	go s.probeLoop(ctx)
	go s.detectLoop(ctx)
	go s.callbackLoop(ctx)

	if s.ownsConn {
		s.wg.Add(1)
		go s.receiveScopedReplies()
	}
}

// stop halts probe sending and detection.
func (s *session) stop() {
	if s.cancel != nil {
		s.cancel()
	}

	if s.ownsConn {
		if err := s.conn.Close(); err != nil && !errors.Is(err, net.ErrClosed) {
			klog.V(4).Infof("healthcheck: close scoped socket for %s: %v", s.peerHostname, err)
		}
	}

	if s.started {
		s.wg.Wait()
	}
}

// receiveReply processes a reply packet from the peer.
func (s *session) receiveReply(pkt *pb.HealthCheckPacket) {
	now := time.Now()

	remoteHostname := s.remoteHostname
	if remoteHostname == "" {
		remoteHostname = s.peerHostname
	}

	if pkt.Type != pb.PacketType_REPLY || pkt.SourceHostname != remoteHostname || pkt.DestinationHostname != s.localHost {
		return
	}

	rtt := time.Duration(now.UnixNano()-pkt.TimestampNs) * time.Nanosecond
	if rtt < 0 {
		rtt = 0
	}

	s.mu.Lock()

	sentAt, ok := s.pendingProbes[pkt.SequenceNumber]
	if !ok || now.Sub(sentAt) > s.detectTimeout() {
		s.mu.Unlock()
		return
	}

	delete(s.pendingProbes, pkt.SequenceNumber)

	s.lastReceived = now
	s.detectGraceUntil = time.Time{}
	s.lastRTT = rtt
	s.packetsReceived++

	oldState := s.state
	if oldState == StateDown {
		s.consecutiveReplies++
	}

	threshold := s.requiredUpCount()
	replies := s.consecutiveReplies
	s.mu.Unlock()

	metricPacketsReceived.Inc()
	metricRTT.Observe(rtt.Seconds())

	if oldState == StateDown && replies >= threshold {
		s.setState(StateUp)
	}
}

// status returns the current peer status.
func (s *session) status() *PeerStatus {
	s.mu.Lock()
	defer s.mu.Unlock()

	return &PeerStatus{
		State:              s.state,
		Since:              s.stateSince,
		LastRTT:            s.lastRTT,
		PacketsSent:        s.packetsSent,
		PacketsReceived:    s.packetsReceived,
		ConsecutiveReplies: s.consecutiveReplies,
		RequiredReplies:    s.requiredUpCount(),
		FlapCount:          len(s.flapTimestamps),
	}
}

// updateSettings applies new health check settings.
func (s *session) updateSettings(settings HealthCheckSettings) {
	s.mu.Lock()
	if s.settings == settings {
		s.mu.Unlock()
		return
	}

	oldTimeout := s.detectTimeout()
	probeChanged := s.settings.TransmitInterval != settings.TransmitInterval
	cadenceChanged := probeChanged ||
		s.settings.ReceiveInterval != settings.ReceiveInterval ||
		s.settings.DetectMultiplier != settings.DetectMultiplier

	s.settings = settings
	if probeChanged {
		s.probeRevision++
	}

	newTimeout := s.detectTimeout()
	now := time.Now()

	graceActive := now.Before(s.detectGraceUntil)
	if s.state == StateUp && cadenceChanged && (newTimeout < oldTimeout || graceActive) {
		// A reply from the old cadence may already exceed the new timeout.
		// Allow the first newly scheduled probe one nominal reply timeout.
		// Receive-only changes retain the existing phase, at most one TX away.
		firstProbe := settings.TransmitInterval
		if probeChanged {
			firstProbe = s.probePhase(settings.TransmitInterval)
		}

		s.detectGraceUntil = now.Add(firstProbe).Add(newTimeout)
	} else if cadenceChanged {
		s.detectGraceUntil = time.Time{}
	}
	s.mu.Unlock()

	// Coalesced wakeups read the latest settings. Receive/backoff changes do not
	// disturb a running transmit phase.
	if probeChanged {
		select {
		case s.probeSettingsCh <- struct{}{}:
		default:
		}
	}

	if newTimeout != oldTimeout {
		select {
		case s.detectSettingsCh <- struct{}{}:
		default:
		}
	}
}

func (s *session) probeLoop(ctx context.Context) {
	defer s.wg.Done()

	s.mu.Lock()
	interval := s.settings.TransmitInterval
	revision := s.probeRevision
	s.mu.Unlock()

	phaseTimer := time.NewTimer(s.probePhase(interval))
	defer phaseTimer.Stop()

	var (
		ticker *time.Ticker
		ticks  <-chan time.Time
	)

	defer func() {
		if ticker != nil {
			ticker.Stop()
		}
	}()

	resetPhase := func() bool {
		s.mu.Lock()
		newInterval := s.settings.TransmitInterval
		newRevision := s.probeRevision
		s.mu.Unlock()

		if newRevision == revision {
			return false
		}

		interval = newInterval
		revision = newRevision

		if ticker != nil {
			ticker.Stop()
			ticker = nil
			ticks = nil
		}

		phaseTimer.Reset(s.probePhase(interval))

		return true
	}

	for {
		select {
		case <-ctx.Done():
			return
		case <-s.probeSettingsCh:
			resetPhase()
		case <-phaseTimer.C:
			if resetPhase() {
				continue
			}

			ticker = time.NewTicker(interval)
			ticks = ticker.C

			s.sendProbe()
		case <-ticks:
			if resetPhase() {
				continue
			}

			s.sendProbe()
		}
	}
}

func (s *session) detectLoop(ctx context.Context) {
	defer s.wg.Done()
	// Check at half the detect timeout for faster detection.
	s.mu.Lock()
	timeout := s.detectTimeout()
	s.mu.Unlock()

	checkInterval := timeout / 2
	if checkInterval < 100*time.Millisecond {
		checkInterval = 100 * time.Millisecond
	}

	ticker := time.NewTicker(checkInterval)
	defer ticker.Stop()

	for {
		select {
		case <-ctx.Done():
			return
		case <-s.detectSettingsCh:
			s.mu.Lock()
			timeout = s.detectTimeout()
			s.mu.Unlock()

			checkInterval = max(timeout/2, 100*time.Millisecond)
			ticker.Reset(checkInterval)
		case <-ticker.C:
			s.mu.Lock()
			state := s.state
			timeout = s.detectTimeout()
			expired := s.replyTimedOut(time.Now())
			// Reset consecutive replies counter when we detect a timeout,
			// whether currently Up (transitioning to Down) or already Down
			// (stale counter from a partial reply burst).
			if expired {
				s.consecutiveReplies = 0
			}
			s.mu.Unlock()

			if state == StateAdminDown {
				continue
			}

			if state == StateUp && expired {
				// A reply or settings update may have arrived after the snapshot.
				if s.setStateIf(StateDown, func() bool {
					return s.state == StateUp && s.replyTimedOut(time.Now())
				}) {
					metricPacketsTimeout.Inc()
				}
			}

			// Update check interval if settings changed.
			newCheck := timeout / 2
			if newCheck < 100*time.Millisecond {
				newCheck = 100 * time.Millisecond
			}

			if newCheck != checkInterval {
				checkInterval = newCheck
				ticker.Reset(checkInterval)
			}
		}
	}
}

// replyTimedOut requires s.mu and leaves the configured timeout unchanged.
func (s *session) replyTimedOut(now time.Time) bool {
	return !s.lastReceived.IsZero() && now.Sub(s.lastReceived) > s.detectTimeout() && !now.Before(s.detectGraceUntil)
}

func (s *session) detectTimeout() time.Duration {
	tx := s.settings.TransmitInterval
	rx := s.settings.ReceiveInterval

	maxInterval := tx
	if rx > maxInterval {
		maxInterval = rx
	}

	return time.Duration(s.settings.DetectMultiplier) * maxInterval
}

func (s *session) sendProbe() {
	now := time.Now()

	s.mu.Lock()
	for existing, sentAt := range s.pendingProbes {
		if now.Sub(sentAt) > s.detectTimeout() {
			delete(s.pendingProbes, existing)
		}
	}

	for len(s.pendingProbes) >= maxOutstandingProbes {
		var (
			oldest     uint64
			oldestTime time.Time
		)
		for pending, sentAt := range s.pendingProbes {
			if oldestTime.IsZero() || sentAt.Before(oldestTime) {
				oldest, oldestTime = pending, sentAt
			}
		}

		delete(s.pendingProbes, oldest)
	}

	var seq uint64

	for {
		var challenge [8]byte
		if _, err := rand.Read(challenge[:]); err != nil {
			s.mu.Unlock()
			klog.Errorf("healthcheck: failed to generate probe challenge for %s: %v", s.peerHostname, err)

			return
		}

		seq = binary.BigEndian.Uint64(challenge[:])
		if seq == 0 {
			continue
		}

		if _, exists := s.pendingProbes[seq]; !exists {
			break
		}
	}

	s.pendingProbes[seq] = now
	s.mu.Unlock()

	destination := s.remoteHostname
	if destination == "" {
		destination = s.peerHostname
	}

	pkt := &pb.HealthCheckPacket{
		SourceHostname:      s.localHost,
		DestinationHostname: destination,
		SequenceNumber:      seq,
		TimestampNs:         time.Now().UnixNano(),
		Type:                pb.PacketType_REQUEST,
	}

	data, err := proto.Marshal(pkt)
	if err != nil {
		s.mu.Lock()
		delete(s.pendingProbes, seq)
		s.mu.Unlock()
		klog.Errorf("healthcheck: failed to marshal probe for %s: %v", s.peerHostname, err)

		return
	}

	s.mu.Lock()
	addr := &net.UDPAddr{IP: s.overlayIP, Port: s.port}
	s.mu.Unlock()

	if _, err := s.conn.WriteTo(data, addr); err != nil {
		s.mu.Lock()
		delete(s.pendingProbes, seq)
		s.mu.Unlock()
		klog.V(4).Infof("healthcheck: failed to send probe to %s (%s): %v",
			s.peerHostname, addr, err)

		return
	}

	s.mu.Lock()
	s.packetsSent++
	s.mu.Unlock()
	metricPacketsSent.Inc()
}

// Scoped sessions use separate UDP sockets so replies cannot satisfy a
// different relationship's probe to the same node.
func (s *session) receiveScopedReplies() {
	defer s.wg.Done()

	buffer := make([]byte, 4096)
	for {
		n, from, err := s.conn.ReadFrom(buffer)
		if err != nil {
			return
		}

		address, ok := from.(*net.UDPAddr)
		if !ok || address.Port != s.port {
			continue
		}

		// A multihomed peer can reply from its CNI router IP. The dedicated
		// socket and packet hostnames keep relationship replies separate.
		packet := &pb.HealthCheckPacket{}
		if err := proto.Unmarshal(buffer[:n], packet); err != nil {
			continue
		}

		if packet.Type == pb.PacketType_REPLY && packet.SourceHostname == s.remoteHostname && packet.DestinationHostname == s.localHost {
			s.receiveReply(packet)
		}
	}
}

func (s *session) setState(newState SessionState) {
	s.setStateIf(newState, nil)
}

func (s *session) setStateIf(newState SessionState, ready func() bool) bool {
	s.mu.Lock()

	oldState := s.state
	if oldState == newState || (ready != nil && !ready()) {
		s.mu.Unlock()
		return false
	}

	s.state = newState

	s.stateSince = time.Now()
	if newState == StateDown {
		s.consecutiveReplies = 0
	}
	// Track the flap and trim entries outside the sliding window.
	now := time.Now()
	s.flapTimestamps = append(s.flapTimestamps, now)
	s.trimFlapTimestamps(now)
	s.mu.Unlock()

	klog.Infof("healthcheck: peer %s state %s -> %s", s.peerHostname, oldState, newState)
	metricSessionFlaps.Inc()

	select {
	case s.callbackCh <- stateEvent{newState: newState, oldState: oldState}:
	default:
		klog.V(2).Infof("healthcheck: callback channel full for peer %s, dropping %s -> %s",
			s.peerHostname, oldState, newState)
	}

	return true
}

// trimFlapTimestamps removes flap timestamps older than flapWindowDuration.
// Must be called with s.mu held.
func (s *session) trimFlapTimestamps(now time.Time) {
	cutoff := now.Add(-flapWindowDuration)

	i := 0
	for i < len(s.flapTimestamps) && s.flapTimestamps[i].Before(cutoff) {
		i++
	}

	if i > 0 {
		s.flapTimestamps = s.flapTimestamps[i:]
	}
}

// requiredUpCount computes the number of consecutive replies needed before
// transitioning from Down to Up, incorporating flap-based backoff.
// Must be called with s.mu held.
func (s *session) requiredUpCount() int {
	flapCount := len(s.flapTimestamps)
	base := s.settings.DetectMultiplier

	mult := flapCount
	if mult < 1 {
		mult = 1
	}

	required := base * mult

	maxBackoff := s.settings.MaxBackoff
	if maxBackoff <= 0 {
		maxBackoff = 120 * time.Second
	}

	maxAllowed := int(maxBackoff / s.settings.TransmitInterval)
	if maxAllowed < 1 {
		maxAllowed = 1
	}

	if required > maxAllowed {
		required = maxAllowed
	}

	return required
}

// callbackLoop serializes state-change callbacks so they are delivered in
// order and never concurrently. It re-checks the session state before
// invoking the callback to skip stale events.
func (s *session) callbackLoop(ctx context.Context) {
	defer s.wg.Done()

	for {
		select {
		case <-ctx.Done():
			// Drain remaining events before exiting.
			for {
				select {
				case evt := <-s.callbackCh:
					s.invokeCallback(evt)
				default:
					return
				}
			}
		case evt := <-s.callbackCh:
			s.invokeCallback(evt)
		}
	}
}

// invokeCallback delivers a single state-change event to the registered
// callback after confirming the event is still current.
func (s *session) invokeCallback(evt stateEvent) {
	s.mu.Lock()
	currentState := s.state
	onChange := s.onStateChange
	s.mu.Unlock()

	if evt.newState != currentState {
		klog.V(4).Infof("healthcheck: stale callback for peer %s: event %s -> %s, current state is %s",
			s.peerHostname, evt.oldState, evt.newState, currentState)

		return
	}

	if onChange != nil {
		onChange(s.peerHostname, evt.newState, evt.oldState)
	}
}
