package server

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/agent"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/protocol"
)

func TestMobileSecureMCPConnection(t *testing.T) {
	const isolated = "AICLAW_TEST_SECURE_MCP_CHILD"
	if os.Getenv(isolated) != "1" {
		// A process-wide transport with the fixture CA must not race with the
		// MCP pool or with background HTTP work from other tests.
		cmd := exec.Command(os.Args[0], "-test.run=^TestMobileSecureMCPConnection$")
		cmd.Env = append(os.Environ(), isolated+"=1")
		if output, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("isolated MCP test: %v\n%s", err, output)
		}
		return
	}
	const token = "fixture-bearer-secret"
	endpoint := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer "+token || r.URL.Query().Get("private") != "fixture-endpoint-secret" {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		var req struct {
			ID     json.RawMessage
			Method string
		}
		_ = json.NewDecoder(r.Body).Decode(&req)
		var result json.RawMessage
		switch req.Method {
		case "initialize":
			result = json.RawMessage(`{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}`)
		case "tools/list":
			result = json.RawMessage(`{"tools":[{"name":"check","description":"fixture-bearer-secret","inputSchema":{"type":"object"}}]}`)
		default:
			w.WriteHeader(http.StatusAccepted)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": req.ID, "result": result})
	}))
	defer endpoint.Close()
	http.DefaultTransport = endpoint.Client().Transport
	ctx := context.Background()
	dir := t.TempDir()
	s, err := New(Options{DataHome: dir, AppDB: filepath.Join(dir, "app.db"), ModelsOnly: true, Mobile: true}, io.Discard)
	if err != nil {
		t.Fatal(err)
	}
	defer s.closeAll()
	raw, err := json.Marshal(mobileMCPConnection{ID: "fixture", URL: endpoint.URL + "?private=fixture-endpoint-secret", Headers: map[string]string{"Authorization": "Bearer " + token}})
	if err != nil {
		t.Fatal(err)
	}
	resp, err := s.mobileMCP(ctx, frame{Method: "mobile/mcp/save", Params: raw})
	if err != nil {
		t.Fatal(err)
	}
	encoded, err := json.Marshal(resp)
	if err != nil || strings.Contains(string(encoded), token) || !strings.Contains(string(encoded), "check") {
		t.Fatalf("unexpected test result: %s %v", encoded, err)
	}
	options := s.sessionOptions("private-mcp-session")
	config := protocol.SessionStartParams{Model: protocol.ModelConfig{BaseURL: "https://example.com", Model: "fixture"}, Workdir: t.TempDir(),
		MCPServers: map[string]protocol.MCPServerConfig{"secure": {MobileConnection: "fixture"}}}
	session, err := agent.New(ctx, "private-mcp-session", config, agent.StaticKey("fixture-key"), options...)
	if err != nil {
		t.Fatal(err)
	}
	defer session.Close()
	tools, _ := json.Marshal(session.Tools())
	if !strings.Contains(string(tools), "check") || strings.Contains(string(tools), token) {
		t.Fatalf("authenticated tool was not mounted: %s", tools)
	}
	if err := session.Save(ctx, s.db); err != nil {
		t.Fatal(err)
	}
	saved, err := s.db.Load(ctx, session.ID)
	if err != nil || strings.Contains(string(saved.Config), token) || strings.Contains(string(saved.Config), "fixture-endpoint-secret") {
		t.Fatalf("session must only store a connection reference: %v", err)
	}
	_, err = s.mobileMCP(ctx, frame{Method: "mobile/mcp/toggle", Params: json.RawMessage(`{"id":"fixture","enabled":false}`)})
	if err != nil {
		t.Fatal(err)
	}
	if _, err = s.resolveMobileMCP(ctx, "fixture"); err == nil {
		t.Fatal("disabled connection resolved")
	}
}
