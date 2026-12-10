package cli

import (
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"sync"
	"time"

	mwanv1 "goodkind.io/opnsensectl/gen/opnsense/v1"

	"github.com/hashicorp/yamux"
	"google.golang.org/grpc"
	"google.golang.org/grpc/credentials/insecure"
)

const (
	hostCopyErrBufSize   = 2
	yamuxMaxStreamWindow = 16 * 1024 * 1024
)

// RunHostBridge maintains one yamux session at a time and forwards every
// accepted connection on listener onto a yamux stream over upstreamPath.
//
// When the upstream session closes, the next accepted local connection
// triggers a reconnect after backoff.
//
// Example:
//
//	err := RunHostBridge(ctx, logger, listener, upstream, backoff, hbInterval, hbTimeout)
//	if err != nil {
//		return err
//	}
func RunHostBridge(
	ctx context.Context,
	logger *slog.Logger,
	listener net.Listener,
	upstreamPath string,
	backoff time.Duration,
	heartbeatInterval time.Duration,
	heartbeatTimeout time.Duration,
) error {
	state := &hostSessionState{
		mu:                sync.Mutex{},
		session:           nil,
		upstreamPath:      upstreamPath,
		logger:            logger,
		backoff:           backoff,
		heartbeatInterval: heartbeatInterval,
		heartbeatTimeout:  heartbeatTimeout,
	}
	defer state.closeSession(ctx)

	for {
		conn, err := listener.Accept()
		if err != nil {
			if ctx.Err() != nil {
				return nil
			}

			if errors.Is(err, net.ErrClosed) {
				return nil
			}

			wrapped := fmt.Errorf("accept: %w", err)
			logger.ErrorContext(ctx, "opnsense host: accept failed", "err", wrapped)

			return wrapped
		}

		go func() {
			defer func() {
				if recovered := recover(); recovered != nil {
					logger.ErrorContext(
						ctx,
						"opnsense host: client handler panic",
						"panic",
						recovered,
						"err",
						fmt.Errorf("%w: %v", errRecoveredPanic, recovered),
					)
				}
			}()

			state.handleClient(ctx, conn)
		}()
	}
}

type hostSessionState struct {
	mu                sync.Mutex
	session           *yamux.Session
	upstreamPath      string
	logger            *slog.Logger
	backoff           time.Duration
	heartbeatInterval time.Duration
	heartbeatTimeout  time.Duration
}

func (state *hostSessionState) openStream(ctx context.Context) (net.Conn, error) {
	state.mu.Lock()
	defer state.mu.Unlock()

	for attempt := 0; ; attempt++ {
		if err := ctx.Err(); err != nil {
			state.logger.WarnContext(ctx, "opnsense host: open stream canceled", "err", err)

			return nil, fmt.Errorf("openStream: %w", err)
		}

		if state.session == nil || state.session.IsClosed() {
			if err := state.dialLocked(ctx); err != nil {
				state.logger.WarnContext(
					ctx,
					"opnsense host: upstream dial failed",
					"err",
					err,
					"attempt",
					attempt,
				)
				if !sleepContext(ctx, state.backoff) {
					state.logger.WarnContext(
						ctx,
						"opnsense host: open stream backoff canceled",
						"err",
						ctx.Err(),
					)

					return nil, fmt.Errorf("openStream backoff: %w", ctx.Err())
				}

				continue
			}
		}

		stream, err := state.session.OpenStream()
		if err == nil {
			return stream, nil
		}

		state.logger.WarnContext(ctx, "opnsense host: open stream failed; reconnecting", "err", err)
		_ = state.session.Close()
		state.session = nil
	}
}

func (state *hostSessionState) dialLocked(ctx context.Context) error {
	var dialer net.Dialer
	conn, err := dialer.DialContext(ctx, "unix", state.upstreamPath)
	if err != nil {
		wrapped := fmt.Errorf("dial upstream %s: %w", state.upstreamPath, err)
		state.logger.WarnContext(ctx, "opnsense host: dial upstream failed", "err", wrapped)

		return wrapped
	}

	cfg := yamux.DefaultConfig()
	cfg.EnableKeepAlive = false
	cfg.LogOutput = io.Discard
	cfg.MaxStreamWindowSize = yamuxMaxStreamWindow
	session, err := yamux.Client(conn, cfg)
	if err != nil {
		_ = conn.Close()
		wrapped := fmt.Errorf("yamux client: %w", err)
		state.logger.WarnContext(ctx, "opnsense host: yamux client failed", "err", wrapped)

		return wrapped
	}

	state.session = session
	state.logger.InfoContext(ctx, "opnsense host: upstream session established")

	go func() {
		defer func() {
			if recovered := recover(); recovered != nil {
				state.logger.ErrorContext(
					ctx,
					"opnsense host: heartbeat goroutine panic",
					"panic",
					recovered,
					"err",
					fmt.Errorf("%w: %v", errRecoveredPanic, recovered),
				)
			}
		}()

		state.runHeartbeat(ctx, session)
	}()

	return nil
}

func (state *hostSessionState) runHeartbeat(ctx context.Context, watched *yamux.Session) {
	if state.heartbeatInterval <= 0 {
		return
	}

	dialer := func(_ context.Context, _ string) (net.Conn, error) {
		stream, err := watched.OpenStream()
		if err != nil {
			state.logger.WarnContext(ctx, "opnsense host: heartbeat open stream failed", "err", err)

			return nil, fmt.Errorf("heartbeat open stream: %w", err)
		}

		return stream, nil
	}
	conn, err := grpc.NewClient(
		"passthrough:///mwan-opnsense-heartbeat",
		grpc.WithTransportCredentials(insecure.NewCredentials()),
		grpc.WithContextDialer(dialer),
	)
	if err != nil {
		state.logger.WarnContext(ctx, "opnsense host: heartbeat grpc.NewClient failed", "err", err)

		return
	}

	defer func() { _ = conn.Close() }()
	client := mwanv1.NewOpnsenseServiceClient(conn)

	timer := time.NewTimer(state.heartbeatInterval)
	defer timer.Stop()

	for {
		select {
		case <-ctx.Done():
			return
		case <-watched.CloseChan():
			return
		case <-timer.C:
		}

		callCtx, cancel := context.WithTimeout(ctx, state.heartbeatTimeout)
		_, err := client.Version(callCtx, &mwanv1.VersionRequest{})
		cancel()
		if err != nil {
			state.logger.WarnContext(
				ctx,
				"opnsense host: heartbeat Version failed; closing session",
				"err",
				err,
			)
			state.dropSession(ctx, watched)

			return
		}

		timer.Reset(state.heartbeatInterval)
	}
}

func (state *hostSessionState) dropSession(ctx context.Context, target *yamux.Session) {
	state.mu.Lock()
	defer state.mu.Unlock()
	if state.session == target {
		state.session = nil
	}

	if err := target.Close(); err != nil && !errors.Is(err, yamux.ErrSessionShutdown) {
		state.logger.WarnContext(ctx, "opnsense host: heartbeat session close failed", "err", err)
	}
}

func (state *hostSessionState) closeSession(ctx context.Context) {
	state.mu.Lock()
	defer state.mu.Unlock()
	if state.session != nil {
		if err := state.session.Close(); err != nil {
			state.logger.WarnContext(ctx, "opnsense host: close session failed", "err", err)
		}

		state.session = nil
	}
}

func (state *hostSessionState) handleClient(ctx context.Context, client net.Conn) {
	defer func() { _ = client.Close() }()
	stream, err := state.openStream(ctx)
	if err != nil {
		state.logger.WarnContext(ctx, "opnsense host: open stream for client failed", "err", err)

		return
	}

	defer func() { _ = stream.Close() }()

	errCh := make(chan error, hostCopyErrBufSize)
	go func() {
		defer func() {
			if recovered := recover(); recovered != nil {
				state.logger.ErrorContext(
					ctx,
					"opnsense host: copy uplink panic",
					"panic",
					recovered,
					"err",
					fmt.Errorf("%w: %v", errRecoveredPanic, recovered),
				)
			}
		}()

		_, copyErr := io.Copy(stream, client)
		errCh <- copyErr
	}()
	go func() {
		defer func() {
			if recovered := recover(); recovered != nil {
				state.logger.ErrorContext(
					ctx,
					"opnsense host: copy downlink panic",
					"panic",
					recovered,
					"err",
					fmt.Errorf("%w: %v", errRecoveredPanic, recovered),
				)
			}
		}()

		_, copyErr := io.Copy(client, stream)
		errCh <- copyErr
	}()

	if copyErr := <-errCh; copyErr != nil {
		state.logger.DebugContext(ctx, "opnsense host: client stream closed", "err", copyErr)
	}
}

func sleepContext(ctx context.Context, duration time.Duration) bool {
	if duration <= 0 {
		return true
	}

	timer := time.NewTimer(duration)
	defer timer.Stop()

	select {
	case <-ctx.Done():
		return false
	case <-timer.C:
		return true
	}
}
