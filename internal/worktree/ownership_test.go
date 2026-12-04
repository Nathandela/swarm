package worktree

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func createLegacyWorktree(t *testing.T, repo, dirName, branch string) string {
	t.Helper()
	dir := worktreeDir(repo, dirName)
	if err := os.MkdirAll(filepath.Dir(dir), 0o755); err != nil {
		t.Fatal(err)
	}
	runGit(t, repo, "worktree", "add", "-qb", branch, dir, "HEAD")
	return dir
}

func TestRemoveLegacyCheckoutProvedByReflogAcrossBranchChanges(t *testing.T) {
	cases := []struct {
		name   string
		branch string
		id     string
		mutate func(t *testing.T, wt string)
	}{
		{
			name:   "checkout new branch after commits",
			branch: "swarm/fii-hotfix-sess1",
			id:     "sess1",
			mutate: func(t *testing.T, wt string) {
				runGit(t, wt, "commit", "--allow-empty", "-qm", "work on swarm branch")
				runGit(t, wt, "checkout", "-qb", "perf/parallel-teardown")
				runGit(t, wt, "checkout", "-qb", "fix/another-branch")
			},
		},
		{
			name:   "switch new branch",
			branch: "swarm/switch-case-sess2",
			id:     "sess2",
			mutate: func(t *testing.T, wt string) {
				runGit(t, wt, "switch", "-qc", "feat/switched")
			},
		},
		{
			name:   "detached HEAD",
			branch: "swarm/detach-case-sess3",
			id:     "sess3",
			mutate: func(t *testing.T, wt string) {
				runGit(t, wt, "checkout", "-q", "--detach", "HEAD")
			},
		},
		{
			name:   "branch rename",
			branch: "swarm/rename-case-sess4",
			id:     "sess4",
			mutate: func(t *testing.T, wt string) {
				runGit(t, wt, "branch", "-m", "feat/renamed-branch")
				runGit(t, wt, "checkout", "-qb", "feat/after-rename")
			},
		},
		{
			name:   "id-only branch switched",
			branch: "swarm/sess5",
			id:     "sess5",
			mutate: func(t *testing.T, wt string) {
				runGit(t, wt, "checkout", "-qb", "feat/id-only")
			},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			repo := newGitRepo(t)
			wt := createLegacyWorktree(t, repo, tc.id, tc.branch)
			tc.mutate(t, wt)

			if err := RemoveAt(repo, wt, tc.id); err != nil {
				t.Fatalf("RemoveAt(%s) failed for legacy checkout with intact reflog: %v", tc.name, err)
			}
			if _, err := os.Stat(wt); !os.IsNotExist(err) {
				t.Fatalf("worktree %q still exists after RemoveAt: %v", wt, err)
			}
			if worktreeListed(t, repo, wt) {
				t.Fatalf("worktree %q still registered after RemoveAt", wt)
			}
		})
	}
}

func TestRemoveLegacyUnverifiedRefusesByDefaultAndAllowsExplicitOverride(t *testing.T) {
	cases := []struct {
		name  string
		setup func(t *testing.T, repo string) (wt, id string)
	}{
		{
			name: "missing reflog after branch switch",
			setup: func(t *testing.T, repo string) (string, string) {
				wt := createLegacyWorktree(t, repo, "expired", "swarm/expired-sess1")
				runGit(t, wt, "checkout", "-qb", "feat/expired")
				admin, err := adminDir(wt)
				if err != nil {
					t.Fatal(err)
				}
				if err := os.Remove(filepath.Join(admin, "logs", "HEAD")); err != nil {
					t.Fatal(err)
				}
				return wt, "sess1"
			},
		},
		{
			name: "truncated reflog lacking zero creation OID",
			setup: func(t *testing.T, repo string) (string, string) {
				wt := createLegacyWorktree(t, repo, "truncated", "swarm/truncated-sess2")
				runGit(t, wt, "checkout", "-qb", "feat/truncated")
				admin, err := adminDir(wt)
				if err != nil {
					t.Fatal(err)
				}
				logPath := filepath.Join(admin, "logs", "HEAD")
				raw, err := os.ReadFile(logPath)
				if err != nil {
					t.Fatal(err)
				}
				lines := strings.Split(strings.TrimSpace(string(raw)), "\n")
				if len(lines) < 3 {
					t.Fatalf("expected at least 3 reflog lines, got %d", len(lines))
				}
				// Drop the creation line starting with 0000... so reflog is truncated.
				if err := os.WriteFile(logPath, []byte(strings.Join(lines[1:], "\n")+"\n"), 0o600); err != nil {
					t.Fatal(err)
				}
				return wt, "sess2"
			},
		},
		{
			name: "manually recreated on non-swarm branch then switched to swarm branch",
			setup: func(t *testing.T, repo string) (string, string) {
				// Create the swarm branch as a separate ref first so the manual
				// worktree can check it out after starting on a non-swarm branch.
				runGit(t, repo, "branch", "swarm/manual-sess3")
				wt := createLegacyWorktree(t, repo, "manual", "feat/manual-start")
				runGit(t, wt, "commit", "--allow-empty", "-qm", "checkout: moving from swarm/manual-sess3 to spoof")
				runGit(t, wt, "checkout", "-q", "swarm/manual-sess3")
				return wt, "sess3"
			},
		},
		{
			name: "orphan branch checkout",
			setup: func(t *testing.T, repo string) (string, string) {
				wt := createLegacyWorktree(t, repo, "orphan", "swarm/orphan-sess4")
				runGit(t, wt, "checkout", "-q", "--orphan", "feat/orphan")
				runGit(t, wt, "commit", "--allow-empty", "-qm", "orphan root")
				return wt, "sess4"
			},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			repo := newGitRepo(t)
			wt, id := tc.setup(t, repo)
			if err := os.WriteFile(filepath.Join(wt, "sentinel.txt"), []byte("keep"), 0o600); err != nil {
				t.Fatal(err)
			}

			err := RemoveAt(repo, wt, id)
			if !errors.Is(err, ErrOwnershipUnverified) {
				t.Fatalf("default RemoveAt error = %v, want ErrOwnershipUnverified", err)
			}
			if _, statErr := os.Stat(filepath.Join(wt, "sentinel.txt")); statErr != nil {
				t.Fatalf("worktree was modified after ErrOwnershipUnverified: %v", statErr)
			}

			if err := RemoveAt(repo, wt, id, RemoveOptions{AllowUnverifiedOwner: true}); err != nil {
				t.Fatalf("RemoveAt with AllowUnverifiedOwner failed: %v", err)
			}
			if _, statErr := os.Stat(wt); !os.IsNotExist(statErr) {
				t.Fatalf("worktree still exists after forced override: %v", statErr)
			}
		})
	}
}

func TestRemoveOverrideStillEnforcesHardSafetyGuards(t *testing.T) {
	t.Run("explicit owner marker for another session", func(t *testing.T) {
		repo := newGitRepo(t)
		wt, err := Create(repo, "owner-a", "shared", nil)
		if err != nil {
			t.Fatal(err)
		}
		err = RemoveAt(repo, wt, "owner-b", RemoveOptions{AllowUnverifiedOwner: true})
		if err == nil || errors.Is(err, ErrOwnershipUnverified) || !strings.Contains(err.Error(), "owned by another session") {
			t.Fatalf("override on another session's marker = %v, want owned-by-another refusal", err)
		}
		if _, statErr := os.Stat(wt); statErr != nil {
			t.Fatalf("other session worktree removed: %v", statErr)
		}
	})

	t.Run("legacy reflog proving another session", func(t *testing.T) {
		repo := newGitRepo(t)
		wt := createLegacyWorktree(t, repo, "other-legacy", "swarm/other-owner-a")
		runGit(t, wt, "checkout", "-qb", "feat/moved")
		err := RemoveAt(repo, wt, "owner-b", RemoveOptions{AllowUnverifiedOwner: true})
		if err == nil || errors.Is(err, ErrOwnershipUnverified) || !strings.Contains(err.Error(), "owned by another session") {
			t.Fatalf("override on another legacy session = %v, want owned-by-another refusal", err)
		}
		if _, statErr := os.Stat(wt); statErr != nil {
			t.Fatalf("other legacy worktree removed: %v", statErr)
		}
	})

	t.Run("unverified legacy checkout with nested git repo reports nested error first", func(t *testing.T) {
		repo := newGitRepo(t)
		wt := createLegacyWorktree(t, repo, "nested", "feat/manual")
		inner := filepath.Join(wt, ".scratch", "inner")
		runGit(t, repo, "init", "-q", inner)

		err := RemoveAt(repo, wt, "sess1")
		if err == nil || errors.Is(err, ErrOwnershipUnverified) || !strings.Contains(err.Error(), "contains another Git checkout") {
			t.Fatalf("default RemoveAt on nested repo = %v, want nested-checkout refusal (not ErrOwnershipUnverified)", err)
		}
		err = RemoveAt(repo, wt, "sess1", RemoveOptions{AllowUnverifiedOwner: true})
		if err == nil || !strings.Contains(err.Error(), "contains another Git checkout") {
			t.Fatalf("override RemoveAt on nested repo = %v, want nested-checkout refusal", err)
		}
	})
}

func TestReservedCheckoutBackfillsMissingOwnerMarker(t *testing.T) {
	repo := newGitRepo(t)
	wt, err := Create(repo, "rec123", "recover", nil)
	if err != nil {
		t.Fatal(err)
	}
	marker, err := ownerMarker(wt)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(marker); err != nil {
		t.Fatal(err)
	}

	recovered, err := ReservedCheckout(repo, "rec123", "recover")
	if err != nil || recovered != wt {
		t.Fatalf("ReservedCheckout = (%q, %v), want %q", recovered, err, wt)
	}
	owner, err := recordedOwner(wt)
	if err != nil || owner != "rec123" {
		t.Fatalf("recordedOwner after recovery = (%q, %v), want %q", owner, err, "rec123")
	}

	// Even after switching branches and removing the reflog, the backfilled
	// marker keeps removal verified automatically.
	runGit(t, wt, "checkout", "-qb", "feat/after-recovery")
	admin, err := adminDir(wt)
	if err != nil {
		t.Fatal(err)
	}
	_ = os.Remove(filepath.Join(admin, "logs", "HEAD"))
	if err := RemoveAt(repo, wt, "rec123"); err != nil {
		t.Fatalf("RemoveAt after marker backfill failed: %v", err)
	}
}
