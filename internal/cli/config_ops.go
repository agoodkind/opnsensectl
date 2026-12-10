package cli

import (
	"context"
	"errors"
	"fmt"
	"io"
	"path/filepath"

	opnsensecfg "goodkind.io/opnsensectl/internal/config"
	"goodkind.io/opnsensectl/internal/configxform"
	"goodkind.io/opnsensectl/internal/opnsense"
)

const (
	exitCodeUsage  = 2
	singleArgCount = 1
	twoArgCount    = 2
	configWriteOp  = "config write"
	configImportOp = "config import"
)

var (
	errMissingImportSubstitutions = errors.New("[opnsense.config.import].substitutions is required")
	errMissingImportOutput        = errors.New("[opnsense.config.import].output is required")
)

// DialProbeFunc connects to the OPNsense daemon probe RPC endpoint.
type DialProbeFunc func() (*opnsense.Client, context.Context, context.CancelFunc, error)

// LoadConfigFunc loads the host-side OPNsense configuration.
type LoadConfigFunc func() (*opnsensecfg.Config, error)

// PrintExitFunc prints an operation error and returns a process exit code.
type PrintExitFunc func(operation string, err error) int

// WriteAtomicFunc writes bytes atomically to dest.
type WriteAtomicFunc func(dest string, content []byte) error

// RunConfigWrite reads a local config XML file and sends it to the daemon.
//
// It validates the positional file argument, writes the XML over RPC, and
// prints the backup path and byte count to stdout.
//
// Example:
//
//	code := RunConfigWrite(args, os.Stdout, os.Stderr, dialProbe, printAndExit)
//	fmt.Println(code)
//	// Output:
//	// 0
func RunConfigWrite(
	args []string,
	stdout io.Writer,
	stderr io.Writer,
	dialProbe DialProbeFunc,
	printAndExit PrintExitFunc,
) int {
	if len(args) != singleArgCount {
		fmt.Fprintln(stderr, "usage: mwan opnsense config write FILE")

		return exitCodeUsage
	}

	path := filepath.Clean(args[0])
	client, ctx, cancel, err := dialProbe()
	if err != nil {
		return printAndExit(configWriteOp, err)
	}

	defer cancel()
	defer func() { _ = client.Close() }()
	content, err := readLocalFile(path)
	if err != nil {
		return printAndExit(configWriteOp, fmt.Errorf("read %s: %w", path, err))
	}

	resp, err := client.RPC().WriteConfigXML(ctx, content, "")
	if err != nil {
		return printAndExit(configWriteOp, err)
	}

	fmt.Fprintf(stdout, "backup_path=%s bytes_written=%d\n", resp.BackupPath, resp.BytesWritten)

	return 0
}

// RunConfigImport transforms a redacted prod XML file into testbed shape.
//
// The substitutions YAML and output path come from [opnsense.config.import]
// in TOML. The transform runs locally without calling the daemon.
//
// Example:
//
//	code := RunConfigImport(args, os.Stdout, os.Stderr, loadCfg, writeAtomic, printAndExit)
//	fmt.Println(code)
//	// Output:
//	// 0
func RunConfigImport(
	args []string,
	stdout io.Writer,
	stderr io.Writer,
	loadConfig LoadConfigFunc,
	writeAtomic WriteAtomicFunc,
	printAndExit PrintExitFunc,
) int {
	if len(args) != singleArgCount {
		fmt.Fprintln(stderr, "usage: mwan opnsense config import SOURCE")

		return exitCodeUsage
	}

	cfg, err := loadConfig()
	if err != nil {
		return printAndExit(configImportOp, err)
	}

	subsPath := cfg.OPNsense.ConfigImport.Substitutions
	outputPath := cfg.OPNsense.ConfigImport.Output
	if subsPath == "" {
		return printAndExit(
			configImportOp,
			fmt.Errorf("%w in %s", errMissingImportSubstitutions, cfg.Source),
		)
	}

	if outputPath == "" {
		return printAndExit(
			configImportOp,
			fmt.Errorf("%w in %s", errMissingImportOutput, cfg.Source),
		)
	}

	cleanInput := filepath.Clean(args[0])
	cleanSubs := filepath.Clean(subsPath)
	cleanOutput := filepath.Clean(outputPath)

	inputBytes, err := readLocalFile(cleanInput)
	if err != nil {
		return printAndExit(configImportOp, fmt.Errorf("read %s: %w", cleanInput, err))
	}

	subs, err := configxform.Load(cleanSubs)
	if err != nil {
		return printAndExit(configImportOp, fmt.Errorf("load substitutions: %w", err))
	}

	transformed, err := configxform.Apply(inputBytes, subs)
	if err != nil {
		return printAndExit(configImportOp, fmt.Errorf("apply transform: %w", err))
	}

	if err := writeAtomic(cleanOutput, transformed); err != nil {
		return printAndExit(configImportOp, fmt.Errorf("write %s: %w", cleanOutput, err))
	}

	fmt.Fprintf(stdout, "config import: bytes=%d output=%s\n", len(transformed), cleanOutput)

	return 0
}
