// Package mobile embeds the AIClaw kernel in an application process. Its public
// API uses types supported by gomobile for Android and Apple bindings.
package mobile

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"os"
	"path/filepath"
	"sync"

	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/server"
)

// Receiver accepts one JSON-RPC frame at a time. The native host should enqueue
// frames for its UI and return immediately. Calls are serialized by the server.
type Receiver interface {
	OnFrame(frame string)
}

type output struct{ receiver Receiver }

func (o output) Write(p []byte) (int, error) {
	o.receiver.OnFrame(string(p))
	return len(p), nil
}

// Kernel owns a running server and its mobile-private database connections.
type Kernel struct {
	input  *io.PipeWriter
	cancel context.CancelFunc
	done   chan struct{}
	once   sync.Once
}

// Open starts a kernel in a directory supplied by the mobile OS.
func Open(dataDir, version string, receiver Receiver) (*Kernel, error) {
	return OpenWithCache(dataDir, filepath.Join(filepath.Dir(dataDir), filepath.Base(dataDir)+"-cache"), version, receiver)
}

// OpenWithCache uses the native application's cache directory for temporary session files.
func OpenWithCache(dataDir, cacheDir, version string, receiver Receiver) (*Kernel, error) {
	if receiver == nil || !filepath.IsAbs(dataDir) || !filepath.IsAbs(cacheDir) {
		return nil, errors.New("absolute app data and cache directories and frame receiver required")
	}
	if err := os.MkdirAll(dataDir, 0700); err != nil {
		return nil, err
	}
	scratchRoot := filepath.Join(cacheDir, "sessions")
	if err := os.MkdirAll(scratchRoot, 0700); err != nil {
		return nil, err
	}
	srv, err := server.New(server.Options{
		Version: version, DataHome: dataDir, AppDB: filepath.Join(dataDir, "aiclaw.db"), ModelsOnly: true, Mobile: true,
		ScratchRoot: scratchRoot, ProtectedPaths: []string{dataDir},
	}, output{receiver})
	if err != nil {
		return nil, err
	}
	reader, writer := io.Pipe()
	ctx, cancel := context.WithCancel(context.Background())
	k := &Kernel{input: writer, cancel: cancel, done: make(chan struct{})}
	go func() {
		defer close(k.done)
		defer reader.Close()
		_ = srv.Serve(ctx, reader)
	}()
	return k, nil
}

// Send submits a single JSON-RPC frame from the host.
func (k *Kernel) Send(frame string) error {
	var compact json.RawMessage
	if err := json.Unmarshal([]byte(frame), &compact); err != nil {
		return err
	}
	line, err := json.Marshal(compact)
	if err != nil {
		return err
	}
	if len(line) >= 16*1024*1024 {
		return errors.New("frame too large")
	}
	_, err = k.input.Write(append(line, '\n'))
	return err
}

// Close interrupts active work and waits for session scratch cleanup and database closure.
func (k *Kernel) Close() {
	k.once.Do(func() {
		k.cancel()
		_ = k.input.Close()
		<-k.done
	})
}
