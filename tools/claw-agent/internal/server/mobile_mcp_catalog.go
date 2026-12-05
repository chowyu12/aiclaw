package server

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"time"
)

const officialCatalog = "https://registry.modelcontextprotocol.io/v0.1/servers"
const modelScopeCatalog = "https://modelscope.cn/openapi/v1/mcp/servers"
const marketPageSize = 20

var modelScopeID = regexp.MustCompile(`^@?[A-Za-z0-9_][A-Za-z0-9_.-]*/[A-Za-z0-9_][A-Za-z0-9_.-]*$`)

type marketHeader struct {
	Name        string `json:"name"`
	Description string `json:"description,omitempty"`
	Required    bool   `json:"isRequired"`
}

type marketEntry struct {
	Headers     []marketHeader `json:"headers,omitempty"`
	ID          string         `json:"id"`
	Title       string         `json:"title"`
	Description string         `json:"description"`
	URL         string         `json:"url,omitempty"`
	PageURL     string         `json:"pageUrl,omitempty"`
	Restriction string         `json:"restriction,omitempty"`
}

type marketPage struct {
	Entries []marketEntry `json:"entries"`
	Next    string        `json:"next,omitempty"`
}

type modelScopeEntry struct {
	ID          string `json:"id"`
	Name        string `json:"name"`
	Description string `json:"description"`
	Locales     map[string]struct {
		Name        string `json:"name"`
		Description string `json:"description"`
	} `json:"locales"`
	Configs []struct {
		Transport  string                     `json:"transport"`
		Parameters map[string]json.RawMessage `json:"parameters"`
		Servers    map[string]struct {
			Type    string                     `json:"type"`
			URL     string                     `json:"url"`
			Headers map[string]json.RawMessage `json:"headers"`
		} `json:"mcpServers"`
	} `json:"server_config"`
}

func marketHTTPS(raw string) string {
	u, err := url.Parse(raw)
	if err != nil || u.Scheme != "https" || u.Hostname() == "" || u.User != nil ||
		u.RawQuery != "" || u.ForceQuery || u.Fragment != "" || strings.ContainsAny(raw, "{}<>") {
		return ""
	}
	host := strings.TrimSuffix(strings.ToLower(u.Hostname()), ".")
	if !strings.Contains(host, ".") || strings.HasSuffix(host, ".local") ||
		strings.HasSuffix(host, ".localhost") || net.ParseIP(host) != nil {
		return ""
	}
	return u.String()
}

func (row modelScopeEntry) entry(language string) marketEntry {
	entry := marketEntry{ID: row.ID, Title: row.Name, Description: row.Description}
	if loc, ok := row.Locales[language]; ok && loc.Name != "" {
		entry.Title, entry.Description = loc.Name, loc.Description
	}
	if entry.Title == "" {
		entry.Title = row.ID
	}
	if modelScopeID.MatchString(row.ID) {
		entry.PageURL = "https://modelscope.cn/mcp/servers/" + row.ID
	}
	return entry
}

func (row modelScopeEntry) connection() (string, string) {
	restriction := "unsupported"
	for _, config := range row.Configs {
		if strings.ReplaceAll(config.Transport, "_", "-") != "streamable-http" {
			continue
		}
		restriction = "setup"
		if len(config.Parameters) > 0 || len(config.Servers) != 1 {
			continue
		}
		for _, endpoint := range config.Servers {
			if len(endpoint.Headers) == 0 {
				if address := marketHTTPS(endpoint.URL); address != "" {
					return address, ""
				}
			}
		}
	}
	return "", restriction
}

func (row modelScopeEntry) setupFields() (string, []marketHeader) {
	for _, config := range row.Configs {
		if strings.ReplaceAll(config.Transport, "_", "-") != "streamable-http" || len(config.Servers) != 1 {
			continue
		}
		names := map[string]bool{}
		for field := range config.Parameters {
			if name, ok := strings.CutPrefix(field, "header_"); ok {
				names[http.CanonicalHeaderKey(name)] = true
			}
		}
		for _, endpoint := range config.Servers {
			for name := range endpoint.Headers {
				names[http.CanonicalHeaderKey(name)] = true
			}
			var headers []marketHeader
			for name := range names {
				headers = append(headers, marketHeader{Name: name, Required: true})
			}
			sort.Slice(headers, func(i, j int) bool { return headers[i].Name < headers[j].Name })
			return marketHTTPS(endpoint.URL), headers
		}
	}
	return "", nil
}

var marketHTTP = &http.Client{
	Timeout: 12 * time.Second,
	CheckRedirect: func(*http.Request, []*http.Request) error {
		return http.ErrUseLastResponse
	},
}

func readMarket(ctx context.Context, method, endpoint, body string, value any) error {
	req, err := http.NewRequestWithContext(ctx, method, endpoint, strings.NewReader(body))
	if err != nil {
		return err
	}
	req.Header.Set("Accept", "application/json")
	if body != "" {
		req.Header.Set("Content-Type", "application/json")
	}
	res, err := marketHTTP.Do(req)
	if err != nil {
		return err
	}
	defer res.Body.Close()
	if res.StatusCode != http.StatusOK {
		return fmt.Errorf("HTTP %d", res.StatusCode)
	}
	const maxResponse = 4 << 20
	payload, err := io.ReadAll(io.LimitReader(res.Body, maxResponse+1))
	if err != nil {
		return err
	}
	if len(payload) > maxResponse {
		return fmt.Errorf("catalog response is too large")
	}
	return json.Unmarshal(payload, value)
}

func (s *Server) mobileMCPCatalog(ctx context.Context, f frame) (any, error) {
	var p struct {
		Source, Query, Cursor, ID, Language string
	}
	if err := json.Unmarshal(f.Params, &p); err != nil {
		return nil, err
	}
	if len(p.Query) > 600 || len(p.Cursor) > 512 || len(p.ID) > 180 {
		return nil, fmt.Errorf("catalog parameters are too long")
	}
	switch p.Source {
	case "registry":
		return registryMarket(ctx, p.Query, p.Cursor)
	case "modelscope":
		if p.ID != "" {
			if !modelScopeID.MatchString(p.ID) {
				return nil, fmt.Errorf("invalid ModelScope server ID")
			}
			var response struct {
				Data modelScopeEntry `json:"data"`
			}
			if err := readMarket(ctx, http.MethodGet, modelScopeCatalog+"/"+p.ID, "", &response); err != nil {
				return nil, err
			}
			if response.Data.ID != p.ID {
				return nil, fmt.Errorf("invalid ModelScope server response")
			}
			entry := response.Data.entry(p.Language)
			entry.URL, entry.Restriction = response.Data.connection()
			if entry.Restriction == "setup" {
				entry.URL, entry.Headers = response.Data.setupFields()
			}
			return entry, nil
		}
		return modelScopeMarket(ctx, p.Query, p.Cursor, p.Language)
	default:
		return nil, fmt.Errorf("unknown MCP catalog")
	}
}

func registryMarket(ctx context.Context, query, cursor string) (marketPage, error) {
	var response struct {
		Servers []struct {
			Server struct {
				Name, Title, Description, WebsiteURL string
				Remotes                              []struct {
					Type, URL string
					Headers   []marketHeader
				}
			}
			Meta map[string]struct{ Status string } `json:"_meta"`
		}
		Metadata struct{ NextCursor string }
	}
	params := url.Values{"limit": {strconv.Itoa(marketPageSize)}, "version": {"latest"}}
	if query != "" {
		params.Set("search", query)
	}
	if cursor != "" {
		params.Set("cursor", cursor)
	}
	page := marketPage{Entries: []marketEntry{}}
	if err := readMarket(ctx, http.MethodGet, officialCatalog+"?"+params.Encode(), "", &response); err != nil {
		return page, err
	}
	page.Next = response.Metadata.NextCursor
	for _, row := range response.Servers {
		server := row.Server
		if row.Meta["io.modelcontextprotocol.registry/official"].Status != "active" || server.Name == "" {
			continue
		}
		entry := marketEntry{ID: server.Name, Title: server.Title, Description: server.Description, Restriction: "unsupported"}
		if entry.Title == "" {
			entry.Title = entry.ID
		}
		entry.PageURL = marketHTTPS(server.WebsiteURL)
		if entry.ID == "ae.propick/propick" {
			entry.PageURL = "https://developers.propick.ae/en/mcp.html"
		}
		for _, remote := range server.Remotes {
			if remote.Type != "streamable-http" {
				continue
			}
			address := marketHTTPS(remote.URL)
			entry.Restriction = "setup"
			if entry.URL == "" && address != "" {
				entry.URL, entry.Headers = address, remote.Headers
			}
			requiresHeader := false
			for _, header := range remote.Headers {
				requiresHeader = requiresHeader || header.Required
			}
			if address != "" && !requiresHeader {
				entry.URL, entry.Restriction, entry.Headers = address, "", remote.Headers
				break
			}
		}
		page.Entries = append(page.Entries, entry)
	}
	return page, nil
}

func modelScopeMarket(ctx context.Context, query, cursor, language string) (marketPage, error) {
	number := 1
	if cursor != "" {
		number, _ = strconv.Atoi(cursor)
	}
	page := marketPage{Entries: []marketEntry{}}
	if number < 1 || number > 100/marketPageSize {
		return page, fmt.Errorf("invalid ModelScope catalog page")
	}
	body, err := json.Marshal(map[string]any{"search": query, "page_number": number, "page_size": marketPageSize})
	if err != nil {
		return page, err
	}
	var response struct {
		Success bool
		Data    struct {
			Rows  []modelScopeEntry `json:"mcp_server_list"`
			Total int               `json:"total_count"`
		}
	}
	if err := readMarket(ctx, http.MethodPut, modelScopeCatalog, string(body), &response); err != nil {
		return page, err
	}
	if !response.Success {
		return page, fmt.Errorf("ModelScope catalog request failed")
	}
	for _, row := range response.Data.Rows {
		if modelScopeID.MatchString(row.ID) {
			page.Entries = append(page.Entries, row.entry(language))
		}
	}
	if number*marketPageSize < min(response.Data.Total, 100) && len(response.Data.Rows) > 0 {
		page.Next = strconv.Itoa(number + 1)
	}
	return page, nil
}
