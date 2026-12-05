package upgrade

// RustPreparation identifies the verified preview and its optional staged copy.
type RustPreparation struct {
	Outcome  string `json:"outcome"`
	Channel  string `json:"channel"`
	Version  string `json:"version"`
	Source   string `json:"source"`
	Archive  string `json:"archive"`
	SHA256   string `json:"sha256"`
	StageDir string `json:"stage_dir,omitempty"`
	Owner    Owner  `json:"owner"`
}
