package mobile

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

type rpcFrame struct {
	ID     int
	Method string
	Params json.RawMessage
	Result json.RawMessage
	Error  json.RawMessage
}

func nextFrame(t *testing.T, frames inbox) rpcFrame {
	t.Helper()
	select {
	case raw := <-frames:
		var f rpcFrame
		if err := json.Unmarshal([]byte(raw), &f); err != nil {
			t.Fatal(err)
		}
		if len(f.Error) > 0 {
			t.Fatalf("kernel error: %s", f.Error)
		}
		return f
	case <-time.After(10 * time.Second):
		t.Fatal("timed out waiting for kernel")
		return rpcFrame{}
	}
}

func call(t *testing.T, k *Kernel, frames inbox, method string, params any) json.RawMessage {
	t.Helper()
	msg, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": 17, "method": method, "params": params})
	if err := k.Send(string(msg)); err != nil {
		t.Fatal(err)
	}
	for {
		f := nextFrame(t, frames)
		if f.ID == 17 && f.Method == "" {
			return f.Result
		}
	}
}

// Hold the turn in its final notification after the host has received the frame.
type completionGate struct {
	inbox
	release <-chan struct{}
}

func (g completionGate) OnFrame(frame string) {
	g.inbox.OnFrame(frame)
	var f rpcFrame
	if json.Unmarshal([]byte(frame), &f) == nil && f.Method == "turn/completed" {
		<-g.release
	}
}

func TestLocalTurnAndSavedHistory(t *testing.T) {
	started, interrupted := make(chan struct{}), make(chan struct{})
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer mobile-token" {
			t.Error("configured credential missing")
		}
		w.Header().Set("Content-Type", "text/event-stream")
		request, err := io.ReadAll(r.Body)
		if err != nil {
			t.Error(err)
			return
		}
		if strings.Contains(string(request), "interrupt this request") {
			close(started)
			w.(http.Flusher).Flush()
			<-r.Context().Done()
			close(interrupted)
			return
		}
		if !strings.Contains(string(request), `"role":"tool"`) {
			args, _ := json.Marshal(map[string]string{"path": "mobile.txt", "content": "approved content"})
			tool := map[string]any{"index": 0, "id": "call1", "type": "function", "function": map[string]string{"name": "write_file", "arguments": string(args)}}
			chunk, _ := json.Marshal(map[string]any{"choices": []any{map[string]any{"finish_reason": "tool_calls", "delta": map[string]any{"tool_calls": []any{tool}}}}})
			fmt.Fprintf(w, "data: %s\n\ndata: [DONE]\n\n", chunk)
			return
		}
		_, _ = w.Write([]byte("data: {\"choices\":[{\"delta\":{\"content\":\"local response\"}}]}\n\ndata: [DONE]\n\n"))
	}))
	defer model.Close()
	home := filepath.Join(t.TempDir(), "private")
	cache := t.TempDir()
	work := t.TempDir()
	frames := make(inbox, 128)
	gate := make(chan struct{})
	release := sync.OnceFunc(func() { close(gate) })
	k, err := OpenWithCache(home, cache, "test", completionGate{frames, gate})
	if err != nil {
		t.Fatal(err)
	}
	defer k.Close()
	defer release()
	var p struct{ ID int }
	if err = json.Unmarshal(call(t, k, frames, "provider/create", map[string]any{"name": "fixture", "apiProtocol": "chat-completions", "type": "openai-compatible", "baseUrl": model.URL, "apiKey": "mobile-token", "models": []string{"fixture"}, "enabled": true}), &p); err != nil {
		t.Fatal(err)
	}
	var session struct{ SessionID string }
	if err = json.Unmarshal(call(t, k, frames, "session/start", map[string]any{"workdir": work, "model": map[string]any{"providerId": p.ID, "model": "fixture"}, "protectedPaths": []string{home}, "approvalPolicy": "always", "enabledBuiltins": []string{"read_file", "write_file", "list_dir", "current_time"}}), &session); err != nil {
		t.Fatal(err)
	}
	call(t, k, frames, "turn/start", map[string]any{"sessionId": session.SessionID, "requestId": "phone-1", "text": "hello"})
	for {
		f := nextFrame(t, frames)
		if f.Method == "approval/request" {
			if _, err := os.Stat(filepath.Join(work, "mobile.txt")); !os.IsNotExist(err) {
				t.Fatal("file written before approval")
			}
			var snapshot struct {
				TurnID           string
				Items, LiveItems []struct{ Kind, RequestID, CallID string }
				Approvals        []rpcFrame
			}
			raw := call(t, k, frames, "session/snapshot", map[string]string{"sessionId": session.SessionID})
			if err := json.Unmarshal(raw, &snapshot); err != nil {
				t.Fatal(err)
			}
			if snapshot.TurnID == "" || len(snapshot.Approvals) != 1 || snapshot.Approvals[0].ID != f.ID {
				t.Fatalf("pending approval not recovered: %s", raw)
			}
			prompts, tools := 0, 0
			for _, item := range append(snapshot.Items, snapshot.LiveItems...) {
				if item.RequestID == "phone-1" {
					prompts++
				}
				if item.CallID == "call1" {
					tools++
				}
			}
			if prompts != 1 || tools != 1 {
				t.Fatalf("snapshot duplicated or lost the prompt or tool: %s", raw)
			}
			response, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": f.ID, "result": map[string]any{"approved": true, "scope": "once"}})
			if err := k.Send(string(response)); err != nil {
				t.Fatal(err)
			}
		}
		if f.Method == "turn/completed" {
			if strings.Contains(string(f.Params), `"error":`) {
				t.Fatalf("turn failed: %s", f.Params)
			}
			break
		}
	}
	checkScratch := func(want int) {
		t.Helper()
		dirs, err := filepath.Glob(filepath.Join(cache, "sessions", "aiclaw-session-*"))
		if err != nil || len(dirs) != want {
			t.Fatalf("session scratch directories = %v, want %d: %v", dirs, want, err)
		}
	}
	checkScratch(1)
	content, err := os.ReadFile(filepath.Join(work, "mobile.txt"))
	if err != nil || string(content) != "approved content" {
		t.Fatalf("local tool did not complete: %v", err)
	}
	closed := make(chan struct{})
	go func() {
		k.Close()
		close(closed)
	}()
	select {
	case <-closed:
		t.Fatal("kernel closed before the active turn released its scratch directory")
	case <-time.After(100 * time.Millisecond):
	}
	checkScratch(1)
	release()
	select {
	case <-closed:
	case <-time.After(10 * time.Second):
		t.Fatal("kernel did not close after the turn finished")
	}
	checkScratch(0)
	k, err = OpenWithCache(home, cache, "test", frames)
	if err != nil {
		t.Fatal(err)
	}
	defer k.Close()
	call(t, k, frames, "session/resume", map[string]string{"sessionId": session.SessionID})
	history := call(t, k, frames, "session/history", map[string]string{"sessionId": session.SessionID})
	if !strings.Contains(string(history), "preparationMs") || strings.Count(string(history), "firstByteMs") != 2 {
		t.Fatal("model preparation or first-byte timing was not saved, including the tool-only response", string(history))
	}
	if !strings.Contains(string(history), "local response") {
		t.Fatal("missing persisted answer", string(history))
	}
	call(t, k, frames, "turn/start", map[string]any{"sessionId": session.SessionID, "text": "interrupt this request", "requestId": "phone-2"})
	select {
	case <-started:
		checkScratch(1)
	case <-time.After(10 * time.Second):
		t.Fatal("model request never started")
	}
	call(t, k, frames, "turn/interrupt", map[string]string{"sessionId": session.SessionID})
	select {
	case <-interrupted:
	case <-time.After(10 * time.Second):
		t.Fatal("interrupt did not cancel the upstream request")
	}
}
