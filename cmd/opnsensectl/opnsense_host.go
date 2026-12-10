package main

import (
	"context"
	"fmt"
	"log/slog"
	"net"
	"os"
	"os/signal"
	"strings"
	"syscall"
	"time"

	"goodkind.io/opnsensectl/internal/cli"
)

// hostVerb is the typed enum of `mwan opnsense host <verb>` sub-verbs.
// Today the only verb is serve; the namespace is reserved so future
// host-side maintenance commands can land next to it.
type hostVerb string

const (
	hostVerbServe hostVerb = "serve"
	hostVerbDrain hostVerb = "drain"
)

func hostUsage(out *os.File) {
	fmt.Fprintln(out, "usage: opnsensectl host <verb>")
	fmt.Fprintln(out, "")
	fmt.Fprintln(out, "Verbs:")
	fmt.Fprintln(out, "  serve --config PATH   run the Proxmox-host-side yamux bridge")
	fmt.Fprintln(
		out,
		"  drain --config PATH   run the chardev drainer that holds the qemu chardev open",
	)
}

func runOPNsenseHost(args []string) int {
	if len(args) < 1 {
		hostUsage(os.Stderr)
		return 2
	}

	verb := hostVerb(args[0])
	rest := args[1:]
	switch verb {
	case hostVerbServe:
		return runOPNsenseHostServe(rest)
	case hostVerbDrain:
		return runOPNsenseHostDrain(rest)
	default:
		fmt.Fprintf(os.Stderr, "mwan opnsense host: unknown verb %q\n", string(verb))
		hostUsage(os.Stderr)

		return 2
	}
}

// hostServeCommand is the host bridge service. It needs nothing from the
// environment.
var hostServeCommand = serviceCommand{
	name: "host serve",
	description: []string{
		"Run the Proxmox-host yamux bridge. It dials the drainer's relay socket and",
		"serves the probe socket the operator verbs dial.",
	},
	configDoc:   "TOML file whose [opnsense.host] sets upstream, listen, reconnect, heartbeat_interval, and heartbeat_timeout",
	environment: nil,
}

// runOPNsenseHostServe runs the host-side yamux bridge. All inputs come from
// [opnsense.host] in the file --config names.
func runOPNsenseHostServe(args []string) int {
	configPath, exitCode, ok := parseServiceArgs(hostServeCommand, args)
	if !ok {
		return exitCode
	}

	cfg, err := loadServiceConfig(configPath)
	if err != nil {
		return printAndExit("host serve", err)
	}

	upstream, err := requireHostUpstream(cfg)
	if err != nil {
		return printAndExit("host serve", err)
	}

	listen, err := requireHostListen(cfg)
	if err != nil {
		return printAndExit("host serve", err)
	}

	reconnect, hbInterval, hbTimeout, err := parseHostDurations(cfg)
	if err != nil {
		return printAndExit("host serve", err)
	}

	upstreamPath, ok := unixPath(upstream)
	if !ok {
		return printAndExit(
			"host serve",
			fmt.Errorf("[opnsense.host].upstream must be unix:///abs/path"),
		)
	}

	if !strings.HasPrefix(listen, "/") {
		return printAndExit(
			"host serve",
			fmt.Errorf("[opnsense.host].listen must be an absolute path"),
		)
	}

	log := slog.Default()
	ctx, cancel := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer cancel()

	if err := removeStaleSocket(listen); err != nil {
		return printAndExit("host serve", err)
	}

	var lc net.ListenConfig
	listener, err := lc.Listen(ctx, "unix", listen)
	if err != nil {
		return printAndExit("host serve", fmt.Errorf("listen %s: %w", listen, err))
	}

	if err := restrictSocket(listen); err != nil {
		_ = listener.Close()
		return printAndExit("host serve", err)
	}

	defer func() { _ = listener.Close() }()

	go func() {
		defer func() {
			if r := recover(); r != nil {
				log.ErrorContext(
					ctx,
					"opnsense host: stop watcher panic",
					"panic",
					r,
					"err",
					fmt.Errorf("panic: %v", r),
				)
			}
		}()
		<-ctx.Done()
		_ = listener.Close()
	}()

	log.InfoContext(
		ctx,
		"opnsense host: serving",
		"upstream",
		upstreamPath,
		"listen",
		listen,
		"heartbeat_interval",
		hbInterval.String(),
		"heartbeat_timeout",
		hbTimeout.String(),
	)
	if err := bridgeLoop(
		ctx,
		log,
		listener,
		upstreamPath,
		reconnect,
		hbInterval,
		hbTimeout,
	); err != nil {
		log.ErrorContext(ctx, "opnsense host: bridge terminated", "err", err)
		return 1
	}

	return 0
}

// bridgeLoop maintains one yamux session at a time and forwards every
// accepted local connection to a fresh substream over the current
// session. When the session dies the next accepted local connection
// triggers a reconnect.
func bridgeLoop(
	ctx context.Context,
	log *slog.Logger,
	listener net.Listener,
	upstreamPath string,
	backoff time.Duration,
	heartbeatInterval time.Duration,
	heartbeatTimeout time.Duration,
) error {
	if err := cli.RunHostBridge(
		ctx,
		log,
		listener,
		upstreamPath,
		backoff,
		heartbeatInterval,
		heartbeatTimeout,
	); err != nil {
		log.ErrorContext(ctx, "opnsense host: bridge loop failed", "err", err)

		return fmt.Errorf("bridge loop: %w", err)
	}

	return nil
}

func sleepCtxOK(ctx context.Context, d time.Duration) bool {
	if d <= 0 {
		return true
	}

	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case <-ctx.Done():
		return false
	case <-t.C:
		return true
	}
}

func unixPath(target string) (string, bool) {
	const scheme = "unix://"
	if !strings.HasPrefix(target, scheme) {
		return "", false
	}

	path := strings.TrimPrefix(target, scheme)
	if !strings.HasPrefix(path, "/") {
		return "", false
	}

	return path, true
}
