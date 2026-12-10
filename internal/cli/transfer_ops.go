package cli

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"path/filepath"
	"sync"
	"sync/atomic"
	"time"

	mwanv1 "goodkind.io/opnsensectl/gen/opnsense/v1"
	opnsensecfg "goodkind.io/opnsensectl/internal/config"
	"goodkind.io/opnsensectl/internal/opnsense"
)

const (
	daemonPushOp = "daemon push"
	filePushOp   = "file push"
	filePullOp   = "file pull"
)

var errTransferStalled = errors.New("transfer stalled: no progress")

// RequireChunkFunc reads the upload chunk size from config.
type RequireChunkFunc func(cfg *opnsensecfg.Config) (int, error)

// RequireStallFunc reads the transfer stall timeout from config.
type RequireStallFunc func(cfg *opnsensecfg.Config) (time.Duration, error)

// StreamUploadFunc streams a WRITE-direction transfer to the daemon.
type StreamUploadFunc func(
	ctx context.Context,
	client *opnsense.Client,
	header *mwanv1.TransferHeader,
	data []byte,
	chunk int,
	stall time.Duration,
) (*mwanv1.TransferTerminal, error)

// RunDaemonPush uploads a daemon binary and stages it on the OPNsense guest.
//
// It reads the local binary, streams it with FINISH_STEP_STAGE, and prints
// the staged path and SHA-256 digest to stdout.
//
// Example:
//
//	code := RunDaemonPush(args, os.Stdout, os.Stderr, loadCfg, reqChunk, reqStall, dial, upload, exit)
//	fmt.Println(code)
//	// Output:
//	// 0
func RunDaemonPush(
	args []string,
	stdout io.Writer,
	stderr io.Writer,
	loadConfig LoadConfigFunc,
	requireChunk RequireChunkFunc,
	requireStall RequireStallFunc,
	dialTransfer DialProbeFunc,
	streamUpload StreamUploadFunc,
	printAndExit PrintExitFunc,
) int {
	if len(args) != singleArgCount {
		fmt.Fprintln(stderr, "usage: mwan opnsense daemon push BINARY")

		return exitCodeUsage
	}

	binaryPath := filepath.Clean(args[0])
	cfg, err := loadConfig()
	if err != nil {
		return printAndExit(daemonPushOp, err)
	}

	chunk, err := requireChunk(cfg)
	if err != nil {
		return printAndExit(daemonPushOp, err)
	}

	stall, err := requireStall(cfg)
	if err != nil {
		return printAndExit(daemonPushOp, err)
	}

	content, err := readLocalFile(binaryPath)
	if err != nil {
		return printAndExit(daemonPushOp, fmt.Errorf("read %s: %w", binaryPath, err))
	}

	client, ctx, cancel, err := dialTransfer()
	if err != nil {
		return printAndExit(daemonPushOp, err)
	}

	defer cancel()
	defer func() { _ = client.Close() }()

	header := &mwanv1.TransferHeader{
		Path:             filepath.Join("/usr/local/sbin", "mwan-opnsense"),
		Direction:        mwanv1.TransferDirection_TRANSFER_DIRECTION_WRITE,
		FinishStep:       mwanv1.FinishStep_FINISH_STEP_STAGE,
		ResumeTransferId: "",
		ResumeFromOffset: 0,
		Label:            "",
		TotalSize:        int64(len(content)),
	}
	term, err := streamUpload(ctx, client, header, content, chunk, stall)
	if err != nil {
		return printAndExit(daemonPushOp, err)
	}

	fmt.Fprintf(
		stdout,
		"daemon push: bytes=%d sha256=%s staged_path=%s\n",
		term.GetTotalBytes(),
		term.GetSha256Hex(),
		term.GetStagedPath(),
	)
	fmt.Fprintf(stdout, "pushed sha256=%s\n", term.GetSha256Hex())

	return 0
}

// RunFilePush uploads a local file to a remote path on the OPNsense guest.
//
// It streams the file with FINISH_STEP_REPLACE and prints the transferred
// byte count, SHA-256 digest, and backup path to stdout.
//
// Example:
//
//	code := RunFilePush(args, os.Stdout, os.Stderr, loadCfg, reqChunk, reqStall, dial, upload, exit)
//	fmt.Println(code)
//	// Output:
//	// 0
func RunFilePush(
	args []string,
	stdout io.Writer,
	stderr io.Writer,
	loadConfig LoadConfigFunc,
	requireChunk RequireChunkFunc,
	requireStall RequireStallFunc,
	dialTransfer DialProbeFunc,
	streamUpload StreamUploadFunc,
	printAndExit PrintExitFunc,
) int {
	if len(args) != twoArgCount {
		fmt.Fprintln(stderr, "usage: mwan opnsense file push SOURCE PATH")

		return exitCodeUsage
	}

	source := filepath.Clean(args[0])
	remotePath := args[1]
	cfg, err := loadConfig()
	if err != nil {
		return printAndExit(filePushOp, err)
	}

	chunk, err := requireChunk(cfg)
	if err != nil {
		return printAndExit(filePushOp, err)
	}

	stall, err := requireStall(cfg)
	if err != nil {
		return printAndExit(filePushOp, err)
	}

	payload, err := readLocalFile(source)
	if err != nil {
		return printAndExit(filePushOp, fmt.Errorf("read %s: %w", source, err))
	}

	client, ctx, cancel, err := dialTransfer()
	if err != nil {
		return printAndExit(filePushOp, err)
	}

	defer cancel()
	defer func() { _ = client.Close() }()

	header := &mwanv1.TransferHeader{
		Path:             remotePath,
		Direction:        mwanv1.TransferDirection_TRANSFER_DIRECTION_WRITE,
		FinishStep:       mwanv1.FinishStep_FINISH_STEP_REPLACE,
		ResumeTransferId: "",
		ResumeFromOffset: 0,
		Label:            "",
		TotalSize:        int64(len(payload)),
	}
	term, err := streamUpload(ctx, client, header, payload, chunk, stall)
	if err != nil {
		return printAndExit(filePushOp, err)
	}

	fmt.Fprintf(
		stdout,
		"file push: bytes=%d sha256=%s backup_path=%s\n",
		term.GetTotalBytes(),
		term.GetSha256Hex(),
		term.GetBackupPath(),
	)

	return 0
}

// RunFilePull downloads a remote file from the OPNsense guest to a local path.
//
// It bounds the download with a progress stall watchdog and writes the
// received bytes directly to the destination file.
//
// Example:
//
//	code := RunFilePull(args, os.Stdout, os.Stderr, loadCfg, reqStall, dial, printAndExit)
//	fmt.Println(code)
//	// Output:
//	// 0
func RunFilePull(
	args []string,
	stdout io.Writer,
	stderr io.Writer,
	loadConfig LoadConfigFunc,
	requireStall RequireStallFunc,
	dialTransfer DialProbeFunc,
	printAndExit PrintExitFunc,
) int {
	if len(args) != twoArgCount {
		fmt.Fprintln(stderr, "usage: mwan opnsense file pull PATH DEST")

		return exitCodeUsage
	}

	remotePath := args[0]
	dest := filepath.Clean(args[1])
	cfg, err := loadConfig()
	if err != nil {
		return printAndExit(filePullOp, err)
	}

	stall, err := requireStall(cfg)
	if err != nil {
		return printAndExit(filePullOp, err)
	}

	client, ctx, cancel, err := dialTransfer()
	if err != nil {
		return printAndExit(filePullOp, err)
	}

	defer cancel()
	defer func() { _ = client.Close() }()

	return executeFilePull(ctx, stdout, client, remotePath, dest, stall, cancel, printAndExit)
}

func executeFilePull(
	ctx context.Context,
	stdout io.Writer,
	client *opnsense.Client,
	remotePath string,
	dest string,
	stall time.Duration,
	cancel context.CancelFunc,
	printAndExit PrintExitFunc,
) int {
	watchdog := startPullWatchdog(cancel, stall)
	defer watchdog.stop()

	stream, err := client.TransferClient().Upload(ctx)
	if err != nil {
		return printAndExit(filePullOp, fmt.Errorf("open stream: %w", err))
	}

	if sendErr := stream.Send(&mwanv1.UploadRequest{
		Body: &mwanv1.UploadRequest_Header{
			Header: &mwanv1.TransferHeader{
				Path:             remotePath,
				Direction:        mwanv1.TransferDirection_TRANSFER_DIRECTION_READ,
				FinishStep:       mwanv1.FinishStep_FINISH_STEP_UNSPECIFIED,
				ResumeTransferId: "",
				ResumeFromOffset: 0,
				Label:            "",
				TotalSize:        0,
			},
		},
	}); sendErr != nil {
		return printAndExit(filePullOp, fmt.Errorf("send header: %w", sendErr))
	}

	if closeErr := stream.CloseSend(); closeErr != nil {
		return printAndExit(filePullOp, fmt.Errorf("close send: %w", closeErr))
	}

	out, err := createLocalFile(dest)
	if err != nil {
		return printAndExit(filePullOp, fmt.Errorf("create %s: %w", dest, err))
	}

	defer func() {
		if closeErr := out.Close(); closeErr != nil {
			slog.WarnContext(ctx, "file pull: close dest", "err", closeErr, "path", dest)
		}
	}()

	return drainPullStream(ctx, stdout, stream, out, dest, watchdog, printAndExit)
}

func drainPullStream(
	ctx context.Context,
	stdout io.Writer,
	stream mwanv1.TransferService_UploadClient,
	out io.Writer,
	dest string,
	watchdog *pullWatchdog,
	printAndExit PrintExitFunc,
) int {
	hasher := sha256.New()
	total := int64(0)

	for {
		msg, recvErr := stream.Recv()
		if errors.Is(recvErr, io.EOF) {
			break
		}

		if recvErr != nil {
			return printAndExit(filePullOp, watchdog.failure(ctx, "recv", recvErr))
		}

		if data := msg.GetData(); data != nil {
			buf := data.GetData()
			if _, hashErr := hasher.Write(buf); hashErr != nil {
				return printAndExit(filePullOp, fmt.Errorf("hash: %w", hashErr))
			}

			if _, writeErr := out.Write(buf); writeErr != nil {
				return printAndExit(filePullOp, fmt.Errorf("write %s: %w", dest, writeErr))
			}

			total += int64(len(buf))
			watchdog.markProgress()
		}

		if term := msg.GetTerminal(); term != nil {
			fmt.Fprintf(
				stdout,
				"file pull: bytes=%d sha256=%s server_sha256=%s dest=%s\n",
				total,
				hex.EncodeToString(hasher.Sum(nil)),
				term.GetSha256Hex(),
				dest,
			)

			return 0
		}
	}

	return 0
}

type pullWatchdog struct {
	progress chan struct{}
	done     chan struct{}
	stall    time.Duration
	stalled  atomic.Bool
	once     sync.Once
}

func startPullWatchdog(cancel context.CancelFunc, stall time.Duration) *pullWatchdog {
	watchdog := &pullWatchdog{
		progress: make(chan struct{}, 1),
		done:     make(chan struct{}),
		stall:    stall,
		stalled:  atomic.Bool{},
		once:     sync.Once{},
	}

	go func() {
		defer func() {
			if recovered := recover(); recovered != nil {
				watchdog.stalled.Store(true)
				slog.Error(
					"transfer: stall watchdog panic",
					"panic",
					recovered,
					"err",
					fmt.Errorf("%w: %v", errRecoveredPanic, recovered),
				)
				cancel()
			}
		}()

		watchdog.run(cancel)
	}()

	return watchdog
}

func (watchdog *pullWatchdog) run(cancel context.CancelFunc) {
	timer := time.NewTimer(watchdog.stall)
	defer timer.Stop()

	for {
		select {
		case <-watchdog.done:
			return
		case <-watchdog.progress:
			if !timer.Stop() {
				select {
				case <-timer.C:
				default:
				}
			}

			timer.Reset(watchdog.stall)
		case <-timer.C:
			watchdog.stalled.Store(true)
			cancel()

			return
		}
	}
}

func (watchdog *pullWatchdog) markProgress() {
	select {
	case watchdog.progress <- struct{}{}:
	default:
	}
}

func (watchdog *pullWatchdog) stop() {
	watchdog.once.Do(func() { close(watchdog.done) })
}

func (watchdog *pullWatchdog) failure(ctx context.Context, opName string, err error) error {
	if watchdog.stalled.Load() {
		stallErr := fmt.Errorf("%w for %s", errTransferStalled, watchdog.stall)
		slog.ErrorContext(
			ctx,
			"transfer: progress stall timeout exceeded",
			"op",
			opName,
			"stall_timeout",
			watchdog.stall.String(),
			"err",
			stallErr,
		)

		return stallErr
	}

	slog.ErrorContext(ctx, "transfer: stream failure", "op", opName, "err", err)

	return fmt.Errorf("%s: %w", opName, err)
}
