package protocol

import (
	"errors"
	"fmt"
	"slices"
	"testing"

	"github.com/Nathandela/swarm/internal/daemon"
)

type worktreeOverrideStub struct {
	*stubDaemon
	deleteErr         error
	overrideErr       error
	overrideCalls     []struct{ id, policy string }
	defaultDeleteCall int
}

func (s *worktreeOverrideStub) Delete(id string) error {
	s.defaultDeleteCall++
	if s.deleteErr != nil {
		return s.deleteErr
	}
	return s.stubDaemon.Delete(id)
}

func (s *worktreeOverrideStub) DeleteWithWorktreePolicy(id, policy string) error {
	s.overrideCalls = append(s.overrideCalls, struct{ id, policy string }{id: id, policy: policy})
	if s.overrideErr != nil {
		return s.overrideErr
	}
	return s.stubDaemon.Delete(id)
}

func TestDeleteWorktreeOverrideCapabilityAndRefusalCode(t *testing.T) {
	t.Run("owner advertises cap only when backend supports override", func(t *testing.T) {
		sockNo := tmpSock(t)
		srvNo, err := Serve(newStubDaemon(), sockNo)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = srvNo.Close() })
		cNo := dialClient(t, sockNo, []string{CapDeleteWorktreeOverride})
		if slices.Contains(cNo.Capabilities(), CapDeleteWorktreeOverride) {
			t.Fatalf("server without WorktreeOverrideDeleter advertised %q", CapDeleteWorktreeOverride)
		}
		if err := cNo.DeleteWithWorktreePolicy(cNo.EndpointID()+"/s1", DeleteWorktreeKeep); err == nil {
			t.Fatal("client allowed override against daemon without capability")
		}

		stub := &worktreeOverrideStub{stubDaemon: newStubDaemon()}
		sockYes := tmpSock(t)
		srvYes, err := Serve(stub, sockYes)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = srvYes.Close() })
		cYes := dialClient(t, sockYes, []string{CapDeleteWorktreeOverride})
		if !slices.Contains(cYes.Capabilities(), CapDeleteWorktreeOverride) {
			t.Fatalf("owner server with WorktreeOverrideDeleter did not advertise %q", CapDeleteWorktreeOverride)
		}
	})

	t.Run("unverified ownership returns stable code and unwraps client-side", func(t *testing.T) {
		stub := &worktreeOverrideStub{
			stubDaemon: newStubDaemon(),
			deleteErr:  fmt.Errorf("attempt \"s1\": %w %q", daemon.ErrWorktreeOwnershipUnverified, "/repo/.swarm/worktrees/old"),
		}
		sock := tmpSock(t)
		srv, err := Serve(stub, sock)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = srv.Close() })

		c := dialClient(t, sock, []string{CapDeleteWorktreeOverride})
		err = c.Delete(c.EndpointID() + "/s1")
		if !errors.Is(err, ErrWorktreeOwnershipUnverified) {
			t.Fatalf("Delete error = %v, want ErrWorktreeOwnershipUnverified", err)
		}
		if err := c.DeleteWithWorktreePolicy(c.EndpointID()+"/s1", DeleteWorktreeKeep); err != nil {
			t.Fatalf("DeleteWithWorktreePolicy(keep) = %v", err)
		}
		if err := c.DeleteWithWorktreePolicy(c.EndpointID()+"/s1", DeleteWorktreeForce); err != nil {
			t.Fatalf("DeleteWithWorktreePolicy(force) = %v", err)
		}
		if len(stub.overrideCalls) != 2 ||
			stub.overrideCalls[0].policy != DeleteWorktreeKeep ||
			stub.overrideCalls[1].policy != DeleteWorktreeForce {
			t.Fatalf("overrideCalls = %+v, want [keep force]", stub.overrideCalls)
		}
	})

	t.Run("owner gates require capability and valid policy", func(t *testing.T) {
		stub := &worktreeOverrideStub{stubDaemon: newStubDaemon()}
		sock := tmpSock(t)
		srv, err := Serve(stub, sock)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = srv.Close() })

		rcNoCap := rawDial(t, sock)
		hello := rcNoCap.hello(Version, nil)
		rcNoCap.writeControl(Control{
			Op:             OpDelete,
			EndpointID:     hello.EndpointID,
			SessionID:      hello.EndpointID + "/s1",
			DeleteWorktree: DeleteWorktreeKeep,
		})
		if got := rcNoCap.readControl(); got.Op != OpError || got.ErrorCode != CodeCapabilityRefused {
			t.Fatalf("without cap: got op=%q code=%q, want error/%q", got.Op, got.ErrorCode, CodeCapabilityRefused)
		}

		rcCap := rawDial(t, sock)
		helloCap := rcCap.hello(Version, []string{CapDeleteWorktreeOverride})
		rcCap.writeControl(Control{
			Op:             OpDelete,
			EndpointID:     helloCap.EndpointID,
			SessionID:      helloCap.EndpointID + "/s1",
			DeleteWorktree: "bogus",
		})
		if got := rcCap.readControl(); got.Op != OpError || got.ErrorCode != CodeInvalidField {
			t.Fatalf("invalid policy: got op=%q code=%q, want error/%q", got.Op, got.ErrorCode, CodeInvalidField)
		}
		if len(stub.overrideCalls) != 0 {
			t.Fatalf("refused requests invoked backend: %+v", stub.overrideCalls)
		}
	})

	t.Run("remote tier never advertises or accepts delete_worktree", func(t *testing.T) {
		stub := &worktreeOverrideStub{stubDaemon: newStubDaemon()}
		rc := rawDial(t, serveRemoteAPI(t, stub))
		hello := rc.hello(Version, []string{CapRemoteGateway, CapDeleteWorktreeOverride})
		if slices.Contains(hello.Capabilities, CapDeleteWorktreeOverride) {
			t.Fatalf("remote tier advertised owner-only %q: %v", CapDeleteWorktreeOverride, hello.Capabilities)
		}
		rc.writeControl(Control{
			Op:             OpDelete,
			EndpointID:     hello.EndpointID,
			SessionID:      hello.EndpointID + "/s1",
			DeleteWorktree: DeleteWorktreeForce,
		})
		if got := rc.readControl(); got.Op != OpError || got.ErrorCode != CodeNotAuthorized {
			t.Fatalf("remote delete_worktree: got op=%q code=%q, want error/%q", got.Op, got.ErrorCode, CodeNotAuthorized)
		}
		if len(stub.overrideCalls) != 0 {
			t.Fatalf("remote delete_worktree invoked backend: %+v", stub.overrideCalls)
		}
	})
}
