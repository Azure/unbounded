// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package healthcheck

import (
	"context"
	"net"
	"sync"
	"testing"
	"time"

	"google.golang.org/protobuf/proto"

	pb "github.com/Azure/unbounded/cmd/net/internal/healthcheck/proto"
)

func TestScopedSessionMultihomedReplies(t *testing.T) {
	for _, tc := range []struct {
		name, source, destination string
		wrongPort                 bool
		kind                      pb.PacketType
		wantReceived              uint64
	}{
		{name: "multihomed reply", source: "remote", destination: "local", kind: pb.PacketType_REPLY, wantReceived: 1},
		{name: "wrong source hostname", source: "other", destination: "local", kind: pb.PacketType_REPLY},
		{name: "wrong destination hostname", source: "remote", destination: "other", kind: pb.PacketType_REPLY},
		{name: "request", source: "remote", destination: "local", kind: pb.PacketType_REQUEST},
		{name: "wrong source port", source: "remote", destination: "local", kind: pb.PacketType_REPLY, wrongPort: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			conn, err := net.ListenPacket("udp4", "127.0.0.1:0")
			if err != nil {
				t.Fatal(err)
			}
			defer func() { _ = conn.Close() }()

			remote, err := net.ListenPacket("udp4", "127.0.0.2:0")
			if err != nil {
				t.Fatal(err)
			}
			defer func() { _ = remote.Close() }()

			port := remote.LocalAddr().(*net.UDPAddr).Port
			if tc.wrongPort {
				port++
			}

			s := newSession(sessionConfig{
				peerHostname: "remote/assignment/pool", overlayIP: net.ParseIP("127.0.0.1"),
				port: port, localHostname: "local", settings: DefaultSettings(), conn: conn,
			})
			s.remoteHostname = "remote"
			s.mu.Lock()
			s.pendingProbes[42] = time.Now()
			s.mu.Unlock()

			packet, err := proto.Marshal(&pb.HealthCheckPacket{
				SourceHostname: tc.source, DestinationHostname: tc.destination,
				Type: tc.kind, TimestampNs: time.Now().UnixNano(), SequenceNumber: 42,
			})
			if err != nil {
				t.Fatal(err)
			}

			if _, err := remote.WriteTo(packet, conn.LocalAddr()); err != nil {
				t.Fatal(err)
			}

			if err := conn.SetReadDeadline(time.Now().Add(100 * time.Millisecond)); err != nil {
				t.Fatal(err)
			}

			s.wg.Add(1)
			go s.receiveScopedReplies()

			s.wg.Wait()

			if received := s.status().PacketsReceived; received != tc.wantReceived {
				t.Fatalf("received %d replies, want %d", received, tc.wantReceived)
			}
		})
	}
}

func TestSessionGoesUpOnReply(t *testing.T) {
	conn, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("ListenPacket: %v", err)
	}

	defer func() { _ = conn.Close() }()

	stateChanges := make(chan SessionState, 10)

	detectMult := 3
	s := newSession(sessionConfig{
		peerHostname:  "peer-a",
		overlayIP:     net.ParseIP("127.0.0.1"),
		port:          conn.LocalAddr().(*net.UDPAddr).Port,
		localHostname: "local",
		settings: HealthCheckSettings{
			TransmitInterval: 50 * time.Millisecond,
			ReceiveInterval:  50 * time.Millisecond,
			DetectMultiplier: detectMult,
		},
		onChange: func(peer string, newState, oldState SessionState) {
			stateChanges <- newState
		},
		conn: conn,
	})

	if s.state != StateDown {
		t.Fatalf("expected initial state Down, got %s", s.state)
	}

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	s.start(ctx)
	defer s.stop()

	// Send fewer than DetectMultiplier replies -- session must stay Down.
	for i := 0; i < detectMult-1; i++ {
		pkt := &pb.HealthCheckPacket{
			SourceHostname: "peer-a",
			TimestampNs:    time.Now().UnixNano(),
			Type:           pb.PacketType_REPLY,
		}
		receiveReplyForTest(s, pkt)
	}

	select {
	case state := <-stateChanges:
		t.Fatalf("unexpected state change to %s before reaching DetectMultiplier", state)
	case <-time.After(100 * time.Millisecond):
		// Good -- no state change yet.
	}

	status := s.status()
	if status.State != StateDown {
		t.Errorf("expected status Down after %d replies, got %s", detectMult-1, status.State)
	}

	// Send the final reply to reach DetectMultiplier -- session should go Up.
	pkt := &pb.HealthCheckPacket{
		SourceHostname: "peer-a",
		TimestampNs:    time.Now().UnixNano(),
		Type:           pb.PacketType_REPLY,
	}
	receiveReplyForTest(s, pkt)

	select {
	case state := <-stateChanges:
		if state != StateUp {
			t.Errorf("expected StateUp, got %s", state)
		}
	case <-time.After(time.Second):
		t.Fatal("timed out waiting for state change")
	}

	status = s.status()
	if status.State != StateUp {
		t.Errorf("expected status Up, got %s", status.State)
	}

	if status.PacketsReceived != uint64(detectMult) {
		t.Errorf("expected %d packets received, got %d", detectMult, status.PacketsReceived)
	}

	if status.RequiredReplies != detectMult {
		t.Errorf("expected RequiredReplies=%d, got %d", detectMult, status.RequiredReplies)
	}
}

func TestSessionRejectsUnsolicitedAndReplayedReplies(t *testing.T) {
	remote, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = remote.Close() }()

	sender, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = sender.Close() }()

	s := newSession(sessionConfig{
		peerHostname: "peer-a", overlayIP: net.ParseIP("127.0.0.1"),
		port: remote.LocalAddr().(*net.UDPAddr).Port, localHostname: "local",
		settings: HealthCheckSettings{TransmitInterval: time.Second, ReceiveInterval: time.Second, DetectMultiplier: 1},
		conn:     sender,
	})
	reply := &pb.HealthCheckPacket{
		SourceHostname: "peer-a", DestinationHostname: "local",
		SequenceNumber: 123, Type: pb.PacketType_REPLY, TimestampNs: time.Now().UnixNano(),
	}
	s.receiveReply(reply)

	if s.status().PacketsReceived != 0 {
		t.Fatal("unsolicited reply was accepted")
	}

	s.sendProbe()

	if err := remote.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
		t.Fatal(err)
	}

	buf := make([]byte, maxPacketSize)

	n, _, err := remote.ReadFrom(buf)
	if err != nil {
		t.Fatal(err)
	}

	probe := &pb.HealthCheckPacket{}
	if err := proto.Unmarshal(buf[:n], probe); err != nil {
		t.Fatal(err)
	}

	if probe.SequenceNumber == 0 {
		t.Fatal("probe must carry a nonzero challenge")
	}

	reply.SequenceNumber = probe.SequenceNumber
	reply.SourceHostname = "other-peer"
	s.receiveReply(reply)
	reply.SourceHostname = "peer-a"
	reply.SequenceNumber ^= 1
	s.receiveReply(reply)

	if s.status().PacketsReceived != 0 {
		t.Fatal("wrong peer or challenge was accepted")
	}

	reply.SequenceNumber = probe.SequenceNumber
	s.receiveReply(reply)
	s.receiveReply(reply)

	if status := s.status(); status.PacketsReceived != 1 || status.State != StateUp {
		t.Fatalf("expected one accepted reply, got %+v", status)
	}

	s.sendProbe()

	n, _, err = remote.ReadFrom(buf)
	if err != nil {
		t.Fatal(err)
	}

	if err := proto.Unmarshal(buf[:n], probe); err != nil {
		t.Fatal(err)
	}

	s.mu.Lock()
	s.pendingProbes[probe.SequenceNumber] = time.Now().Add(-s.detectTimeout() - time.Second)
	s.mu.Unlock()

	reply.SequenceNumber = probe.SequenceNumber
	s.receiveReply(reply)

	if s.status().PacketsReceived != 1 {
		t.Fatal("expired challenge was accepted")
	}
}

func TestSessionKeepsOutstandingProbesUntilDetectionTimeout(t *testing.T) {
	remote, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = remote.Close() }()

	sender, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = sender.Close() }()

	s := newSession(sessionConfig{
		peerHostname: "peer-a", overlayIP: net.ParseIP("127.0.0.1"),
		port: remote.LocalAddr().(*net.UDPAddr).Port, localHostname: "local",
		settings: HealthCheckSettings{TransmitInterval: 100 * time.Millisecond, ReceiveInterval: 5 * time.Second, DetectMultiplier: 3},
		conn:     sender,
	})
	if err := s.settings.validate(); err != nil {
		t.Fatal(err)
	}

	s.sendProbe()

	if err := remote.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
		t.Fatal(err)
	}

	buf := make([]byte, maxPacketSize)

	n, _, err := remote.ReadFrom(buf)
	if err != nil {
		t.Fatal(err)
	}

	first := &pb.HealthCheckPacket{}
	if err := proto.Unmarshal(buf[:n], first); err != nil {
		t.Fatal(err)
	}

	for range 17 {
		s.sendProbe()
	}

	s.receiveReply(&pb.HealthCheckPacket{
		SourceHostname: "peer-a", DestinationHostname: "local",
		SequenceNumber: first.SequenceNumber, TimestampNs: time.Now().UnixNano(), Type: pb.PacketType_REPLY,
	})

	if status := s.status(); status.PacketsReceived != 1 {
		t.Fatalf("valid earlier probe was evicted: %+v", status)
	}
}

func TestSessionGoesDownOnTimeout(t *testing.T) {
	conn, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("ListenPacket: %v", err)
	}

	defer func() { _ = conn.Close() }()

	stateChanges := make(chan SessionState, 10)

	s := newSession(sessionConfig{
		peerHostname:  "peer-b",
		overlayIP:     net.ParseIP("127.0.0.1"),
		port:          conn.LocalAddr().(*net.UDPAddr).Port,
		localHostname: "local",
		settings: HealthCheckSettings{
			TransmitInterval: 50 * time.Millisecond,
			ReceiveInterval:  50 * time.Millisecond,
			DetectMultiplier: 2,
		},
		onChange: func(peer string, newState, oldState SessionState) {
			stateChanges <- newState
		},
		conn: conn,
	})

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	// Start the session before bringing it up so callbackLoop is running.
	s.start(ctx)
	defer s.stop()

	// Bring it up by sending DetectMultiplier replies.
	for i := 0; i < 2; i++ {
		pkt := &pb.HealthCheckPacket{
			SourceHostname: "peer-b",
			TimestampNs:    time.Now().UnixNano(),
			Type:           pb.PacketType_REPLY,
		}
		receiveReplyForTest(s, pkt)
	}

	<-stateChanges // consume Up

	// Wait for the timeout: detectMultiplier(2) * max(50ms, 50ms) = 100ms
	// The detect loop checks at half that interval (50ms), so within ~200ms
	// we should see a Down transition.
	select {
	case state := <-stateChanges:
		if state != StateDown {
			t.Errorf("expected StateDown, got %s", state)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for Down state")
	}
}

func TestSessionUpdateSettings(t *testing.T) {
	conn, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("ListenPacket: %v", err)
	}

	defer func() { _ = conn.Close() }()

	s := newSession(sessionConfig{
		peerHostname:  "peer-c",
		overlayIP:     net.ParseIP("127.0.0.1"),
		port:          1234,
		localHostname: "local",
		settings:      DefaultSettings(),
		conn:          conn,
	})

	newSettings := HealthCheckSettings{
		TransmitInterval: 500 * time.Millisecond,
		ReceiveInterval:  500 * time.Millisecond,
		DetectMultiplier: 5,
	}
	s.updateSettings(newSettings)

	s.mu.Lock()
	if s.settings.DetectMultiplier != 5 {
		t.Errorf("expected multiplier 5, got %d", s.settings.DetectMultiplier)
	}
	s.mu.Unlock()
}

func TestSessionSendsProbes(t *testing.T) {
	// Create a "remote" listener to receive probes.
	remote, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("ListenPacket: %v", err)
	}

	defer func() { _ = remote.Close() }()

	sender, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("ListenPacket: %v", err)
	}

	defer func() { _ = sender.Close() }()

	remotePort := remote.LocalAddr().(*net.UDPAddr).Port

	s := newSession(sessionConfig{
		peerHostname:  "peer-d",
		overlayIP:     net.ParseIP("127.0.0.1"),
		port:          remotePort,
		localHostname: "local",
		settings: HealthCheckSettings{
			TransmitInterval: 50 * time.Millisecond,
			ReceiveInterval:  50 * time.Millisecond,
			DetectMultiplier: 3,
		},
		conn: sender,
	})

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	s.start(ctx)
	defer s.stop()

	// Read at least one probe from the remote side.
	if err := remote.SetReadDeadline(time.Now().Add(2 * time.Second)); err != nil {
		t.Fatalf("SetReadDeadline: %v", err)
	}

	buf := make([]byte, maxPacketSize)

	n, _, err := remote.ReadFrom(buf)
	if err != nil {
		t.Fatalf("ReadFrom: %v", err)
	}

	if n == 0 {
		t.Fatal("received empty packet")
	}

	// sendProbe writes the packet to the socket (making it observable to
	// remote.ReadFrom above) before it increments packetsSent, so the
	// counter trails the wire. Poll for it rather than reading once.
	deadline := time.Now().Add(time.Second)
	for s.status().PacketsSent == 0 {
		if time.Now().After(deadline) {
			t.Error("expected at least one packet sent")
			break
		}

		time.Sleep(10 * time.Millisecond)
	}
}

// makeReply creates a reply packet for use in tests.
func makeReply(peer string) *pb.HealthCheckPacket {
	return &pb.HealthCheckPacket{
		SourceHostname: peer,
		TimestampNs:    time.Now().UnixNano(),
		Type:           pb.PacketType_REPLY,
	}
}

func receiveReplyForTest(s *session, pkt *pb.HealthCheckPacket) {
	s.mu.Lock()

	seq := uint64(1)
	for {
		if _, exists := s.pendingProbes[seq]; !exists {
			break
		}

		seq++
	}

	s.pendingProbes[seq] = time.Now()
	s.mu.Unlock()

	pkt.SequenceNumber = seq
	pkt.Type = pb.PacketType_REPLY

	pkt.DestinationHostname = s.localHost
	if pkt.SourceHostname == "" {
		pkt.SourceHostname = s.peerHostname
	}

	s.receiveReply(pkt)
}

// sendNReplies sends n reply packets to the session.
func sendNReplies(s *session, peer string, n int) {
	for i := 0; i < n; i++ {
		receiveReplyForTest(s, makeReply(peer))
	}
}

// waitForSessionState waits up to timeout for the expected state on the channel.
func waitForSessionState(t *testing.T, ch <-chan SessionState, expected SessionState, timeout time.Duration, label string) {
	t.Helper()

	select {
	case state := <-ch:
		if state != expected {
			t.Errorf("%s: expected %s, got %s", label, expected, state)
		}
	case <-time.After(timeout):
		t.Fatalf("%s: timed out waiting for %s", label, expected)
	}
}

func TestStaleCallbackSkipped(t *testing.T) {
	conn, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("ListenPacket: %v", err)
	}

	defer func() { _ = conn.Close() }()

	var (
		mu             sync.Mutex
		callbackStates []SessionState
	)

	s := newSession(sessionConfig{
		peerHostname:  "peer-stale",
		overlayIP:     net.ParseIP("127.0.0.1"),
		port:          conn.LocalAddr().(*net.UDPAddr).Port,
		localHostname: "local",
		settings: HealthCheckSettings{
			TransmitInterval: 10 * time.Millisecond,
			ReceiveInterval:  10 * time.Millisecond,
			DetectMultiplier: 2,
			MaxBackoff:       10 * time.Second,
		},
		onChange: func(peer string, newState, oldState SessionState) {
			mu.Lock()

			callbackStates = append(callbackStates, newState)
			mu.Unlock()
		},
		conn: conn,
	})

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	s.start(ctx)
	defer s.stop()

	// Rapidly alternate: send replies -> Up, wait for timeout -> Down.
	for i := 0; i < 3; i++ {
		required := s.status().RequiredReplies
		sendNReplies(s, "peer-stale", required)
		// Wait for detect loop to notice the timeout and bring the session Down.
		// Timeout = 2 * 10ms = 20ms; detect loop minimum interval = 100ms.
		time.Sleep(300 * time.Millisecond)
	}

	// Allow all pending callbacks to drain.
	time.Sleep(200 * time.Millisecond)

	mu.Lock()
	defer mu.Unlock()

	if len(callbackStates) == 0 {
		t.Fatal("expected at least one callback to be delivered")
	}

	// No callback should fire with a state that doesn't match the session's
	// current state at invocation time. Because the callbackLoop filters stale
	// events, we should never see two consecutive callbacks with the same state.
	for i := 1; i < len(callbackStates); i++ {
		if callbackStates[i] == callbackStates[i-1] {
			t.Errorf("stale callback delivered: consecutive callbacks both %s at indices %d and %d",
				callbackStates[i], i-1, i)
		}
	}

	// Verify we saw both Up and Down transitions.
	seenUp, seenDown := false, false

	for _, s := range callbackStates {
		if s == StateUp {
			seenUp = true
		}

		if s == StateDown {
			seenDown = true
		}
	}

	if !seenUp {
		t.Error("expected at least one Up callback")
	}

	if !seenDown {
		t.Error("expected at least one Down callback")
	}
}

func TestConsecutiveRepliesRequired(t *testing.T) {
	conn, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("ListenPacket: %v", err)
	}

	defer func() { _ = conn.Close() }()

	stateChanges := make(chan SessionState, 10)

	s := newSession(sessionConfig{
		peerHostname:  "peer-consec",
		overlayIP:     net.ParseIP("127.0.0.1"),
		port:          conn.LocalAddr().(*net.UDPAddr).Port,
		localHostname: "local",
		settings: HealthCheckSettings{
			TransmitInterval: 50 * time.Millisecond,
			ReceiveInterval:  50 * time.Millisecond,
			DetectMultiplier: 3,
		},
		onChange: func(peer string, newState, oldState SessionState) {
			stateChanges <- newState
		},
		conn: conn,
	})

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	s.start(ctx)
	defer s.stop()

	// Send 1 reply -- still Down.
	receiveReplyForTest(s, makeReply("peer-consec"))

	status := s.status()
	if status.State != StateDown {
		t.Errorf("expected Down after 1 reply, got %s", status.State)
	}

	if status.ConsecutiveReplies != 1 {
		t.Errorf("expected ConsecutiveReplies=1, got %d", status.ConsecutiveReplies)
	}

	// Send 2nd reply -- still Down.
	receiveReplyForTest(s, makeReply("peer-consec"))

	status = s.status()
	if status.State != StateDown {
		t.Errorf("expected Down after 2 replies, got %s", status.State)
	}

	if status.ConsecutiveReplies != 2 {
		t.Errorf("expected ConsecutiveReplies=2, got %d", status.ConsecutiveReplies)
	}

	// No state change should have occurred yet.
	select {
	case state := <-stateChanges:
		t.Fatalf("unexpected state change to %s before reaching DetectMultiplier", state)
	case <-time.After(50 * time.Millisecond):
	}

	// Send 3rd reply -- should transition to Up.
	receiveReplyForTest(s, makeReply("peer-consec"))

	waitForSessionState(t, stateChanges, StateUp, time.Second, "3rd reply")

	status = s.status()
	if status.ConsecutiveReplies != 3 {
		t.Errorf("expected ConsecutiveReplies=3 after going Up, got %d", status.ConsecutiveReplies)
	}
}

func TestConsecutiveRepliesResetOnTimeout(t *testing.T) {
	conn, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("ListenPacket: %v", err)
	}

	defer func() { _ = conn.Close() }()

	stateChanges := make(chan SessionState, 10)

	s := newSession(sessionConfig{
		peerHostname:  "peer-reset",
		overlayIP:     net.ParseIP("127.0.0.1"),
		port:          conn.LocalAddr().(*net.UDPAddr).Port,
		localHostname: "local",
		settings: HealthCheckSettings{
			TransmitInterval: 50 * time.Millisecond,
			ReceiveInterval:  50 * time.Millisecond,
			DetectMultiplier: 3,
		},
		onChange: func(peer string, newState, oldState SessionState) {
			stateChanges <- newState
		},
		conn: conn,
	})

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	s.start(ctx)
	defer s.stop()

	// Send 2 replies (not enough for Up; need 3).
	sendNReplies(s, "peer-reset", 2)

	status := s.status()
	if status.State != StateDown {
		t.Fatalf("expected Down after 2 replies, got %s", status.State)
	}

	if status.ConsecutiveReplies != 2 {
		t.Errorf("expected ConsecutiveReplies=2, got %d", status.ConsecutiveReplies)
	}

	// No state change.
	select {
	case state := <-stateChanges:
		t.Fatalf("unexpected state change to %s", state)
	case <-time.After(50 * time.Millisecond):
	}

	// Wait for the detect loop to reset consecutive replies.
	// Timeout = 3 * 50ms = 150ms; detect loop fires every 100ms.
	// After ~300ms the counter should be reset.
	time.Sleep(400 * time.Millisecond)

	status = s.status()
	if status.ConsecutiveReplies != 0 {
		t.Errorf("expected ConsecutiveReplies=0 after timeout, got %d", status.ConsecutiveReplies)
	}

	// Now send 3 more replies and verify it takes all 3 to go Up.
	sendNReplies(s, "peer-reset", 2)

	select {
	case state := <-stateChanges:
		t.Fatalf("unexpected state change to %s after only 2 new replies", state)
	case <-time.After(50 * time.Millisecond):
	}

	receiveReplyForTest(s, makeReply("peer-reset"))
	waitForSessionState(t, stateChanges, StateUp, time.Second, "3rd new reply")
}

func TestFlapBackoffScaling(t *testing.T) {
	conn, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("ListenPacket: %v", err)
	}

	defer func() { _ = conn.Close() }()

	stateChanges := make(chan SessionState, 20)

	s := newSession(sessionConfig{
		peerHostname:  "peer-flapscale",
		overlayIP:     net.ParseIP("127.0.0.1"),
		port:          conn.LocalAddr().(*net.UDPAddr).Port,
		localHostname: "local",
		settings: HealthCheckSettings{
			TransmitInterval: 100 * time.Millisecond,
			ReceiveInterval:  100 * time.Millisecond,
			DetectMultiplier: 2,
			MaxBackoff:       10 * time.Second,
		},
		onChange: func(peer string, newState, oldState SessionState) {
			stateChanges <- newState
		},
		conn: conn,
	})

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	s.start(ctx)
	defer s.stop()

	prevRequired := s.status().RequiredReplies

	for cycle := 0; cycle < 4; cycle++ {
		// Send enough replies to go Up.
		required := s.status().RequiredReplies
		sendNReplies(s, "peer-flapscale", required)
		waitForSessionState(t, stateChanges, StateUp, 2*time.Second, "flap cycle Up")

		// Wait for timeout -> Down.
		waitForSessionState(t, stateChanges, StateDown, 2*time.Second, "flap cycle Down")

		newRequired := s.status().RequiredReplies
		if cycle > 0 && newRequired <= prevRequired {
			t.Errorf("cycle %d: RequiredReplies did not increase: %d <= %d", cycle, newRequired, prevRequired)
		}

		prevRequired = newRequired
	}

	// Verify the cap: MaxBackoff / TransmitInterval = 10s / 100ms = 100.
	// Inject many flap timestamps to force requiredUpCount to the cap.
	s.mu.Lock()

	now := time.Now()
	for i := 0; i < 200; i++ {
		s.flapTimestamps = append(s.flapTimestamps, now)
	}
	s.mu.Unlock()

	status := s.status()

	expectedCap := int(10 * time.Second / (100 * time.Millisecond)) // 100
	if status.RequiredReplies != expectedCap {
		t.Errorf("expected RequiredReplies capped at %d, got %d", expectedCap, status.RequiredReplies)
	}
}

func TestFlapWindowExpiry(t *testing.T) {
	conn, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("ListenPacket: %v", err)
	}

	defer func() { _ = conn.Close() }()

	stateChanges := make(chan SessionState, 20)

	s := newSession(sessionConfig{
		peerHostname:  "peer-flapexpiry",
		overlayIP:     net.ParseIP("127.0.0.1"),
		port:          conn.LocalAddr().(*net.UDPAddr).Port,
		localHostname: "local",
		settings: HealthCheckSettings{
			TransmitInterval: 50 * time.Millisecond,
			ReceiveInterval:  50 * time.Millisecond,
			DetectMultiplier: 2,
			MaxBackoff:       10 * time.Second,
		},
		onChange: func(peer string, newState, oldState SessionState) {
			stateChanges <- newState
		},
		conn: conn,
	})

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	s.start(ctx)
	defer s.stop()

	// Cause a couple of flaps.
	for i := 0; i < 2; i++ {
		required := s.status().RequiredReplies
		sendNReplies(s, "peer-flapexpiry", required)
		waitForSessionState(t, stateChanges, StateUp, 2*time.Second, "flapexpiry Up")
		waitForSessionState(t, stateChanges, StateDown, 2*time.Second, "flapexpiry Down")
	}

	status := s.status()
	if status.FlapCount == 0 {
		t.Fatal("expected FlapCount > 0 after flapping")
	}

	initialFlaps := status.FlapCount

	// Manually set all flap timestamps to be older than the 5-minute window.
	s.mu.Lock()

	old := time.Now().Add(-6 * time.Minute)
	for i := range s.flapTimestamps {
		s.flapTimestamps[i] = old
	}
	s.mu.Unlock()

	// Trigger another state change to invoke trimFlapTimestamps.
	// After trimming, only the new flap entry should remain.
	required := s.status().RequiredReplies
	sendNReplies(s, "peer-flapexpiry", required)
	waitForSessionState(t, stateChanges, StateUp, 2*time.Second, "flapexpiry post-trim Up")

	status = s.status()
	if status.FlapCount >= initialFlaps {
		t.Errorf("expected FlapCount to decrease after window expiry: was %d, now %d",
			initialFlaps, status.FlapCount)
	}
	// Should be exactly 1 (the new Up transition we just triggered).
	if status.FlapCount != 1 {
		t.Errorf("expected FlapCount=1 after trim, got %d", status.FlapCount)
	}
}

func TestDownTransitionNotAffectedByFlaps(t *testing.T) {
	conn, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("ListenPacket: %v", err)
	}

	defer func() { _ = conn.Close() }()

	stateChanges := make(chan SessionState, 20)

	s := newSession(sessionConfig{
		peerHostname:  "peer-downflap",
		overlayIP:     net.ParseIP("127.0.0.1"),
		port:          conn.LocalAddr().(*net.UDPAddr).Port,
		localHostname: "local",
		settings: HealthCheckSettings{
			TransmitInterval: 50 * time.Millisecond,
			ReceiveInterval:  50 * time.Millisecond,
			DetectMultiplier: 2,
			MaxBackoff:       10 * time.Second,
		},
		onChange: func(peer string, newState, oldState SessionState) {
			stateChanges <- newState
		},
		conn: conn,
	})

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	s.start(ctx)
	defer s.stop()

	// Inject many flap timestamps so requiredUpCount is high.
	s.mu.Lock()

	now := time.Now()
	for i := 0; i < 50; i++ {
		s.flapTimestamps = append(s.flapTimestamps, now)
	}
	s.mu.Unlock()

	status := s.status()
	if status.RequiredReplies <= 2 {
		t.Fatalf("expected high RequiredReplies, got %d", status.RequiredReplies)
	}

	// Send enough replies to go Up.
	required := status.RequiredReplies
	sendNReplies(s, "peer-downflap", required)
	waitForSessionState(t, stateChanges, StateUp, 2*time.Second, "downflap Up")

	// Verify Down happens within the normal detect timeout, not delayed by flaps.
	// Timeout = DetectMultiplier(2) * max(50ms, 50ms) = 100ms.
	// DetectLoop checks every max(50ms, 100ms) = 100ms.
	// Expect Down within ~200-300ms.
	start := time.Now()

	select {
	case state := <-stateChanges:
		elapsed := time.Since(start)

		if state != StateDown {
			t.Errorf("expected StateDown, got %s", state)
		}

		if elapsed > 500*time.Millisecond {
			t.Errorf("Down transition took %v; expected within normal detect timeout (~200ms)", elapsed)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for Down transition")
	}
}
