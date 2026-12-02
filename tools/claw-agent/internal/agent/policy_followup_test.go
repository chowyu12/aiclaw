package agent

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/protocol"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/tools"
)

func (s *Session) turnEnv(turnID string, emitter Emitter) *tools.Env {
	return s.toolEnv(turnID, emitter, s.admitTurnPolicy())
}

func TestRelaxationDuringInputPreparationWaitsForNextTurn(t *testing.T) {
	s := newTestSession(t, &fakeModel{}, protocol.ApprovalAlways)
	policy := s.admitTurnPolicy()
	if err := s.ConfigureApproval(context.Background(), protocol.ApprovalBypass); err != nil {
		t.Fatal(err)
	}
	env := s.toolEnv("running", &recordingEmitter{}, policy)
	if env.LivePolicy() != protocol.ApprovalAlways || s.turnEnv("next", &recordingEmitter{}).Policy != protocol.ApprovalBypass {
		t.Fatal("relaxed permissions before the next turn")
	}
}

func TestPolicyUpdateTightensAdmittedTurnAndPersists(t *testing.T) {
	s := newTestSession(t, &fakeModel{}, protocol.ApprovalBypass)
	db := persistTestSession(t, s)
	previous := s.turnEnv("running", &recordingEmitter{})
	if err := s.ConfigureApproval(context.Background(), protocol.ApprovalAlways); err != nil {
		t.Fatal(err)
	}
	if previous.LivePolicy() != protocol.ApprovalAlways || s.turnEnv("queued", &recordingEmitter{}).Policy != protocol.ApprovalAlways {
		t.Fatal("stricter policy did not reach current and next turn")
	}
	record, err := db.Load(context.Background(), s.ID)
	if err != nil {
		t.Fatal(err)
	}
	var config protocol.SessionStartParams
	_ = json.Unmarshal(record.Config, &config)
	if config.ApprovalPolicy != protocol.ApprovalAlways || s.applied.ApprovalPolicy != protocol.ApprovalAlways {
		t.Fatal("policy not checkpointed")
	}
	if err := s.ConfigureApproval(context.Background(), "invalid"); err == nil {
		t.Fatal("invalid policy accepted")
	}
	if err := db.Close(); err != nil {
		t.Fatal(err)
	}
	if err := s.ConfigureApproval(context.Background(), protocol.ApprovalBypass); err == nil {
		t.Fatal("failed save acknowledged")
	}
	if s.turnEnv("later", &recordingEmitter{}).Policy != protocol.ApprovalAlways {
		t.Fatal("failed update changed policy")
	}
}

func TestCodeModeBatchRechecksPolicyBetweenWrites(t *testing.T) {
	ctx := context.Background()
	emitter := &recordingEmitter{}
	s := newTestSession(t, &fakeModel{}, protocol.ApprovalBypass)
	s.installCodeMode()
	env := s.turnEnv("running", emitter)
	// Change policy after the first nested write but before the next one starts.
	env.WriteFile = func(ctx context.Context, path string, data, _ []byte) error {
		if err := os.WriteFile(path, data, 0600); err != nil {
			return err
		}
		if err := s.ConfigureApproval(ctx, protocol.ApprovalAlways); err != nil {
			return err
		}
		return s.ConfigureApproval(ctx, protocol.ApprovalBypass)
	}
	tool, _ := s.registry.Get("exec")
	args, _ := json.Marshal(map[string]string{"code": `await tools.write_file({path:"first.txt",content:"saved"}); try {await tools.write_file({path:"second.txt",content:"blocked"});} catch {return "denied";}`})
	result, err := tool.Handler(ctx, args, env)
	if err != nil || !strings.Contains(result, "denied") || len(emitter.approvals) != 1 {
		t.Fatalf("batch result %q, err %v, approvals %d", result, err, len(emitter.approvals))
	}
	if data, err := os.ReadFile(filepath.Join(env.Workspace, "first.txt")); err != nil || string(data) != "saved" {
		t.Fatal("first write missing")
	}
	if _, err := os.Stat(filepath.Join(env.Workspace, "second.txt")); !errors.Is(err, os.ErrNotExist) {
		t.Fatal("second write was not blocked")
	}
	if s.turnEnv("next", emitter).Policy != protocol.ApprovalBypass {
		t.Fatal("next turn did not adopt relaxed policy")
	}
}
