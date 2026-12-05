//go:build !darwin

package upgrade

import "errors"

func PrepareRust(_, _ string) (RustPreparation, error) {
	return RustPreparation{}, errors.New("preparing a Rust preview requires macOS")
}
