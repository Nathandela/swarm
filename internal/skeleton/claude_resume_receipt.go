package skeleton

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"syscall"

	"github.com/Nathandela/swarm/internal/adapter"
	"github.com/Nathandela/swarm/internal/adapter/claude"
	"github.com/Nathandela/swarm/internal/engine"
	"github.com/Nathandela/swarm/internal/persist"
	"github.com/Nathandela/swarm/internal/shim"
)

// Record native adoption before the callback can be folded out of the spool.
func (d *Daemon) observeClaudeResume(cb engine.Callback) error {
	if (cb.Event != "Stop" && cb.Event != "UserPromptSubmit") || len(cb.Raw) == 0 || cb.Sequence == 0 {
		return nil
	}
	meta, ok := d.core.Get(cb.SessionID)
	if !ok || meta.AgentType != "claude" || !persist.ValidID(meta.ResumedFrom) ||
		meta.Role != "" || meta.LoginRuntime != nil || meta.ScheduleAttempt != "" ||
		meta.WorkerDiscussion != "" || meta.SpawnedFrom != "" || meta.ProviderCwd() != meta.Cwd ||
		!adapter.IsCanonicalConversationID(meta.ConversationID) {
		return nil
	}
	var predecessor struct {
		Schema int    `json:"schema"`
		ID     string `json:"id"`
	}
	if readNativeProof(d.stateDir, meta.ResumedFrom, "rust-origin.json", &predecessor) != nil ||
		predecessor.Schema != 1 || predecessor.ID != meta.ResumedFrom {
		return nil
	}
	if err := d.eng.AuthenticateCallback(cb); err != nil {
		return errors.Join(errHookIngestRejected, err)
	}
	var body struct {
		Event          string `json:"hook_event_name"`
		Session        string `json:"session_id"`
		Agent          string `json:"agent_id"`
		Cwd            string `json:"cwd"`
		TranscriptPath string `json:"transcript_path"`
	}
	if len(cb.Raw) > 1<<20 || rejectDuplicateJSONKeys(cb.Raw) != nil || json.Unmarshal(cb.Raw, &body) != nil ||
		body.Event != cb.Event || body.Agent != "" || !adapter.IsCanonicalConversationID(body.Session) {
		return nil
	}
	home, apiKey := "", false
	for _, variable := range meta.Env {
		if value, found := strings.CutPrefix(variable, "HOME="); found {
			if home != "" || !filepath.IsAbs(value) || filepath.Clean(value) != value {
				return nil
			}
			home = value
		}
		if value, found := strings.CutPrefix(variable, "ANTHROPIC_API_KEY="); found && value != "" {
			apiKey = true
		}
	}
	layout, ok := adapter.AsTranscriptLayout(claude.New())
	if home == "" || !apiKey || !ok {
		return nil
	}
	rel := filepath.Join(".claude", "projects", layout.ProjectDirName(meta.Cwd), layout.TranscriptFileName(meta.ConversationID))
	path := filepath.Join(home, rel)
	conflict := body.Session != meta.ConversationID || body.Cwd != meta.Cwd || body.TranscriptPath != path
	if !conflict && cb.Event != "Stop" {
		return nil
	}
	var native shim.NativeProcessInfo
	if err := readNativeProof(d.stateDir, meta.ID, shim.NativeProcessFile, &native); err != nil {
		return err
	}
	if native.SchemaVersion != shim.NativeWriterSchemaVersion || native.Provider != "claude" ||
		native.ShimPID != meta.ShimPID || native.ShimStartTime != meta.ShimStartTime ||
		native.Generation == "" || native.PID <= 1 || native.StartTime <= 0 {
		return nil
	}
	receipt := shim.NativeResumeReceipt{
		SchemaVersion: 1, Session: meta.ID, ResumedFrom: meta.ResumedFrom,
		ConversationID: meta.ConversationID, Cwd: meta.Cwd, Path: path, Sequence: cb.Sequence, Native: native,
	}
	if !conflict {
		root, err := openRecoveryRoot(home)
		if err != nil {
			return err
		}
		defer func() { _ = root.Close() }()
		project, err := openRecoverySubdir(root, filepath.Dir(rel))
		if err != nil {
			return err
		}
		defer func() { _ = project.Close() }()
		file, err := project.OpenFile(filepath.Base(rel), os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
		if err != nil {
			return err
		}
		defer func() { _ = file.Close() }()
		info, err := file.Stat()
		stat, ok := infoSysNative(info)
		if err != nil || !ok || !info.Mode().IsRegular() || stat.Uid != uint32(os.Geteuid()) || stat.Nlink != 1 || info.Mode().Perm()&0o022 != 0 {
			return errors.New("Claude resume transcript is unqualified")
		}
		receipt.Transcript = [2]uint64{uint64(stat.Dev), uint64(stat.Ino)}
	}
	root, err := openRecoveryRoot(d.stateDir)
	if err != nil {
		return err
	}
	defer func() { _ = root.Close() }()
	session, err := openRecoveryDir(root, meta.ID)
	if err != nil {
		return err
	}
	defer func() { _ = session.Close() }()
	return shim.WriteNativeResumeReceipt(session, receipt, conflict)
}
