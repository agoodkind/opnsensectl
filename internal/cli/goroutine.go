// Package cli prints command help, starts goroutines, and reconnects
// RPC clients.
package cli

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
)

var errRecoveredPanic = errors.New("panic")

// Spawn starts a function in a goroutine and logs recovered panics.
//
// The caller supplies the context and logger for the panic record. When work
// panics, Spawn recovers the value and records an error entry tagged with
// where.
//
// Example:
//
//	var buf bytes.Buffer
//	logger := slog.New(slog.NewTextHandler(&buf, nil))
//	done := make(chan struct{})
//	Spawn(ctx, logger, "worker", func() {
//		defer close(done)
//		panic("boom")
//	})
//	<-done
//	fmt.Println(strings.Contains(buf.String(), "where=worker"))
//	// Output:
//	// true
func Spawn(ctx context.Context, log *slog.Logger, where string, work func()) {
	go func() {
		defer func() {
			if recovered := recover(); recovered != nil {
				log.ErrorContext(
					ctx,
					"opnsense drain: goroutine panic",
					"where",
					where,
					"panic",
					recovered,
					"err",
					fmt.Errorf("%w: %v", errRecoveredPanic, recovered),
				)
			}
		}()
		work()
	}()
}
