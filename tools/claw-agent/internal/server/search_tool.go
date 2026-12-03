package server

import (
	"context"
	"encoding/json"

	"github.com/chowyu12/aiclaw/internal/tools/websearch"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/tools"
)

// Run the configured search provider inside the kernel on platforms without subprocesses.
func (s *Server) searchTool(ctx context.Context, raw json.RawMessage, _ *tools.Env) (string, error) {
	var args websearch.Args
	if err := json.Unmarshal(raw, &args); err != nil {
		return "", err
	}
	cfg, err := s.search.Active(ctx)
	if err != nil {
		return "", err
	}
	results, err := websearch.Search(ctx, cfg, args.Query, args.Limit)
	if err != nil {
		return "", err
	}
	data, err := json.Marshal(results)
	return string(data), err
}
