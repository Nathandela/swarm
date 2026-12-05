//go:build !darwin

package upgrade

import (
	"errors"
	"os"
)

func PrepareRust(_, _ string) (RustPreparation, error) {
	return RustPreparation{}, errors.New("preparing a Rust preview requires macOS")
}

func CutoverRust(_ RustCutover) (RustCutoverResult, error) {
	return RustCutoverResult{}, errors.New("Rust launcher cutover requires macOS")
}

func HoldGoLauncher(_ []string) (*os.File, error) { return nil, nil }
