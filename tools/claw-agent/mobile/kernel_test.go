package mobile

import (
	"encoding/json"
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
