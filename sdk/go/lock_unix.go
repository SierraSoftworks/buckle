//go:build unix

package buckle

import (
	"fmt"
	"os"
	"path/filepath"
	"syscall"
)

// lock keeps a second plugin away from the folder until this one ends.
func lock(stateDir string) (unlock func(), err error) {
	if err := os.MkdirAll(stateDir, 0o700); err != nil {
		return nil, err
	}
	file, err := os.OpenFile(filepath.Join(stateDir, "lock"), os.O_RDWR|os.O_CREATE, 0o600)
	if err != nil {
		return nil, err
	}
	if err := syscall.Flock(int(file.Fd()), syscall.LOCK_EX|syscall.LOCK_NB); err != nil {
		_ = file.Close()
		return nil, fmt.Errorf("another plugin uses %s: give each a BUCKLE_STATE_DIR of its own", stateDir)
	}
	return func() { _ = file.Close() }, nil
}
