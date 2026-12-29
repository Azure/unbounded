// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package racersdk

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"sync"
	"sync/atomic"
	"time"

	"golang.org/x/sys/unix"

	"github.com/Azure/unbounded/pkg/racersdk/internal/wire"
)

// copyBufferSize bounds each batch moved by WriteTo and the scratch buffer it
// uses when the destination cannot splice.
const copyBufferSize = 256 * 1024

var copyBuffers = sync.Pool{New: func() any { return new([copyBufferSize]byte) }}

// Object is an in-progress read returned by [Client.Get]. Consume it with
// either [Object.Read] or [Object.WriteTo] and always call [Object.Close].
//
// Read copies data into your buffer, so you can inspect, hash, or transform
// it. WriteTo hands data straight to a destination and, when the destination
// is backed by a file descriptor, never copies it into process memory. Prefer
// WriteTo whenever you only forward bytes; see the package documentation for
// details.
//
// Racer sends exactly the selected range with its length up front, so a
// transfer cut short ends in an error wrapping [io.ErrUnexpectedEOF], never a
// silent truncation.
//
// One goroutine at a time may call Read or WriteTo. Metadata and Close may be
// called concurrently with them.
type Object struct {
	ctx      context.Context
	cancel   func()      // ends ctx
	stop     func() bool // disarms the close-on-cancel callback
	admitted func()      // returns the admission slot
	conn     *clientConn
	timeout  time.Duration
	metadata Metadata

	mu   sync.Mutex
	err  error // terminal: io.EOF after success
	busy bool
	done bool

	// Body bytes not yet read; owned by the goroutine that is reading (busy).
	remaining int64

	// Bytes handed to the caller so far, readable from any goroutine.
	progress atomic.Int64
}

// Metadata describes the version being read. Size is the whole object, not
// the selected range.
func (o *Object) Metadata() Metadata { return o.metadata }

// Read copies the next bytes of the object into p. It returns [io.EOF] once
// the whole selected range has been read.
//
// Every byte is copied from the kernel into p. Reads smaller than 4 KiB are
// staged through an internal buffer and copied twice; use buffers of 32 KiB
// or more for throughput.
func (o *Object) Read(p []byte) (int, error) {
	if err := o.begin(); err != nil {
		return 0, err
	}

	if len(p) == 0 {
		return 0, o.finish("read", nil)
	}

	n, err := o.read(p)
	o.progress.Add(int64(n))

	return n, o.finish("read", err)
}

// WriteTo writes the rest of the object to w and returns the number of bytes
// written. [io.Copy] calls it automatically. A nil error means the whole
// selected range was written and Racer confirmed it complete. A failure from
// w.Write, including a short write or a write timeout, matches [ErrDestination]
// and wraps w's error. A timeout from w.ReadFrom cannot be attributed to either
// endpoint: it wraps [os.ErrDeadlineExceeded] and matches neither
// [ErrDestination] nor [ErrUnavailable].
//
// If w implements [io.ReaderFrom] and is backed by a file descriptor, such as
// a [*net.TCPConn], an [*os.File], or an HTTP/1 [http.ResponseWriter], data moves
// from Racer's socket to w inside the kernel with splice(2), with no copy into
// process memory. Other writers receive data through a reused 256 KiB buffer.
//
// When w supports SetWriteDeadline, directly or through an HTTP response
// controller, WriteTo takes over w's write deadline for the whole call. It
// replaces any deadline already set on w, including one derived from
// [http.Server.WriteTimeout], with a fixed timeout for each write, and moves
// it to the present to interrupt a blocked write if the Get context ends.
// Before returning, it clears the deadline, so w has no write deadline
// afterward. To keep an overall write budget, bound the Get context and set
// the deadline again after WriteTo returns. WriteTo never closes w. Set HTTP
// response headers, including Content-Length, before calling WriteTo.
// Without supported write deadlines, neither context cancellation nor
// [Object.Close] can interrupt an already-blocked write to w; that write must
// return on its own.
func (o *Object) WriteTo(w io.Writer) (int64, error) {
	if err := o.begin(); err != nil {
		if err == io.EOF {
			return 0, nil
		}

		return 0, err
	}

	if w == nil {
		return 0, o.finish("write", invalid("write", errors.New("nil writer")))
	}

	n, err := o.writeTo(w)
	switch err {
	case nil:
		err = io.EOF
	case io.EOF:
		// Only a nil result means success; a writer's EOF is an I/O failure.
		err = failure(wire.ErrorIO, "write", err)
	}

	if err = o.finish("write", err); err == io.EOF {
		err = nil
	}

	return n, err
}

// Progress returns how many bytes of the object Read and WriteTo have handed
// to the caller so far. It is safe to call from any goroutine, including while
// WriteTo runs, so callers can report progress on long reads.
func (o *Object) Progress() int64 {
	return o.progress.Load()
}

// Close stops the read and closes its Racer connection. It is safe to call more
// than once and concurrently with Read or WriteTo. Close does not wait for
// those calls to return and always returns nil. An interrupted Read or WriteTo
// returns an error wrapping [net.ErrClosed].
//
// If WriteTo is already blocked in a destination write without supported write
// deadlines, that write must return on its own before WriteTo can return.
func (o *Object) Close() error {
	o.mu.Lock()
	defer o.mu.Unlock()

	if o.err == nil {
		o.err = closedError("read")
	}

	if o.busy {
		// Interrupt the reader; it releases resources when it returns.
		o.cancel()
		closeQuietly(o.conn)

		return nil
	}

	o.cleanupLocked()

	return nil
}

func (o *Object) begin() error {
	o.mu.Lock()
	defer o.mu.Unlock()

	if o.err != nil {
		return o.err
	}

	if o.busy {
		return invalid("read", errors.New("concurrent Read or WriteTo"))
	}

	o.busy = true

	return nil
}

// finish ends a Read or WriteTo call. A non-nil err ends the object.
func (o *Object) finish(op string, err error) error {
	o.mu.Lock()
	defer o.mu.Unlock()

	o.busy = false

	if err == nil && o.err == nil {
		return nil
	}

	if o.err == nil {
		switch {
		case err == io.EOF:
			o.err = io.EOF
		case o.ctx.Err() != nil:
			o.err = contextError(op, o.ctx)
		default:
			o.err = ioFailure(op, err)
		}
	}

	o.cleanupLocked()

	return o.err
}

func (o *Object) cleanupLocked() {
	if o.done {
		return
	}

	o.done = true
	o.stop()
	closeQuietly(o.conn)
	o.cancel()
	o.admitted()
}

func (o *Object) read(p []byte) (int, error) {
	if err := o.advance(); err != nil {
		return 0, err
	}

	n := int(min(int64(len(p)), o.remaining))

	if err := o.conn.SetReadDeadline(time.Now().Add(o.timeout)); err != nil {
		return 0, err
	}

	n, err := o.conn.r.Read(p[:n])
	o.remaining -= int64(n)

	// Clearing the deadline must not discard bytes already received.
	_ = o.conn.SetReadDeadline(time.Time{}) //nolint:errcheck // See above.

	if err != nil {
		return n, truncation(err)
	}

	if n == 0 {
		return 0, io.ErrNoProgress
	}

	if o.remaining == 0 {
		// Return the last bytes with io.EOF so the connection is released now.
		return n, io.EOF
	}

	return n, nil
}

func (o *Object) writeTo(w io.Writer) (int64, error) {
	dst := newDestination(o.ctx, w, o.timeout)
	stop := dst.interruptOnCancel()

	defer stop()

	var (
		written int64
		buffer  *[copyBufferSize]byte
	)

	defer func() {
		if buffer != nil {
			copyBuffers.Put(buffer)
		}
	}()

	for {
		err := o.advance()
		if err == io.EOF {
			// Disarm the interrupt before cleanup ends ctx: an expired HTTP/2
			// write deadline resets the stream even if it is cleared later.
			stop()

			if err := o.ctx.Err(); err != nil {
				return written, err
			}

			return written, nil
		}

		if err != nil {
			return written, err
		}

		raw, unix := o.conn.Conn.(*net.UnixConn)
		if o.conn.r.Buffered() == 0 && unix && dst.rf != nil {
			n, err := o.splice(dst, raw)
			written += n
			o.progress.Add(n)

			if err != nil {
				return written, err
			}

			continue
		}

		if buffer == nil {
			buffer = copyBuffers.Get().(*[copyBufferSize]byte) //nolint:errcheck,forcetypeassert // Pool only holds this type.
		}

		n, err := o.copy(dst, buffer[:])
		written += n
		o.progress.Add(n)

		if err != nil {
			return written, err
		}
	}
}

// splice moves one batch from the socket to dst inside the kernel when
// possible. The read side must have no buffered bytes.
func (o *Object) splice(dst *destination, raw *net.UnixConn) (int64, error) {
	batch := min(o.remaining, copyBufferSize)

	if err := o.conn.SetReadDeadline(time.Now().Add(o.timeout)); err != nil {
		return 0, err
	}

	if err := dst.arm(); err != nil {
		return 0, destinationFailure(err)
	}

	limited := &io.LimitedReader{R: raw, N: batch}

	n, err := dst.rf.ReadFrom(limited)
	if err != nil {
		err = spliceFailure(raw, err)
	}

	if clearErr := dst.disarm(); err == nil {
		err = destinationFailure(clearErr)
	}

	_ = o.conn.SetReadDeadline(time.Time{}) //nolint:errcheck // Preserve bytes received before a peer close.

	o.remaining -= batch - limited.N

	if n < 0 || n > batch {
		n = 0

		if err == nil {
			err = destinationFailure(io.ErrShortWrite)
		}
	}

	if err == nil && limited.N != 0 {
		if sourceOpen(raw) {
			// The destination stopped reading while Racer still had bytes
			// to send, the splice equivalent of a short write.
			err = destinationFailure(io.ErrShortWrite)
		} else {
			// The destination took everything the socket delivered before
			// EOF.
			err = io.ErrUnexpectedEOF
		}
	}

	if err == nil && n != batch {
		err = destinationFailure(io.ErrShortWrite)
	}

	return n, err
}

// spliceFailure attributes an error from a destination's ReadFrom. Splice
// reports source and destination failures alike, so the Racer connection is
// checked: a broken pipe can only come from writing, and an error while the
// connection is still open came from the destination. A closed or failed
// connection means Racer cut the transfer short. A timeout stays ambiguous:
// source bytes may arrive after a read timeout but before we check the socket.
func spliceFailure(raw *net.UnixConn, err error) error {
	switch {
	case errors.Is(err, unix.EPIPE):
		return destinationFailure(err)
	case errors.Is(err, os.ErrDeadlineExceeded):
		return failure(wire.ErrorDeadline, "write", err)
	case sourceOpen(raw):
		return destinationFailure(err)
	default:
		return fmt.Errorf("%w: %w", io.ErrUnexpectedEOF, err)
	}
}

// sourceOpen reports whether the Racer connection is still open, without
// consuming any data from it.
func sourceOpen(raw *net.UnixConn) bool {
	n, err := peekSource(raw)

	switch {
	case err == unix.EAGAIN:
		return true
	case err != nil:
		return false
	default:
		// Zero bytes is an orderly close; anything more is unread data.
		return n > 0
	}
}

// peekSource checks for unread bytes without consuming data or waiting.
func peekSource(raw *net.UnixConn) (int, error) {
	rc, err := raw.SyscallConn()
	if err != nil {
		return 0, err
	}

	var (
		n       int
		peekErr error
	)

	// Control ignores the read deadline, which may have expired even when
	// splice returned a non-timeout error.
	// MSG_DONTWAIT keeps the receive nonblocking.
	if err := rc.Control(func(fd uintptr) {
		var b [1]byte

		for {
			n, _, peekErr = unix.Recvfrom(int(fd), b[:], unix.MSG_PEEK|unix.MSG_DONTWAIT)
			if peekErr != unix.EINTR {
				return
			}
		}
	}); err != nil {
		return 0, err
	}

	return n, peekErr
}

// copy moves one batch through buffer. It reads once rather than filling the
// buffer, so partially received pages flow to dst promptly.
func (o *Object) copy(dst *destination, buffer []byte) (int64, error) {
	batch := min(o.remaining, int64(len(buffer)))
	if buffered := o.conn.r.Buffered(); buffered > 0 {
		batch = min(batch, int64(buffered))
	}

	if err := o.conn.SetReadDeadline(time.Now().Add(o.timeout)); err != nil {
		return 0, err
	}

	n, readErr := o.conn.r.Read(buffer[:batch])
	o.remaining -= int64(n)

	_ = o.conn.SetReadDeadline(time.Time{}) //nolint:errcheck // Preserve bytes received before a peer close.

	written, err := dst.write(buffer[:n])
	if err != nil {
		return written, err
	}

	if readErr != nil {
		return written, truncation(readErr)
	}

	if n == 0 {
		return 0, io.ErrNoProgress
	}

	return written, nil
}

// advance returns io.EOF once every body byte has been delivered. Racer
// closes the connection after the body, so the connection is closed here too.
func (o *Object) advance() error {
	if o.remaining == 0 {
		closeQuietly(o.conn)

		return io.EOF
	}

	return nil
}

// truncation reports a peer close or reset during a transfer as an unexpected
// EOF, keeping a reset as the underlying cause.
func truncation(err error) error {
	switch {
	case err == nil:
		return nil
	case err == io.EOF:
		return io.ErrUnexpectedEOF
	case staleConnectionError(err):
		return fmt.Errorf("%w: %w", io.ErrUnexpectedEOF, err)
	default:
		return err
	}
}

// destination bounds writes and interrupts them when the writer supports deadlines.
type destination struct {
	ctx              context.Context
	w                io.Writer
	rf               io.ReaderFrom
	setWriteDeadline func(time.Time) error
	timeout          time.Duration
	mu               sync.Mutex
}

func newDestination(ctx context.Context, w io.Writer, timeout time.Duration) *destination {
	d := &destination{ctx: ctx, w: w, timeout: timeout}
	if rf, ok := w.(io.ReaderFrom); ok {
		d.rf = rf
	}

	if rw, ok := w.(http.ResponseWriter); ok {
		d.setWriteDeadline = http.NewResponseController(rw).SetWriteDeadline
	} else if dw, ok := w.(interface{ SetWriteDeadline(time.Time) error }); ok {
		d.setWriteDeadline = dw.SetWriteDeadline
	}

	return d
}

// interruptOnCancel returns an idempotent stop-and-join function.
func (d *destination) interruptOnCancel() func() {
	if d.setWriteDeadline == nil {
		return func() {}
	}

	done := make(chan struct{})
	stop := context.AfterFunc(d.ctx, func() {
		defer close(done)

		d.mu.Lock()
		defer d.mu.Unlock()

		_ = d.setWriteDeadline(time.Now()) //nolint:errcheck // Unsupported writers cannot be interrupted.
	})

	return sync.OnceFunc(func() {
		if !stop() {
			<-done
		}

		// The write has ended. Join the interrupt before clearing its deadline.
		_ = d.setWriteDeadline(time.Time{}) //nolint:errcheck // Best effort cleanup of caller-owned writers.
	})
}

func (d *destination) deadline(t time.Time) error {
	if d.setWriteDeadline == nil {
		return nil
	}

	d.mu.Lock()
	defer d.mu.Unlock()

	// Never overwrite the immediate deadline set by a cancellation.
	if err := d.ctx.Err(); err != nil {
		return err
	}

	if err := d.setWriteDeadline(t); err != nil && !errors.Is(err, http.ErrNotSupported) && !errors.Is(err, os.ErrNoDeadline) {
		return err
	}

	return nil
}

func (d *destination) arm() error { return d.deadline(time.Now().Add(d.timeout)) }

func (d *destination) disarm() error { return d.deadline(time.Time{}) }

func (d *destination) write(p []byte) (int64, error) {
	if len(p) == 0 {
		return 0, nil
	}

	if err := d.arm(); err != nil {
		return 0, destinationFailure(err)
	}

	n, err := d.w.Write(p)
	if clearErr := d.disarm(); err == nil {
		err = clearErr
	}

	if n < 0 || n > len(p) {
		n = 0

		if err == nil {
			err = io.ErrShortWrite
		}
	}

	if err == nil && n != len(p) {
		err = io.ErrShortWrite
	}

	return int64(n), destinationFailure(err)
}
