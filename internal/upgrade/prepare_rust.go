package upgrade

// RustPreparation identifies the verified preview and its optional staged copy.
type RustPreparation struct {
	Outcome              string `json:"outcome"`
	Channel              string `json:"channel"`
	Version              string `json:"version"`
	Source               string `json:"source"`
	Archive              string `json:"archive"`
	SHA256               string `json:"sha256"`
	StageDir             string `json:"stage_dir,omitempty"`
	Owner                Owner  `json:"owner"`
	members              map[string]string
	checksums, signature []byte
}

// RustCutover describes an explicit cold transition of one self-managed installation.
type RustCutover struct {
	BinPath, StateDir, SocketPath, LockPath string
	Dist, RustPrefix                        string
	Rollback                                bool
}

type RustCutoverResult struct {
	Outcome          string `json:"outcome"`
	Launcher         string `json:"launcher"`
	RollbackLauncher string `json:"rollback_launcher,omitempty"`
}

// IsRustCutoverInvocation identifies the dedicated upgrade path before flag parsing.
func IsRustCutoverInvocation(args []string) bool {
	return len(args) > 0 && (args[0] == "--activate-rust" || args[0] == "--rollback-rust")
}
