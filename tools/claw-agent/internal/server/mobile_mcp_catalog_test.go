package server

import (
	"context"
	"encoding/json"
	"os"
	"testing"

	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/mcpclient"
)

func TestModelScopeMarketConnection(t *testing.T) {
	for _, tc := range []struct {
		name, config, address, restriction string
	}{
		{"remote", `{"transport":"streamable_http","mcpServers":{"docs":{"url":"https://example.com/mcp"}}}`, "https://example.com/mcp", ""},
		{"credentials", `{"transport":"streamable_http","parameters":{"api_key":{}},"mcpServers":{"docs":{"url":"https://example.com/mcp"}}}`, "", "setup"},
		{"template", `{"transport":"streamable_http","mcpServers":{"docs":{"url":"https://example.com/{key}/mcp"}}}`, "", "setup"},
		{"local process", `{"transport":"stdio","mcpServers":{"docs":{"command":"npx","url":"https://example.com/mcp"}}}`, "", "unsupported"},
		{"loopback", `{"transport":"streamable_http","mcpServers":{"docs":{"url":"https://127.0.0.1/mcp"}}}`, "", "setup"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var row modelScopeEntry
			if err := json.Unmarshal([]byte(`{"server_config":[`+tc.config+`]}`), &row); err != nil {
				t.Fatal(err)
			}
			if address, restriction := row.connection(); address != tc.address || restriction != tc.restriction {
				t.Fatalf("got URL %q and restriction %q", address, restriction)
			}
		})
	}
}

func TestMobileMCPMarketLive(t *testing.T) {
	if os.Getenv("AICLAW_TEST_LIVE_MCP_MARKET") != "1" {
		t.Skip("requires public catalog and MCP network access")
	}
	ctx := context.Background()
	official, err := registryMarket(ctx, "", "")
	if err != nil || len(official.Entries) == 0 || official.Next == "" {
		t.Fatalf("official catalog: %d entries: %v", len(official.Entries), err)
	}
	propick, err := registryMarket(ctx, "ae.propick/propick", "")
	if err != nil || len(propick.Entries) != 1 || propick.Entries[0].URL != "https://propick.ae/mcp" ||
		len(propick.Entries[0].Headers) == 0 || propick.Entries[0].Headers[0].Name != "Authorization" {
		t.Fatalf("Propick configuration: %+v: %v", propick, err)
	}
	scoped, err := modelScopeMarket(ctx, "fetch", "", "zh")
	if err != nil || len(scoped.Entries) == 0 {
		t.Fatalf("ModelScope search: %d entries: %v", len(scoped.Entries), err)
	}
	detail, err := (*Server)(nil).mobileMCPCatalog(ctx, frame{Params: json.RawMessage(`{"source":"modelscope","id":"@modelcontextprotocol/fetch"}`)})
	if err != nil || detail.(marketEntry).ID != "@modelcontextprotocol/fetch" {
		t.Fatalf("ModelScope details: %+v: %v", detail, err)
	}
	for _, address := range []string{"https://learn.microsoft.com/api/mcp", "https://mcp.deepwiki.com/mcp"} {
		client, err := mcpclient.Start(ctx, mcpclient.Config{URL: address, StartupTimeout: mcpProbeTimeout})
		if err != nil {
			t.Fatal(err)
		}
		count := len(client.Tools())
		client.Close()
		if count == 0 {
			t.Fatalf("%s returned no tools", address)
		}
		t.Logf("%s returned %d tools without credentials", address, count)
	}
}
