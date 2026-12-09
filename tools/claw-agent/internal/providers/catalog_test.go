package providers

import (
	"context"
	"fmt"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"reflect"
	"testing"

	"github.com/chowyu12/aiclaw/internal/model"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/appdb"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/llm"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/protocol"
)

func TestLocalProviderCatalogAndConversationWithoutKey(t *testing.T) {
	ctx := context.Background()
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "" {
			t.Error("keyless local requests must not send Authorization")
		}
		switch r.URL.Path {
		case "/v1/models":
			fmt.Fprint(w, `{"data":[{"id":"qwen3:8b"}]}`)
		case "/v1/chat/completions":
			w.Header().Set("Content-Type", "text/event-stream")
			fmt.Fprint(w, "data: {\"choices\":[{\"delta\":{\"content\":\"local reply\"}}]}\n\ndata: [DONE]\n\n")
		default:
			http.NotFound(w, r)
		}
	}))
	defer upstream.Close()
	db, err := appdb.Open(filepath.Join(t.TempDir(), "app.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	store := New(db)
	for _, providerType := range []model.ProviderType{model.ProviderOllama, model.ProviderLMStudio, model.ProviderLocal} {
		t.Run(string(providerType), func(t *testing.T) {
			input := protocol.ProviderCreateParams{Name: string(providerType), Type: string(providerType), BaseURL: upstream.URL + "/v1"}
			provider, err := store.Create(ctx, input)
			if err != nil || !provider.APIKeyOptional || provider.APIKeySet || !provider.Available() {
				t.Fatalf("keyless provider: %+v, %v", provider, err)
			}
			catalog, err := store.FetchModels(ctx, provider.ID)
			if err != nil || !reflect.DeepEqual(catalog.Models, []string{"qwen3:8b"}) {
				t.Fatalf("local catalog: %+v, %v", catalog, err)
			}
			config := protocol.ModelConfig{ProviderID: provider.ID, Model: "qwen3:8b"}
			key, err := store.Resolve(ctx, &config)
			if err != nil || key != "" || config.APIProtocol != model.APIChatCompletions {
				t.Fatalf("local resolution: %+v, %v", config, err)
			}
			client, err := llm.ForModel(config, key)
			if err != nil {
				t.Fatal(err)
			}
			reply, err := client.Stream(ctx, llm.Request{Model: config.Model, Messages: []llm.Message{{Role: llm.RoleUser, Content: "hello"}}}, nil)
			if err != nil || reply.Content != "local reply" {
				t.Fatalf("local response: %+v, %v", reply, err)
			}
		})
	}
	if _, err := store.Create(ctx, protocol.ProviderCreateParams{Name: "Public HTTP", Type: "local", BaseURL: "http://example.test/v1"}); err == nil {
		t.Fatal("local provider accepted public HTTP")
	}
	cloud, err := store.Create(ctx, protocol.ProviderCreateParams{Name: "Cloud", BaseURL: "https://example.test/v1"})
	if err != nil {
		t.Fatal(err)
	}
	if _, err = store.Resolve(ctx, &protocol.ModelConfig{ProviderID: cloud.ID}); err == nil {
		t.Fatal("cloud provider accepted a missing key")
	}
}

func TestCustomCatalogFetchNeverFallsBackOrMutatesConfiguredModels(t *testing.T) {
	body := `{"data":[{"id":" custom "},{"id":"custom"},{"id":""},{"id":"other"}]}`
	status := 200
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(status)
		fmt.Fprint(w, body)
	}))
	defer upstream.Close()
	db, err := appdb.Open(filepath.Join(t.TempDir(), "app.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	store := New(db)
	p, err := store.Create(context.Background(), protocol.ProviderCreateParams{Name: "custom", BaseURL: upstream.URL, APIKey: "test", Models: []string{"manual#vision@8192"}})
	if err != nil {
		t.Fatal(err)
	}
	got, err := store.FetchModels(context.Background(), p.ID)
	if err != nil || !reflect.DeepEqual(got.Models, []string{"custom", "other"}) {
		t.Fatalf("models=%v error=%v", got, err)
	}
	for _, invalid := range []string{`{}`, `{"data":null}`, `{"error":{"message":"failed"}}`, `not JSON`} {
		body = invalid
		if got, err := store.FetchModels(context.Background(), p.ID); err == nil || got != nil {
			t.Fatalf("invalid catalog reused models: %v, %v", got, err)
		}
	}
	status = 503
	if got, err := store.FetchModels(context.Background(), p.ID); err == nil || got != nil {
		t.Fatalf("failed refresh reused models: %v, %v", got, err)
	}
	status, body = 200, `{"data":[]}`
	if got, err := store.FetchModels(context.Background(), p.ID); err != nil || len(got.Models) != 0 {
		t.Fatalf("empty catalog must stay empty: %v, %v", got, err)
	}
	saved, err := store.List(context.Background())
	if err != nil || len(saved) != 1 || !reflect.DeepEqual(saved[0].Models, p.Models) {
		t.Fatalf("configured catalog changed: %v, %v", saved, err)
	}
}
