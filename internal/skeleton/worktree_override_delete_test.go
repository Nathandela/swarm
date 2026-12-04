package skeleton

import (
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/Nathandela/swarm/internal/daemon"
	"github.com/Nathandela/swarm/internal/persist"
	"github.com/Nathandela/swarm/internal/protocol"
	"github.com/Nathandela/swarm/internal/status"
	"github.com/Nathandela/swarm/internal/worktree"
)

func runGitForDeleteTest(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", args...)
	cmd.Dir = dir
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %s: %v\n%s", strings.Join(args, " "), err, out)
	}
	return strings.TrimSpace(string(out))
}

func makeLegacyDiscussionWithSwitchedBranch(t *testing.T, repo, rootID, curID, slug string, stripReflog bool) (string, persist.Meta, persist.Meta) {
	t.Helper()
	wt := filepath.Join(repo, ".swarm", "worktrees", slug)
	if err := os.MkdirAll(filepath.Dir(wt), 0o755); err != nil {
		t.Fatal(err)
	}
	runGitForDeleteTest(t, repo, "worktree", "add", "-qb", "swarm/"+slug+"-"+rootID, wt, "HEAD")
	runGitForDeleteTest(t, wt, "checkout", "-qb", "perf/pg-teardown")
	if stripReflog {
		admin := runGitForDeleteTest(t, wt, "rev-parse", "--absolute-git-dir")
		if err := os.Remove(filepath.Join(admin, "logs", "HEAD")); err != nil {
			t.Fatal(err)
		}
	}
	now := time.Now()
	root := persist.Meta{
		ID:             rootID,
		AgentType:      "claude",
		Name:           "FII - pg teardown",
		Cwd:            repo,
		AgentCwd:       wt,
		ConversationID: "conv-" + rootID,
		CreatedAt:      now.Add(-time.Hour),
		LaunchOptions:  map[string]string{protocol.OptionWorktree: "true"},
		Status:         status.Status{Process: status.ProcessLost, Turn: status.TurnIdle},
	}
	current := persist.Meta{
		ID:             curID,
		AgentType:      "claude",
		Name:           "FII - pg teardown",
		Cwd:            wt,
		ConversationID: "conv-" + rootID,
		CreatedAt:      now,
		ResumedFrom:    rootID,
		LaunchOptions:  map[string]string{protocol.OptionResumeFrom: "ep/" + rootID},
		Status:         status.Status{Process: status.ProcessExited, Turn: status.TurnIdle},
	}
	return wt, root, current
}

func TestDeleteDiscussionLegacyWorktreeAutoProofAndOverrideModes(t *testing.T) {
	t.Run("legacy checkout with switched branch and intact reflog deletes automatically", func(t *testing.T) {
		repo := newAgentCwdGitRepo(t)
		wt, root, current := makeLegacyDiscussionWithSwitchedBranch(t, repo, "zgeynj57gmejfsfw", "eky6njlcxhzyqh36", "fii-hotfix", false)
		api := continuityAPIWithConfig(t, func(cfg *daemon.Config) {
			cfg.PreDelete = preDeleteWorktree
			cfg.PreDeleteWithPolicy = preDeleteWorktreeWithPolicy
		}, root, current)

		if err := api.Delete(current.ID); err != nil {
			t.Fatalf("Delete failed on legacy worktree with intact reflog: %v", err)
		}
		if _, err := os.Stat(wt); !os.IsNotExist(err) {
			t.Fatalf("worktree %q still exists after auto-proved delete: %v", wt, err)
		}
		if len(api.List()) != 0 {
			t.Fatalf("remaining sessions = %v, want empty", api.List())
		}
	})

	t.Run("unverified legacy checkout refuses by default and succeeds with keep override", func(t *testing.T) {
		repo := newAgentCwdGitRepo(t)
		wt, root, current := makeLegacyDiscussionWithSwitchedBranch(t, repo, "legacykeep111111", "curkeep222222222", "fii-keep", true)
		if err := os.WriteFile(filepath.Join(wt, "notes.txt"), []byte("preserve"), 0o600); err != nil {
			t.Fatal(err)
		}
		api := continuityAPIWithConfig(t, func(cfg *daemon.Config) {
			cfg.PreDelete = preDeleteWorktree
			cfg.PreDeleteWithPolicy = preDeleteWorktreeWithPolicy
		}, root, current)

		err := api.Delete(current.ID)
		if !errors.Is(err, worktree.ErrOwnershipUnverified) {
			t.Fatalf("default Delete error = %v, want worktree.ErrOwnershipUnverified", err)
		}
		if len(api.List()) != 2 {
			t.Fatalf("failed default delete dropped attempts: %d", len(api.List()))
		}

		if err := api.DeleteWithWorktreePolicy(current.ID, protocol.DeleteWorktreeKeep); err != nil {
			t.Fatalf("DeleteWithWorktreePolicy(keep) failed: %v", err)
		}
		if len(api.List()) != 0 {
			t.Fatalf("remaining sessions after keep = %v, want empty", api.List())
		}
		got, err := os.ReadFile(filepath.Join(wt, "notes.txt"))
		if err != nil || string(got) != "preserve" {
			t.Fatalf("kept worktree file = (%q, %v), want preserve", got, err)
		}
	})

	t.Run("unverified legacy checkout succeeds with force override and removes worktree", func(t *testing.T) {
		repo := newAgentCwdGitRepo(t)
		wt, root, current := makeLegacyDiscussionWithSwitchedBranch(t, repo, "legacyforce11111", "curforce22222222", "fii-force", true)
		api := continuityAPIWithConfig(t, func(cfg *daemon.Config) {
			cfg.PreDelete = preDeleteWorktree
			cfg.PreDeleteWithPolicy = preDeleteWorktreeWithPolicy
		}, root, current)

		if err := api.Delete(current.ID); !errors.Is(err, worktree.ErrOwnershipUnverified) {
			t.Fatalf("default Delete error = %v, want ErrOwnershipUnverified", err)
		}
		if err := api.DeleteWithWorktreePolicy(current.ID, protocol.DeleteWorktreeForce); err != nil {
			t.Fatalf("DeleteWithWorktreePolicy(force) failed: %v", err)
		}
		if len(api.List()) != 0 {
			t.Fatalf("remaining sessions after force = %v, want empty", api.List())
		}
		if _, err := os.Stat(wt); !os.IsNotExist(err) {
			t.Fatalf("worktree %q still exists after force override: %v", wt, err)
		}
	})

	t.Run("force override still refuses when another session shares the worktree", func(t *testing.T) {
		repo := newAgentCwdGitRepo(t)
		wt, root, current := makeLegacyDiscussionWithSwitchedBranch(t, repo, "legacyshared1111", "curshared2222222", "fii-shared", true)
		bystander := persist.Meta{
			ID:        "bystander3333333",
			AgentType: "codex",
			Cwd:       wt,
			Status:    status.Status{Process: status.ProcessExited, Turn: status.TurnIdle},
		}
		api := continuityAPIWithConfig(t, func(cfg *daemon.Config) {
			cfg.PreDelete = preDeleteWorktree
			cfg.PreDeleteWithPolicy = preDeleteWorktreeWithPolicy
		}, root, current, bystander)

		err := api.DeleteWithWorktreePolicy(current.ID, protocol.DeleteWorktreeForce)
		if err == nil || !strings.Contains(err.Error(), "still used by session") {
			t.Fatalf("force override on shared worktree = %v, want shared-workspace refusal", err)
		}
		if _, statErr := os.Stat(wt); statErr != nil {
			t.Fatalf("shared worktree was removed: %v", statErr)
		}
	})
}
