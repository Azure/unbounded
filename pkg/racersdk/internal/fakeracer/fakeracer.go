// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package fakeracer implements a sequential, noncaching Racer test daemon.
// It fetches whole pages from an origin and is not a compatibility oracle for
// the real Racer runtime. Socket ownership belongs to the caller.
package fakeracer

import (
	"bufio"
	"bytes"
	"context"
	"encoding/hex"
	"errors"
	"io"
	"net/http"
	"strconv"
	"strings"

	"github.com/Azure/unbounded/pkg/racersdk/internal/wire"
)

// NewHandler serves client-socket HEAD, GET, and the prefetch API
// through transport, which must reach an origin at http://racer. Client and
// origin requests share one object path, so the caller must expose this handler
// only on the client socket. The caller owns transport and server lifetime,
// including canceling request contexts to close hijacked GET sockets.
// Prefetch tickets use a default [Prefetches] in which every ref succeeds.
func NewHandler(transport http.RoundTripper) http.Handler {
	return NewHandlerWithPrefetch(transport, NewPrefetches(PrefetchConfig{}))
}

// NewHandlerWithPrefetch serves prefetch requests from prefetches.
func NewHandlerWithPrefetch(transport http.RoundTripper, prefetches *Prefetches) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == wire.PrefetchPath || strings.HasPrefix(r.URL.Path, wire.PrefetchPath+"/") {
			prefetches.ServeHTTP(w, r)
			return
		}

		if r.Method == http.MethodGet {
			serveGet(w, r, transport)
			return
		}

		serveHead(w, r, transport)
	})
}

func serveGet(w http.ResponseWriter, r *http.Request, transport http.RoundTripper) {
	s, err := wire.ParseGetRequest(r)
	if err != nil {
		writeError(w, 400)
		return
	}

	// Write the head and body directly. Hijack before origin work so
	// disconnects cancel even a pending origin callback.
	conn, rw, err := http.NewResponseController(w).Hijack()
	if err != nil {
		return
	}
	defer closeBody(conn)

	ctx, cancel := context.WithCancel(r.Context())
	defer cancel()

	unhook := context.AfterFunc(ctx, func() { closeBody(conn) })
	defer unhook()

	// The client sends nothing after its head, so EOF on the socket means it
	// went away. Cancel origin work then, like the real disconnect watch.
	hungUp := make(chan struct{})

	go func() {
		defer close(hungUp)

		_, _ = io.Copy(io.Discard, rw.Reader) //nolint:errcheck // Any end of input is a hangup.

		cancel()
	}()

	defer func() { closeBody(conn); <-hungUp }()

	servePages(ctx, rw.Writer, transport, s)
}

// servePages selects a snapshot and the first page before committing success.
func servePages(ctx context.Context, w *bufio.Writer, transport http.RoundTripper, s wire.GetRequest) {
	page := s.Request
	if page.Pin == "" && s.First == 0 {
		page.Operation, page.Range = wire.OperationBootstrap, wire.Range{Present: true, Last: wire.PageSize - 1}
	}

	res, response, err := fetchPage(ctx, transport, page, nil)

	defer func() {
		if res != nil {
			closeBody(res.Body)
		}
	}()

	if err != nil {
		writeOriginError(w, res, err)
		return
	}

	snapshot := response.Metadata

	end := min(s.End, snapshot.Size)
	if s.Ranged && s.First >= snapshot.Size {
		h := http.Header{"Content-Length": {"0"}, "Content-Range": {"bytes */" + strconv.FormatUint(uint64(snapshot.Size), 10)}}
		if writeHead(w, http.StatusRequestedRangeNotSatisfiable, h) != nil {
			return
		}

		return
	}

	pages := wire.PageCount(s.First, end)
	// Like the real listener, acquire the first selected slice before committing
	// success headers. In particular, a first-page 401 must remain a 401.
	if pages != 0 && page.Operation != wire.OperationBootstrap {
		closeBody(res.Body)

		page = pinnedPage(page, snapshot, s.First)

		res, response, err = fetchPage(ctx, transport, page, &snapshot)
		if err != nil {
			writeOriginError(w, res, err)
			return
		}
	}

	h, err := wire.GetHeaders(snapshot, s.First, end, s.Ranged)
	if err != nil {
		writeOriginError(w, nil, err)
		return
	}

	status := http.StatusOK
	if s.Ranged {
		status = http.StatusPartialContent
	}

	if writeHead(w, status, h) != nil {
		return
	}

	// streamPages owns all page bodies, including the selected first page.
	body := res.Body
	res = nil

	streamPages(ctx, w, transport, s, response, body, end)
}

func pinnedPage(request wire.Request, snapshot wire.Metadata, first uint64) wire.Request {
	first = first / wire.PageSize * wire.PageSize
	request.Operation, request.Pin = wire.OperationPinned, snapshot.ETag
	request.Range = wire.Range{Present: true, First: first, Last: wire.NominalPageEnd(first)}

	return request
}

func streamPages(ctx context.Context, w *bufio.Writer, transport http.RoundTripper, s wire.GetRequest, response wire.Response, body io.ReadCloser, end uint64) {
	defer func() { closeBody(body) }()

	snapshot := response.Metadata
	buffer := make([]byte, 256*1024)

	for first := s.First; first < end; {
		number := first / wire.PageSize
		pageEnd := min(wire.NominalPageEnd(number*wire.PageSize)+1, end)

		n := uint32(pageEnd - first)

		if first != s.First {
			res, next, err := fetchPage(ctx, transport, pinnedPage(s.Request, snapshot, first), &snapshot)
			if res != nil {
				body = res.Body
			}

			if err != nil {
				return
			}

			response = next
		}

		err := copySlice(w, body, first-response.First, n, buffer)

		closeBody(body)
		body = nil

		if err != nil || w.Flush() != nil {
			return
		}

		first = pageEnd
	}
}

// copySlice skips the page prefix, copies the selected bytes, and drains the rest
// so origin body errors still abort the GET and connections can be reused.
func copySlice(w io.Writer, body io.Reader, skip uint64, length uint32, buffer []byte) error {
	if _, err := io.CopyN(io.Discard, body, int64(skip)); err != nil {
		return err
	}

	copied, err := io.CopyBuffer(w, io.LimitReader(body, int64(length)), buffer)
	if err != nil {
		return err
	}

	if copied != int64(length) {
		return io.ErrUnexpectedEOF
	}

	_, err = io.CopyBuffer(io.Discard, body, buffer)

	return err
}

func writeHead(w *bufio.Writer, status int, headers http.Header) error {
	if err := wire.WriteGetHead(w, status, headers); err != nil {
		return err
	}

	return w.Flush()
}

func writeOriginError(w *bufio.Writer, res *http.Response, err error) {
	status, headers := http.StatusBadGateway, http.Header{"Content-Length": {"0"}}

	var typed *wire.Error
	if res != nil && errors.As(err, &typed) && typed.Status != 0 {
		status, headers = res.StatusCode, res.Header.Clone()
	}

	if writeHead(w, status, headers) != nil {
		return
	}
}

// fetchPage uses the wire validators as well as the actual origin server. The
// response head is reconstructed from net/http only on this private fake hop;
// Client still validates raw bytes on its ordinary direct streaming path.
func fetchPage(ctx context.Context, transport http.RoundTripper, request wire.Request, snapshot *wire.Metadata) (*http.Response, wire.Response, error) {
	if err := wire.ValidateRequest(request); err != nil {
		return nil, wire.Response{}, err
	}

	method := http.MethodGet
	if request.Operation == wire.OperationHead {
		method = http.MethodHead
	}

	req, err := http.NewRequestWithContext(ctx, method, "http://racer"+wire.ObjectPrefix+hex.EncodeToString(request.Key[:]), nil)
	if err != nil {
		return nil, wire.Response{}, err
	}

	req.Header = wire.RequestHeaders(request)
	req.Header["User-Agent"] = nil

	res, err := transport.RoundTrip(req)
	if err != nil {
		return nil, wire.Response{}, err
	}

	var raw bytes.Buffer
	raw.WriteString("HTTP/1.1 " + res.Status + "\r\n")

	if err := res.Header.Write(&raw); err != nil {
		closeBody(res.Body)
		return nil, wire.Response{}, err
	}

	raw.WriteString("\r\n")
	response, err := wire.ParseResponseHead(raw.Bytes(), request, snapshot)

	return res, response, err
}

func serveHead(w http.ResponseWriter, r *http.Request, transport http.RoundTripper) {
	descriptor, err := wire.ParseClientHead(r)
	if err != nil {
		writeError(w, 400)
		return
	}

	res, _, err := fetchPage(r.Context(), transport, descriptor, nil)
	if res != nil {
		defer closeBody(res.Body)
	}

	var typed *wire.Error
	if err != nil && (res == nil || !errors.As(err, &typed) || typed.Status == 0) {
		writeError(w, 502)
		return
	}

	for name, values := range res.Header {
		w.Header()[name] = values
	}

	w.WriteHeader(res.StatusCode)
}

func closeBody(body io.Closer) {
	if body != nil {
		if err := body.Close(); err != nil {
			return
		}
	}
}

func writeError(w http.ResponseWriter, status int) {
	w.Header().Set("Content-Length", "0")
	w.WriteHeader(status)
}
