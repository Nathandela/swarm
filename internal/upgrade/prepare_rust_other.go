//go:build !darwin

package upgrade

import "errors"

func PrepareRust(_, _ string) (RustPreparation, error) {
	return RustPreparation{}, errors.New("Rust preview preparation is supported only on macOS")
}
