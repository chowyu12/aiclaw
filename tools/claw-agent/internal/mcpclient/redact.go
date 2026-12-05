package mcpclient

import (
	"net/url"
	"sort"
	"strings"
)

// ConnectionRedactor protects secrets embedded in private endpoint URLs and
// request headers when a remote server echoes them in MCP metadata or replies.
func ConnectionRedactor(address string, headers map[string]string) func(string) string {
	values := []string{address}
	if endpoint, err := url.Parse(address); err == nil {
		for _, part := range strings.Split(endpoint.Path, "/") {
			if len(part) >= 12 {
				values = append(values, part)
			}
		}
		for _, group := range endpoint.Query() {
			values = append(values, group...)
		}
	}
	for _, value := range headers {
		values = append(values, value)
		scheme, token, ok := strings.Cut(value, " ")
		if ok && (strings.EqualFold(scheme, "bearer") || strings.EqualFold(scheme, "basic")) {
			values = append(values, token)
		}
	}
	sort.Slice(values, func(i, j int) bool { return len(values[i]) > len(values[j]) })
	var pairs []string
	for _, value := range values {
		if len(value) >= 4 {
			pairs = append(pairs, value, "[REDACTED]")
		}
	}
	return strings.NewReplacer(pairs...).Replace
}
