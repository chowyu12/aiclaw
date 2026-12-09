// Package llm supplies one model-call contract with explicit protocol adapters.
package llm

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"github.com/chowyu12/aiclaw/internal/i18n"
	"github.com/chowyu12/aiclaw/internal/model"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/protocol"
	"io"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"
)

type Client struct {
	baseURL      string
	apiKey       string
	http         *http.Client
	protocol     model.APIProtocol
	providerID   int64
	adapter      adapter
	capabilities model.ModelCapabilities
	// dialect 决定画图、听写、朗读及厂商专有的推理控制参数。
	dialect dialect
}

func New(baseURL, apiKey string, timeout time.Duration) (*Client, error) {
	return NewConfigured(Config{BaseURL: baseURL, APIKey: apiKey, Timeout: timeout})
}

// Config is a resolved, immutable connection snapshot. Credentials are never persisted here.
type Config struct {
	Capabilities model.ModelCapabilities
	ProviderID   int64
	BaseURL      string
	APIKey       string
	Protocol     model.APIProtocol
	Timeout      time.Duration
	AllowNoKey   bool
}

func ForModel(m protocol.ModelConfig, key string) (*Client, error) {
	local := model.ProviderType(m.ServiceProfile).IsLocal()
	if local && !model.ValidLocalModelEndpoint(m.BaseURL) {
		return nil, i18n.E("本地模型服务需要 HTTPS 地址，或使用 localhost、私有 IP 的 HTTP 地址")
	}
	return NewConfigured(Config{
		ProviderID: m.ProviderID, BaseURL: m.BaseURL, APIKey: key, Protocol: m.APIProtocol,
		Capabilities: m.Capabilities, AllowNoKey: local,
	})
}

func NewConfigured(config Config) (*Client, error) {
	baseURL, apiKey, timeout := config.BaseURL, config.APIKey, config.Timeout
	protocol := config.Protocol.Normalized()
	driver, ok := adapters[protocol]
	if !ok {
		return nil, fmt.Errorf("unsupported model API protocol: %s", protocol)
	}
	baseURL = strings.TrimRight(strings.TrimSpace(baseURL), "/")
	if baseURL == "" {
		return nil, i18n.E("模型端点未配置")
	}
	if !strings.HasPrefix(baseURL, "http://") && !strings.HasPrefix(baseURL, "https://") {
		return nil, i18n.E("模型端点必须是 http(s) 地址：{url}", "url", baseURL)
	}
	u, err := url.Parse(baseURL)
	if err != nil || u.Hostname() == "" || u.User != nil || u.RawQuery != "" || u.Fragment != "" {
		return nil, fmt.Errorf("invalid model API base URL: use an HTTP(S) base without credentials, query or fragment")
	}
	if strings.TrimSpace(apiKey) == "" && !config.AllowNoKey {
		return nil, i18n.E("模型 Key 未配置")
	}
	if timeout <= 0 {
		// 单次调用可能很长（长上下文 + 高推理档位），上限放宽；
		// 真正的中断由 context 负责，不靠这个超时。
		timeout = 10 * time.Minute
	}
	return &Client{
		baseURL:      baseURL,
		apiKey:       apiKey,
		http:         &http.Client{Timeout: timeout, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }},
		dialect:      detectDialect(baseURL),
		protocol:     protocol,
		providerID:   config.ProviderID,
		adapter:      driver,
		capabilities: config.Capabilities,
	}, nil
}

// Stream never infers a protocol or changes user parameters in response to an error.
// The caller owns retries; adapters only encode/decode one provider request.
func (c *Client) Stream(ctx context.Context, req Request, onDelta func(Delta)) (Response, error) {
	effort, err := c.reasoningEffort(req.ReasoningEffort, req.ReasoningPreference)
	if err != nil {
		return Response{}, err
	}
	req.ReasoningEffort = effort
	messages := make([]Message, 0, len(req.Messages))
	for _, message := range req.Messages {
		if message.Role == RoleAssistant && message.Content == "" && len(message.ToolCalls) == 0 && message.Sampling != nil {
			continue
		}
		messages = append(messages, message)
	}
	req.Messages = normaliseHistory(messages)
	if len(req.Tools) > 0 && c.capabilities.Tools == "unsupported" {
		return Response{}, &Error{Status: 400, Message: "This model does not support tools; choose a tool-capable model"}
	}
	for _, m := range req.Messages {
		if len(m.Audio) > 0 && (c.capabilities.AudioInput != "supported" || (c.protocol != model.APIChatCompletions && c.protocol != model.APIGemini)) {
			return Response{}, &Error{Status: 400, Code: "unsupported_audio", Message: "This model route does not support native audio input"}
		}
		for _, audio := range m.Audio {
			if len(audio.Data) == 0 || (audio.Format != "wav" && audio.Format != "mp3") {
				return Response{}, &Error{Status: 400, Code: "invalid_audio", Message: "Native audio must contain WAV or MP3 data"}
			}
		}
		if len(m.Images) > 0 && c.capabilities.Vision == "unsupported" {
			return Response{}, &Error{Status: 400, Message: "This model does not support image input"}
		}
	}

	path, wire, err := c.adapter.encode(c, req)
	if err != nil {
		return Response{}, err
	}
	payload, err := json.Marshal(wire)
	if err != nil {
		return Response{}, fmt.Errorf("%s: %w", i18n.D("编码请求失败"), err)
	}
	httpReq, err := c.request(ctx, http.MethodPost, path, bytes.NewReader(payload))
	if err != nil {
		return Response{}, err
	}
	httpReq.Header.Set("Accept", "text/event-stream")
	if err := ctx.Err(); err != nil {
		return Response{}, err
	}
	if req.OnRequest != nil {
		req.OnRequest()
	}
	resp, err := c.http.Do(httpReq)
	if err != nil {
		return Response{}, &Error{Message: i18n.D("调用模型失败：{error}", "error", err), Err: err}
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return Response{}, readErrorBody(resp)
	}
	var body io.Reader = resp.Body
	if req.OnFirstByte != nil {
		body = &firstByteReader{Reader: body, onFirstByte: req.OnFirstByte}
	}
	result, err := c.adapter.decode(body, onDelta)
	if err == nil {
		seen := map[string]bool{}
		for _, call := range result.ToolCalls {
			if call.ID == "" || call.Name == "" || seen[call.ID] {
				result.ToolCalls = nil
				result.ProviderState = nil
				return result, incompleteNative("invalid or duplicate tool call")
			}
			seen[call.ID] = true
		}
	}
	if err == nil && result.ProviderState != nil {
		result.ProviderState.Protocol = c.protocol
		result.ProviderState.ProviderID = c.providerID
		result.ProviderState.BaseURL = c.baseURL
		result.ProviderState.Model = req.Model
	}
	return result, err
}

type firstByteReader struct {
	io.Reader
	onFirstByte func()
}

func (r *firstByteReader) Read(p []byte) (int, error) {
	n, err := r.Reader.Read(p)
	if n > 0 && r.onFirstByte != nil {
		r.onFirstByte()
		r.onFirstByte = nil
	}
	return n, err
}

func (c *Client) request(ctx context.Context, method, path string, body io.Reader) (*http.Request, error) {
	req, err := http.NewRequestWithContext(ctx, method, c.baseURL+path, body)
	if err != nil {
		return nil, err
	}
	req.Header.Set("Content-Type", "application/json")
	c.adapter.authorize(req, c.apiKey)
	return req, nil
}

func readErrorBody(resp *http.Response) *Error {
	raw, _ := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	retryAfter := parseRetryAfter(resp.Header.Get("Retry-After"), time.Now())
	var envelope struct {
		Error struct {
			Message string `json:"message"`
			// code / type 是机器可读的原因（insufficient_quota 之类），比 message 稳。
			Code any    `json:"code"`
			Type string `json:"type"`
		} `json:"error"`
		Message string `json:"message"`
		Code    any    `json:"code"`
	}
	var code string
	if json.Unmarshal(raw, &envelope) == nil {
		code = strings.TrimSpace(fmt.Sprint(firstNonNil(envelope.Error.Code, envelope.Code)) + " " + envelope.Error.Type)
		if envelope.Error.Message != "" {
			return &Error{Status: resp.StatusCode, Message: envelope.Error.Message, Code: code, RetryAfter: retryAfter}
		}
		if envelope.Message != "" {
			return &Error{Status: resp.StatusCode, Message: envelope.Message, Code: code, RetryAfter: retryAfter}
		}
	}
	snippet := strings.TrimSpace(string(raw))
	if len(snippet) > 400 {
		snippet = snippet[:400] + "…"
	}
	return &Error{Status: resp.StatusCode, Message: snippet, Code: code, RetryAfter: retryAfter}
}

func firstNonNil(values ...any) any {
	for _, value := range values {
		if value != nil {
			return value
		}
	}
	return ""
}

// parseRetryAfter 读 Retry-After：秒数或 HTTP 日期（RFC 9110 两种都允许）。
// 没给、给错、已经过期都返回 0，调用方退回自己的退避。
func parseRetryAfter(header string, now time.Time) time.Duration {
	header = strings.TrimSpace(header)
	if header == "" {
		return 0
	}
	if seconds, err := strconv.ParseFloat(header, 64); err == nil {
		if seconds <= 0 {
			return 0
		}
		return time.Duration(seconds * float64(time.Second))
	}
	if at, err := http.ParseTime(header); err == nil && at.After(now) {
		return at.Sub(now)
	}
	return 0
}

func ValidReasoningEffort(value string) bool {
	switch value {
	case "", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra":
		return true
	}
	return false
}
func extendedReasoningEffort(value string) bool {
	return value == "minimal" || value == "xhigh" || value == "max" || value == "ultra"
}

func (c *Client) ValidateReasoningEffort(effort string) error {
	_, err := c.reasoningEffort(effort, false)
	return err
}
func (c *Client) reasoningEffort(effort string, preference bool) (string, error) {
	if !ValidReasoningEffort(effort) {
		return "", &Error{Status: 400, Code: "invalid_request", Message: "Unsupported reasoning effort: " + effort}
	}
	supported := c.capabilities.Reasoning == "supported" && (c.capabilities.ReasoningEfforts == "" || strings.Contains(","+c.capabilities.ReasoningEfforts+",", ","+effort+","))
	// Gemini exposes whether thinking exists, but that alone cannot distinguish
	// models that take a thinking budget from models that take a thinking level.
	if preference && (!supported || c.protocol == model.APIGemini && c.capabilities.ReasoningEfforts == "") {
		return "", nil
	}
	if effort != "" && (c.capabilities.Reasoning == "unsupported" || c.capabilities.ReasoningEfforts != "" && !strings.Contains(","+c.capabilities.ReasoningEfforts+",", ","+effort+",")) {
		return "", &Error{Status: 400, Code: "invalid_request", Message: "Unsupported reasoning effort for this model: " + effort}
	}
	if extendedReasoningEffort(effort) {
		wireSupports := c.protocol == model.APIResponses || c.protocol == model.APIChatCompletions ||
			c.protocol == model.APIAnthropic && (effort == "max" || effort == "xhigh") ||
			c.protocol == model.APIGemini && effort == "minimal"
		if !wireSupports || c.capabilities.ReasoningEfforts == "" {
			if preference {
				return "", nil
			}
			return "", &Error{Status: 400, Code: "invalid_request", Message: "Reasoning effort requires explicit support on this model route"}
		}
	}
	return effort, nil
}
