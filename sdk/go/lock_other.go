//go:build !unix

package buckle

import "os"

func lock(stateDir string) (unlock func(), err error) {
	return func() {}, os.MkdirAll(stateDir, 0o700)
}
