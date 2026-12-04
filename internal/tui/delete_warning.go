package tui

import (
	"fmt"
	"slices"
	"strconv"
	"strings"

	tea "charm.land/bubbletea/v2"
	"github.com/charmbracelet/x/ansi"

	"github.com/Nathandela/swarm/internal/protocol"
	"github.com/Nathandela/swarm/internal/status"
)

type worktreeOverrideDeleter interface {
	DeleteWithWorktreePolicy(id, policy string) error
}

// deleteWarningModal is the modal prompt opened when deleting a completed
// session fails because a legacy worktree checkout's ownership could not be
// proved automatically. It pins the target by identity and forces an explicit
// choice between keeping the worktree, removing it, or cancelling.
type deleteWarningModal struct {
	id           string
	name         string
	worktreePath string
	reason       string
}

func newDeleteWarningModal(s protocol.SessionView, errText string) *deleteWarningModal {
	return &deleteWarningModal{
		id:           s.ID,
		name:         displayName(s),
		worktreePath: parseUnverifiedWorktreePath(errText),
		reason:       errText,
	}
}

func canOverrideWorktreeDelete(c Client) bool {
	if _, ok := c.(worktreeOverrideDeleter); !ok {
		return false
	}
	capable, ok := c.(interface{ Capabilities() []string })
	return ok && slices.Contains(capable.Capabilities(), protocol.CapDeleteWorktreeOverride)
}

func deleteWithPolicyCmd(c Client, id, policy string) tea.Cmd {
	deleter, ok := c.(worktreeOverrideDeleter)
	if !ok {
		return func() tea.Msg {
			return deleteDoneMsg{id: id, policy: policy, err: fmt.Errorf("worktree override unsupported")}
		}
	}
	return func() tea.Msg {
		return deleteDoneMsg{id: id, policy: policy, err: deleter.DeleteWithWorktreePolicy(id, policy)}
	}
}

func parseUnverifiedWorktreePath(errText string) string {
	const marker = "cannot verify ownership of legacy checkout "
	idx := strings.Index(errText, marker)
	if idx < 0 {
		return ""
	}
	rest := strings.TrimSpace(errText[idx+len(marker):])
	if !strings.HasPrefix(rest, `"`) {
		return ""
	}
	if end := strings.Index(rest[1:], `"`); end >= 0 {
		// Try unquoting progressively in case the path itself contains escaped quotes.
		for i := 1; i < len(rest); i++ {
			if rest[i] == '"' && rest[i-1] != '\\' {
				if path, err := strconv.Unquote(rest[:i+1]); err == nil {
					return path
				}
			}
		}
	}
	return ""
}

func deleteWarningActionKey(k tea.KeyPressMsg) (policy string, ok bool) {
	if k.Mod != 0 {
		return "", false
	}
	switch k.Text {
	case "k":
		return protocol.DeleteWorktreeKeep, true
	case "d":
		return protocol.DeleteWorktreeForce, true
	default:
		return "", false
	}
}

func (m rootModel) updateDeleteWarning(k tea.KeyPressMsg) (tea.Model, tea.Cmd) {
	if m.deleteWarning == nil {
		return m, nil
	}
	if k.Text == "n" || k.Code == tea.KeyEsc {
		m.deleteWarning = nil
		m.formNavigation = formNavigation{}
		return m, nil
	}
	policy, ok := deleteWarningActionKey(k)
	if !ok {
		return m, nil
	}
	id := m.deleteWarning.id
	m.deleteWarning = nil
	m.formNavigation = formNavigation{}
	s, exists := m.general.sessionByID(id)
	if !exists || s.Status.Process == status.ProcessRunning || m.isLinkedDispatcher(s) {
		return m, nil
	}
	return m, deleteWithPolicyCmd(m.client, s.ID, policy)
}

func (w deleteWarningModal) contextText() string {
	var lines []string
	lines = append(lines, "Session: "+w.name)
	if w.worktreePath != "" {
		lines = append(lines, "Worktree: "+w.worktreePath)
	} else if w.reason != "" {
		lines = append(lines, "Detail: "+w.reason)
	}
	lines = append(lines,
		"Swarm could not prove this session created this checkout (for example, a legacy worktree whose branch changed or reflog expired).",
		"k: delete session, keep worktree on disk",
		"d: delete session and remove worktree",
	)
	return strings.Join(lines, "\n")
}

func (w deleteWarningModal) view(width int) string {
	wrapWidth := width - 4
	if wrapWidth <= 0 {
		wrapWidth = 76
	}
	wrap := func(text string) string {
		return "  " + strings.ReplaceAll(ansi.Wrap(text, wrapWidth, ""), "\n", "\n  ")
	}
	var b strings.Builder
	b.WriteString("  " + styleError.Render("Worktree ownership unverified") + "\n\n")
	b.WriteString(wrap("Session: "+w.name) + "\n")
	if w.worktreePath != "" {
		b.WriteString(wrap("Worktree: "+w.worktreePath) + "\n")
	} else if w.reason != "" {
		b.WriteString(wrap("Detail: "+w.reason) + "\n")
	}
	b.WriteString("\n")
	b.WriteString(wrap("Swarm could not prove this session created this checkout (for example, a legacy worktree whose branch changed or reflog expired).") + "\n\n")
	b.WriteString("  " + styleTitle.Render("k") + "  Delete session, keep worktree on disk\n")
	b.WriteString("  " + styleError.Render("d") + "  Delete session and remove worktree\n")
	b.WriteString("  " + styleDim.Render("n") + "  Cancel\n")
	return b.String()
}
