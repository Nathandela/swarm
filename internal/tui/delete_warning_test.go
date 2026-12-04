package tui

import (
	"errors"
	"strings"
	"testing"

	tea "charm.land/bubbletea/v2"

	"github.com/Nathandela/swarm/internal/protocol"
	"github.com/Nathandela/swarm/internal/status"
)

type deleteOverrideClient struct {
	*fakeClient
	caps          []string
	deleteErr     error
	overrideCalls []struct{ id, policy string }
	overrideErr   error
}

func (c *deleteOverrideClient) Capabilities() []string { return c.caps }

func (c *deleteOverrideClient) Delete(id string) error {
	if c.deleteErr != nil {
		return c.deleteErr
	}
	return c.fakeClient.Delete(id)
}

func (c *deleteOverrideClient) DeleteWithWorktreePolicy(id, policy string) error {
	c.overrideCalls = append(c.overrideCalls, struct{ id, policy string }{id: id, policy: policy})
	if c.overrideErr != nil {
		return c.overrideErr
	}
	return nil
}

func newDeleteOverrideModel(t *testing.T, caps []string, deleteErr, overrideErr error) (rootModel, *deleteOverrideClient) {
	t.Helper()
	session := protocol.SessionView{
		ID:     "ep/s1",
		Agent:  "claude",
		Name:   "FII - pg teardown",
		Cwd:    "/home/ubuntu/data/fii/.swarm/worktrees/fii-hotfix",
		Status: status.Status{Process: status.ProcessExited, Turn: status.TurnIdle},
		Group:  status.GroupCompleted,
	}
	fc := newFakeClient(session)
	c := &deleteOverrideClient{fakeClient: fc, caps: caps, deleteErr: deleteErr, overrideErr: overrideErr}
	m := New(c, func() []AgentInfo { return nil }).(rootModel)
	updated, _ := m.Update(tea.WindowSizeMsg{Width: 100, Height: 30})
	return updated.(rootModel), c
}

type testUnverifiedOwnershipErr struct{ msg string }

func (e testUnverifiedOwnershipErr) Error() string { return e.msg }
func (e testUnverifiedOwnershipErr) Unwrap() error { return protocol.ErrWorktreeOwnershipUnverified }

func TestDeleteWarningPromptOpensOnUnverifiedOwnershipAndSupportsKeepForceCancel(t *testing.T) {
	unverifiedErr := testUnverifiedOwnershipErr{
		msg: `delete: delete: attempt "root": worktree: cannot verify ownership of legacy checkout "/home/ubuntu/data/fii/.swarm/worktrees/fii-hotfix"`,
	}

	t.Run("keep worktree override", func(t *testing.T) {
		m, c := newDeleteOverrideModel(t, []string{protocol.CapDeleteWorktreeOverride}, unverifiedErr, nil)
		// Open warning via deleteDoneMsg from failed default delete.
		next, cmd := m.Update(deleteDoneMsg{id: "ep/s1", err: unverifiedErr})
		m = next.(rootModel)
		if cmd != nil {
			t.Fatalf("expected no cmd on warning open, got non-nil")
		}
		if m.deleteWarning == nil {
			t.Fatal("expected deleteWarning modal to open on ErrWorktreeOwnershipUnverified")
		}
		view := m.View().Content
		if !strings.Contains(view, "Worktree ownership unverified") ||
			!strings.Contains(view, "FII - pg teardown") ||
			!strings.Contains(view, "/home/ubuntu/data/fii/.swarm/worktrees/fii-hotfix") {
			t.Fatalf("warning view missing expected context:\n%s", view)
		}

		// Bare y / enter must not mutate (force deliberate k vs d choice).
		for _, k := range []tea.KeyPressMsg{{Code: 'y', Text: "y"}, {Code: tea.KeyEnter}} {
			next, cmd = m.Update(k)
			m = next.(rootModel)
			if cmd != nil || m.deleteWarning == nil {
				t.Fatalf("key %v unexpectedly closed/mutated warning modal", k)
			}
		}

		// Press k -> keep worktree override.
		next, cmd = m.Update(tea.KeyPressMsg{Code: 'k', Text: "k"})
		m = next.(rootModel)
		if m.deleteWarning != nil {
			t.Fatal("deleteWarning remained open after k")
		}
		if cmd == nil {
			t.Fatal("expected override delete cmd after k")
		}
		done := cmd()
		next, _ = m.Update(done)
		m = next.(rootModel)
		if len(c.overrideCalls) != 1 || c.overrideCalls[0].id != "ep/s1" || c.overrideCalls[0].policy != protocol.DeleteWorktreeKeep {
			t.Fatalf("overrideCalls = %+v, want [{ep/s1 keep}]", c.overrideCalls)
		}
		if _, exists := m.general.sessionByID("ep/s1"); exists {
			t.Fatal("session still on board after keep override succeeded")
		}
		if !strings.Contains(m.general.bannerText, "worktree kept") {
			t.Fatalf("banner = %q, want mention of worktree kept", m.general.bannerText)
		}
	})

	t.Run("force remove worktree override", func(t *testing.T) {
		m, c := newDeleteOverrideModel(t, []string{protocol.CapDeleteWorktreeOverride}, unverifiedErr, nil)
		next, _ := m.Update(deleteDoneMsg{id: "ep/s1", err: unverifiedErr})
		m = next.(rootModel)
		next, cmd := m.Update(tea.KeyPressMsg{Code: 'd', Text: "d"})
		m = next.(rootModel)
		if cmd == nil {
			t.Fatal("expected override delete cmd after d")
		}
		next, _ = m.Update(cmd())
		m = next.(rootModel)
		if len(c.overrideCalls) != 1 || c.overrideCalls[0].policy != protocol.DeleteWorktreeForce {
			t.Fatalf("overrideCalls = %+v, want force", c.overrideCalls)
		}
		if _, exists := m.general.sessionByID("ep/s1"); exists {
			t.Fatal("session still on board after force override succeeded")
		}
	})

	t.Run("cancel leaves session untouched", func(t *testing.T) {
		for _, k := range []tea.KeyPressMsg{{Code: 'n', Text: "n"}, {Code: tea.KeyEsc}} {
			m, c := newDeleteOverrideModel(t, []string{protocol.CapDeleteWorktreeOverride}, unverifiedErr, nil)
			next, _ := m.Update(deleteDoneMsg{id: "ep/s1", err: unverifiedErr})
			m = next.(rootModel)
			next, cmd := m.Update(k)
			m = next.(rootModel)
			if m.deleteWarning != nil || cmd != nil || len(c.overrideCalls) != 0 {
				t.Fatalf("cancel key %v failed: modal=%v cmd=%v calls=%v", k, m.deleteWarning, cmd, c.overrideCalls)
			}
			if _, exists := m.general.sessionByID("ep/s1"); !exists {
				t.Fatal("session removed after cancel")
			}
		}
	})

	t.Run("older daemon without capability falls back to banner", func(t *testing.T) {
		m, _ := newDeleteOverrideModel(t, nil, unverifiedErr, nil)
		next, _ := m.Update(deleteDoneMsg{id: "ep/s1", err: unverifiedErr})
		m = next.(rootModel)
		if m.deleteWarning != nil {
			t.Fatal("opened override modal without CapDeleteWorktreeOverride")
		}
		if !strings.Contains(m.general.bannerText, "delete failed:") {
			t.Fatalf("banner = %q, want delete failed banner", m.general.bannerText)
		}
	})

	t.Run("override failure surfaces on banner without reopening modal", func(t *testing.T) {
		m, _ := newDeleteOverrideModel(t, []string{protocol.CapDeleteWorktreeOverride}, unverifiedErr, errors.New("nested git repo"))
		next, _ := m.Update(deleteDoneMsg{id: "ep/s1", err: unverifiedErr})
		m = next.(rootModel)
		next, cmd := m.Update(tea.KeyPressMsg{Code: 'd', Text: "d"})
		m = next.(rootModel)
		next, _ = m.Update(cmd())
		m = next.(rootModel)
		if m.deleteWarning != nil {
			t.Fatal("modal reopened after override failure")
		}
		if !strings.Contains(m.general.bannerText, "nested git repo") {
			t.Fatalf("banner = %q, want override failure text", m.general.bannerText)
		}
	})

	t.Run("connection loss blocks override keys but allows cancel", func(t *testing.T) {
		m, c := newDeleteOverrideModel(t, []string{protocol.CapDeleteWorktreeOverride}, unverifiedErr, nil)
		next, _ := m.Update(deleteDoneMsg{id: "ep/s1", err: unverifiedErr})
		m = next.(rootModel)
		m.connectionLost = true
		next, cmd := m.Update(tea.KeyPressMsg{Code: 'd', Text: "d"})
		m = next.(rootModel)
		if m.deleteWarning == nil || cmd != nil || len(c.overrideCalls) != 0 {
			t.Fatal("override mutated while disconnected")
		}
		next, _ = m.Update(tea.KeyPressMsg{Code: tea.KeyEsc})
		m = next.(rootModel)
		if m.deleteWarning != nil {
			t.Fatal("Esc failed to dismiss warning while disconnected")
		}
	})

	t.Run("compact viewport requires reading before k or d", func(t *testing.T) {
		m, c := newDeleteOverrideModel(t, []string{protocol.CapDeleteWorktreeOverride}, unverifiedErr, nil)
		resized, _ := m.Update(tea.WindowSizeMsg{Width: 32, Height: 8})
		m = resized.(rootModel)
		next, _ := m.Update(deleteDoneMsg{id: "ep/s1", err: unverifiedErr})
		m = next.(rootModel)
		// Before scrolling to end, k must be guarded.
		next, cmd := m.Update(tea.KeyPressMsg{Code: 'k', Text: "k"})
		m = next.(rootModel)
		if m.deleteWarning == nil || cmd != nil || len(c.overrideCalls) != 0 {
			t.Fatal("compact viewport allowed k before reading warning")
		}
		// Jump to end of reading, then k works.
		next, _ = m.Update(tea.KeyPressMsg{Code: tea.KeyEnd})
		m = next.(rootModel)
		next, cmd = m.Update(tea.KeyPressMsg{Code: 'k', Text: "k"})
		m = next.(rootModel)
		if m.deleteWarning != nil || cmd == nil {
			t.Fatal("compact viewport blocked k after scrolling to end")
		}
	})
}
