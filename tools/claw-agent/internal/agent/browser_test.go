package agent

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/protocol"
)

func browserSession(t *testing.T, model *fakeModel, policy protocol.ApprovalPolicy, enabled bool) *Session {
	t.Helper()
	server := httptest.NewServer(http.HandlerFunc(model.handler))
	t.Cleanup(server.Close)
	session, err := New(context.Background(), "test", protocol.SessionStartParams{
		Model:          protocol.ModelConfig{BaseURL: server.URL, Model: "fake"},
		Workdir:        t.TempDir(),
		ApprovalPolicy: policy,
		EnableBrowser:  enabled,
	}, StaticKey("sk-test"))
	if err != nil {
		t.Fatal(err)
	}
	session.backoff = func(int) time.Duration { return 0 }
	t.Cleanup(session.Close)
	return session
}

func TestBrowserToolsOnlyWhenEnabled(t *testing.T) {
	off := browserSession(t, &fakeModel{}, protocol.ApprovalBypass, false)
	if strings.Contains(strings.Join(off.Tools(), ","), "browser_") {
		t.Errorf("没开浏览器时不该有浏览器工具：%v", off.Tools())
	}
	on := browserSession(t, &fakeModel{}, protocol.ApprovalBypass, true)
	names := strings.Join(on.Tools(), ",")
	for _, want := range []string{"browser_navigate", "browser_snapshot", "browser_click", "browser_download", "browser_type", "browser_extract", "browser_screenshot"} {
		if !strings.Contains(names, want) {
			t.Errorf("缺 %s：%v", want, on.Tools())
		}
	}
}

// 打开网址要问（出网，目标由模型决定）；页面内的点击不问——否则用户会被训练成闭眼点允许。
func TestNavigateAsksButClickDoesNot(t *testing.T) {
	model := &fakeModel{script: []string{
		sseToolCalls([3]string{"c1", "browser_navigate", `{"url":"https://example.com"}`}),
		sseToolCalls([3]string{"c2", "browser_click", `{"index":3}`}),
		sseText("好。"),
	}}
	session := browserSession(t, model, protocol.ApprovalOnWrite, true)
	emitter := &recordingEmitter{approve: true, browserOK: true, browserResult: protocol.BrowserResult{Text: "页面：Example"}}
	session.RunTurn(context.Background(), "t1", "打开", nil, nil, emitter)

	if len(emitter.approvals) != 1 || !strings.Contains(emitter.approvals[0].Detail, "https://example.com") {
		t.Errorf("应只为打开网址问一次，且带上网址：%+v", emitter.approvals)
	}
	if len(emitter.browser) != 2 || emitter.browser[0].Action != protocol.BrowserNavigate || emitter.browser[1].Index != 3 {
		t.Errorf("两步都应到宿主：%+v", emitter.browser)
	}
	if !emitter.find(protocol.NotifyItemCompleted, "页面：Example") {
		t.Error("宿主返回的文本应进工具结果")
	}
}

// 严格档位下每一步都问，包括点击。
func TestAlwaysPolicyAsksForEveryBrowserStep(t *testing.T) {
	model := &fakeModel{script: []string{
		sseToolCalls([3]string{"c1", "browser_click", `{"index":1}`}),
		sseText("好。"),
	}}
	session := browserSession(t, model, protocol.ApprovalAlways, true)
	emitter := &recordingEmitter{approve: false, browserOK: true}
	session.RunTurn(context.Background(), "t1", "点", nil, nil, emitter)
	if len(emitter.approvals) != 1 {
		t.Errorf("严格档位下点击也要问：%+v", emitter.approvals)
	}
	if len(emitter.browser) != 0 {
		t.Error("被拒绝后不该到宿主")
	}
}

func TestBrowserDownloadReturnsHostReceiptAndHonorsStrictApproval(t *testing.T) {
	for _, approve := range []bool{true, false} {
		model := &fakeModel{script: []string{
			sseToolCalls([3]string{"download", "browser_download", `{"index":7}`}),
			sseText("Done."),
		}}
		session := browserSession(t, model, protocol.ApprovalAlways, true)
		emitter := &recordingEmitter{approve: approve, browserOK: true, browserResult: protocol.BrowserResult{Text: "Browser confirmed the download completed."}}
		session.RunTurn(context.Background(), "download", "Download the report", nil, nil, emitter)
		if len(emitter.approvals) != 1 {
			t.Fatalf("strict policy should ask once: %+v", emitter.approvals)
		}
		if approve {
			if len(emitter.browser) != 1 || emitter.browser[0].Action != protocol.BrowserDownload || emitter.browser[0].Index != 7 {
				t.Fatalf("expected one download with the selected index: %+v", emitter.browser)
			}
			if !emitter.find(protocol.NotifyItemCompleted, "Browser confirmed the download completed.") {
				t.Fatal("tool result omitted the host receipt")
			}
		} else if len(emitter.browser) != 0 {
			t.Fatalf("denied download reached the host: %+v", emitter.browser)
		}
	}
}

// 截图挂成附件让模型看见，与 computer_screenshot 同一条路。
func TestBrowserScreenshotAttachesImage(t *testing.T) {
	model := &fakeModel{script: []string{
		sseToolCalls([3]string{"c1", "browser_screenshot", `{}`}),
		sseText("看到了。"),
	}}
	session := browserSession(t, model, protocol.ApprovalBypass, true)
	emitter := &recordingEmitter{approve: true, browserOK: true, browserResult: protocol.BrowserResult{
		Text: "已截图", ImageBase64: "iVBORw0KGgo=", Width: 1200, Height: 800,
	}}
	session.RunTurn(context.Background(), "t1", "截图", nil, nil, emitter)
	if !emitter.find(protocol.NotifyItemCompleted, "已截图") {
		t.Error("截图结果文本应到模型")
	}
	if len(model.requests) < 2 {
		t.Fatal("应当有第二次模型调用")
	}
	encoded, _ := json.Marshal(model.requests[1])
	if !strings.Contains(string(encoded), "image_url") {
		t.Error("截图应作为图片进下一次请求")
	}
}

// 列标签页只是看，不问；接管用户自己打开的标签页（带着他的登录）与打开网址一样要问，
// 而且问的时候说清楚接管的是哪一个。
func TestUseTabAsksButListingTabsDoesNot(t *testing.T) {
	model := &fakeModel{script: []string{
		sseToolCalls([3]string{"c1", "browser_tabs", `{}`}),
		sseToolCalls([3]string{"c2", "browser_use_tab", `{"tabId":42}`}),
		sseText("好。"),
	}}
	session := browserSession(t, model, protocol.ApprovalOnWrite, true)
	emitter := &recordingEmitter{approve: true, browserOK: true, browserResult: protocol.BrowserResult{Text: "[42] 表单"}}
	session.RunTurn(context.Background(), "t1", "就在我开着的那个表单上填", nil, nil, emitter)

	if len(emitter.approvals) != 1 || !strings.Contains(emitter.approvals[0].Detail, "42") {
		t.Errorf("只为接管标签页问一次，且带上编号：%+v", emitter.approvals)
	}
	if len(emitter.approvals) == 1 && !strings.Contains(emitter.approvals[0].Reason, "你的登录") {
		t.Errorf("确认时要说清楚接管的是用户自己的页面：%q", emitter.approvals[0].Reason)
	}
	if len(emitter.browser) != 2 || emitter.browser[0].Action != protocol.BrowserTabs ||
		emitter.browser[1].Action != protocol.BrowserUseTab || emitter.browser[1].TabID != 42 {
		t.Errorf("两步都应到宿主，并带上 tabId：%+v", emitter.browser)
	}
}

func TestBrowserWorkflowValidation(t *testing.T) {
	for _, raw := range []string{
		`{"steps":[]}`,
		`{"steps":[{"action":"navigate","index":1}]}`,
		`{"steps":[{"action":"click","index":151}]}`,
		`{"steps":[{"action":"type","index":1}]}`,
		`{"steps":[{"action":"type","index":1,"text":"value","submit":true}]}`,
		`{"steps":[{"action":"select","index":1,"value":"  "}]}`,
		`{"steps":[{"action":"click","index":1}],"expect":{"kind":"text_contains"}}`,
	} {
		if _, err := buildBrowserBatch(json.RawMessage(raw)); err == nil {
			t.Errorf("accepted invalid batch: %s", raw)
		}
	}
	for _, raw := range []string{
		`{"kind":"enabled"}`,
		`{"kind":"url_contains","selector":"a","value":"example.com"}`,
		`{"kind":"visible","selector":"main","timeout_ms":9000}`,
	} {
		if _, err := buildBrowserCondition(protocol.BrowserWait)(json.RawMessage(raw)); err == nil {
			t.Errorf("accepted invalid condition: %s", raw)
		}
	}
}

func TestBrowserBatchApprovalAndVerificationFailure(t *testing.T) {
	for _, approved := range []bool{false, true} {
		model := &fakeModel{script: []string{
			sseToolCalls([3]string{"b1", "browser_batch", `{"steps":[{"action":"type","index":2,"text":"asyncio"},{"action":"click","index":3}],"expect":{"kind":"url_contains","value":"search"}}`}),
			sseText("done"),
		}}
		session := browserSession(t, model, protocol.ApprovalAlways, true)
		emitter := &recordingEmitter{
			approve: approved, browserOK: true,
			browserResult: protocol.BrowserResult{Text: "Completed 2/2 actions; verification failed.", Failed: true},
		}
		session.RunTurn(context.Background(), "turn", "Search with the browser", nil, nil, emitter)
		if len(emitter.approvals) != 1 || !strings.Contains(emitter.approvals[0].Detail, "asyncio") || !strings.Contains(emitter.approvals[0].Detail, "3") {
			t.Fatalf("batch approval did not disclose both steps: %+v", emitter.approvals)
		}
		if !approved {
			if len(emitter.browser) != 0 {
				t.Fatal("denied batch reached the browser")
			}
			continue
		}
		if len(emitter.browser) != 1 || emitter.browser[0].Action != protocol.BrowserBatch ||
			len(emitter.browser[0].Steps) != 2 || emitter.browser[0].Condition.Value != "search" {
			t.Fatalf("missing workflow request: %+v", emitter.browser)
		}
		if !emitter.find(protocol.NotifyItemCompleted, "verification failed") {
			t.Fatal("verification failure not returned to the model")
		}
	}
}
