package mobile

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

type inbox chan string

func (r inbox) OnFrame(frame string) { r <- frame }

func TestRestartKernel(t *testing.T) {
	dir := t.TempDir()
	for i := 0; i < 2; i++ {
		frames := make(inbox, 4)
		k, err := Open(dir, "test", frames)
		if err != nil {
			t.Fatal(err)
		}
		if err := k.Send(`{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}`); err != nil {
			t.Fatal(err)
		}
		select {
		case frame := <-frames:
			var r struct{ Result struct{ Version string } }
			if json.Unmarshal([]byte(frame), &r) != nil || r.Result.Version != "test" {
				t.Fatalf("unexpected frame: %s", frame)
			}
		case <-time.After(10 * time.Second):
			t.Fatal("kernel did not respond")
		}
		k.Close()
		if err := k.Send("{}"); err == nil {
			t.Fatal("closed kernel accepted input")
		}
	}
}

func TestMobileMailAndSessionMounts(t *testing.T) {
	dir := t.TempDir()
	frames := make(inbox, 32)
	k, err := Open(dir, "test", frames)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { k.Close() }()
	rpc := func(method string, params any) map[string]any {
		t.Helper()
		b, err := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
		if err != nil {
			t.Fatal(err)
		}
		if err := k.Send(string(b)); err != nil {
			t.Fatal(err)
		}
		for {
			select {
			case out := <-frames:
				var f struct {
					ID     int
					Error  any
					Result map[string]any
				}
				if err := json.Unmarshal([]byte(out), &f); err != nil {
					t.Fatal(err)
				}
				if f.ID != 1 {
					continue
				}
				if f.Error != nil {
					t.Fatalf("%s: %v", method, f.Error)
				}
				if strings.Contains(out, "fixture-pass") {
					t.Fatal("secret returned to host")
				}
				return f.Result
			case <-time.After(10 * time.Second):
				t.Fatalf("no reply for %s", method)
			}
		}
	}
	for _, address := range []string{"personal@example.com", "work@example.com"} {
		rpc("mobile/mail/save", map[string]string{"Address": address, "Password": "fixture-pass"})
	}
	rpc("mobile/mail/select", map[string]string{"Address": "work@example.com"})
	k.Close()
	k, err = Open(dir, "test", frames)
	if err != nil {
		t.Fatal(err)
	}
	state := rpc("mobile/mail/list", nil)
	if state["selected"] != "work@example.com" || len(state["accounts"].([]any)) != 2 {
		t.Fatal(state)
	}
	skill := t.TempDir()
	if err := os.WriteFile(filepath.Join(skill, "SKILL.md"), []byte("---\nname: summarize\ndescription: summarize a document\n---\nUse headings."), 0600); err != nil {
		t.Fatal(err)
	}
	provider := rpc("provider/create", map[string]any{"name": "Fixture", "type": "openai-compatible", "baseUrl": "https://example.test/v1", "apiKey": "fixture-key", "models": []string{"fixture"}, "enabled": true})
	params := map[string]any{"model": map[string]any{"model": "fixture", "providerId": provider["id"]}, "workdir": t.TempDir(), "skillDirs": []string{skill}, "enableAttachments": true, "enableEmail": true, "roles": map[string]any{"image": map[string]any{"providerId": 1, "model": "fixture-image"}}}
	result := rpc("session/start", params)
	defs := fmt.Sprint(result["tools"])
	for _, tool := range []string{"email_list", "email_send", "generate_image", "read_attachment", "load_skill"} {
		if !strings.Contains(defs, tool) {
			t.Errorf("missing %s: %s", tool, defs)
		}
	}
	params["codeMode"] = true
	result = rpc("session/start", params)
	if !strings.Contains(fmt.Sprint(result["tools"]), "exec") {
		t.Fatal(result)
	}
}
