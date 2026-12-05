package server

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"regexp"
	"strings"
	"time"

	"github.com/chowyu12/aiclaw/internal/model"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/mcpclient"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/protocol"
	"golang.org/x/net/http/httpguts"
)

const mobileMCPKey = "mobile-mcp"

var mobileMCPID = regexp.MustCompile(`^[A-Za-z0-9_-]{1,80}$`)

type mobileMCPConnection struct {
	ID      string            `json:"id"`
	URL     string            `json:"url"`
	Headers map[string]string `json:"headers"`
	Enabled bool              `json:"enabled"`
}

func (s *Server) loadMobileMCP(ctx context.Context, id string) (mobileMCPConnection, error) {
	var config mobileMCPConnection
	if !mobileMCPID.MatchString(id) {
		return config, errors.New("invalid MCP connection ID")
	}
	rows, err := s.appDB.ListPluginConfig(ctx, mobileMCPKey, id)
	if err != nil {
		return config, err
	}
	if len(rows) != 1 {
		return config, errors.New("MCP connection was removed")
	}
	err = json.Unmarshal([]byte(rows[0].Value), &config)
	return config, err
}

func validateMobileMCP(config mobileMCPConnection) (mobileMCPConnection, error) {
	address := strings.TrimSpace(config.URL)
	u, err := url.Parse(address)
	if err != nil || u.Scheme != "https" || u.Hostname() == "" || u.User != nil || u.Fragment != "" ||
		strings.ContainsAny(u.Path, "{}<>") || strings.ContainsAny(u.RawQuery, "{}<>") || len(address) > 4096 {
		return config, errors.New("Enter a complete HTTPS MCP endpoint without URL login credentials or placeholders")
	}
	if len(config.Headers) > 12 {
		return config, errors.New("Too many HTTP headers")
	}
	headers := make(map[string]string, len(config.Headers))
	for raw, value := range config.Headers {
		name := http.CanonicalHeaderKey(strings.TrimSpace(raw))
		value = strings.TrimSpace(value)
		if !httpguts.ValidHeaderFieldName(name) || !httpguts.ValidHeaderFieldValue(value) ||
			len(value) > 8192 || value == "" || headers[name] != "" || strings.HasPrefix(name, "Mcp-") ||
			strings.HasPrefix(name, "Proxy-") {
			return config, errors.New("Invalid or duplicate HTTP header")
		}
		switch name {
		case "Host", "Accept", "Content-Type", "Content-Length", "Transfer-Encoding", "Connection", "Upgrade", "Te", "Trailer":
			return config, fmt.Errorf("%s is managed by the MCP client", name)
		}
		headers[name] = value
	}
	config.URL, config.Headers = u.String(), headers
	return config, nil
}

func (s *Server) resolveMobileMCP(ctx context.Context, id string) (protocol.MCPServerConfig, error) {
	config, err := s.loadMobileMCP(ctx, id)
	if err != nil || !config.Enabled {
		return protocol.MCPServerConfig{}, errors.New("MCP connection is disabled or unavailable")
	}
	return protocol.MCPServerConfig{URL: config.URL, Headers: config.Headers}, nil
}

func (s *Server) mobileMCP(ctx context.Context, f frame) (any, error) {
	var input struct {
		mobileMCPConnection
		KeepSaved bool `json:"keepSaved"`
	}
	if err := json.Unmarshal(f.Params, &input); err != nil || !mobileMCPID.MatchString(input.ID) {
		return nil, errors.New("Invalid MCP connection parameters")
	}
	config := input.mobileMCPConnection
	switch f.Method {
	case "mobile/mcp/delete":
		s.mobileConfigMu.Lock()
		defer s.mobileConfigMu.Unlock()
		return struct{}{}, s.appDB.DeletePluginConfig(ctx, mobileMCPKey, config.ID, "connection")
	case "mobile/mcp/toggle":
		s.mobileConfigMu.Lock()
		defer s.mobileConfigMu.Unlock()
		saved, err := s.loadMobileMCP(ctx, config.ID)
		if err != nil {
			return nil, err
		}
		saved.Enabled = config.Enabled
		return struct{}{}, s.saveMobileMCP(ctx, saved)
	}
	if input.KeepSaved {
		saved, err := s.loadMobileMCP(ctx, config.ID)
		if err != nil {
			return nil, err
		}
		if config.URL != "" && config.URL != saved.URL {
			return nil, errors.New("Re-enter credentials when changing the endpoint")
		}
		config = saved
	}
	config, err := validateMobileMCP(config)
	if err != nil {
		return nil, err
	}
	probeCtx, cancel := context.WithTimeout(ctx, mcpProbeTimeout)
	defer cancel()
	client, err := mcpclient.Start(probeCtx, mcpclient.Config{URL: config.URL, Headers: config.Headers, StartupTimeout: mcpProbeTimeout})
	if err != nil {
		// The original error can contain a private endpoint or credentials echoed by the service.
		return nil, errors.New("MCP connection failed. Check the Streamable HTTP address and the service credentials.")
	}
	defer client.Close()
	tools := make([]protocol.MCPToolInfo, 0, len(client.Tools()))
	redact := mcpclient.ConnectionRedactor(config.URL, config.Headers)
	for _, tool := range client.Tools() {
		if redact(tool.Name) == tool.Name {
			tools = append(tools, protocol.MCPToolInfo{Name: tool.Name, Description: redact(tool.Description), ReadOnly: tool.ReadOnly()})
		}
	}
	if f.Method == "mobile/mcp/save" {
		if len(tools) == 0 {
			return nil, errors.New("MCP server did not provide any tools")
		}
		config.Enabled = true
		s.mobileConfigMu.Lock()
		defer s.mobileConfigMu.Unlock()
		if err := s.saveMobileMCP(ctx, config); err != nil {
			return nil, err
		}
	}
	return struct {
		Tools    []protocol.MCPToolInfo `json:"tools"`
		Revision int64                  `json:"revision"`
	}{tools, time.Now().UnixNano() / 1000}, nil
}

func (s *Server) saveMobileMCP(ctx context.Context, config mobileMCPConnection) error {
	raw, err := json.Marshal(config)
	if err != nil {
		return err
	}
	return s.appDB.SetPluginConfig(ctx, &model.PluginConfig{PluginUUID: mobileMCPKey, ConnectionID: config.ID, Key: "connection", Secret: true, Value: string(raw)})
}
