package mobile

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
)

// Draft discovery must contact the configured endpoint without publishing a channel.
func TestDiscoverBeforeSave(t *testing.T) {
	upstream := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/v1/models" || r.Header.Get("Authorization") != "Bearer fixture" {
			t.Errorf("unexpected discovery request: %s", r.URL.Path)
			w.WriteHeader(403)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"data":[{"id":"one"},{"id":"two"}]}`))
	}))
	defer upstream.Close()
	original := http.DefaultTransport
	http.DefaultTransport = upstream.Client().Transport
	defer func() { http.DefaultTransport = original }()
	frames := make(inbox, 8)
	k, err := Open(t.TempDir(), "test", frames)
	if err != nil {
		t.Fatal(err)
	}
	defer k.Close()
	var catalog struct{ Models []string }
	if err := json.Unmarshal(call(t, k, frames, "provider/discover", map[string]string{"apiKey": "fixture", "baseUrl": upstream.URL + "/v1", "apiProtocol": "chat-completions"}), &catalog); err != nil || len(catalog.Models) != 2 {
		t.Fatalf("catalog: %v %v", catalog, err)
	}
	var list struct{ Providers []any }
	if err := json.Unmarshal(call(t, k, frames, "provider/list", nil), &list); err != nil || len(list.Providers) != 0 {
		t.Fatal("discovery modified saved channels")
	}
}
