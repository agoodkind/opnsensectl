package cli

import (
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
)

// readLocalFile opens the resolved parent directory of path as an [os.Root]
// and reads the target file from that directory.
func readLocalFile(path string) ([]byte, error) {
	resolved, err := filepath.EvalSymlinks(filepath.Clean(path))
	if err != nil {
		slog.Error("cli: resolve local file failed", "path", path, "err", err)

		return nil, fmt.Errorf("resolve %s: %w", path, err)
	}

	root, err := os.OpenRoot(filepath.Dir(resolved))
	if err != nil {
		slog.Error("cli: open local file directory failed", "path", path, "err", err)

		return nil, fmt.Errorf("open directory for %s: %w", path, err)
	}

	defer func() { _ = root.Close() }()
	data, err := root.ReadFile(filepath.Base(resolved))
	if err != nil {
		slog.Error("cli: read local file failed", "path", path, "err", err)

		return nil, fmt.Errorf("read %s: %w", path, err)
	}

	return data, nil
}

// createLocalFile opens the parent directory of path as an [os.Root] and
// creates the target file inside that directory.
func createLocalFile(path string) (*os.File, error) {
	clean := filepath.Clean(path)
	root, err := os.OpenRoot(filepath.Dir(clean))
	if err != nil {
		slog.Error("cli: open local output directory failed", "path", path, "err", err)

		return nil, fmt.Errorf("open directory for %s: %w", path, err)
	}

	defer func() { _ = root.Close() }()
	file, err := root.Create(filepath.Base(clean))
	if err != nil {
		slog.Error("cli: create local file failed", "path", path, "err", err)

		return nil, fmt.Errorf("create %s: %w", path, err)
	}

	return file, nil
}
