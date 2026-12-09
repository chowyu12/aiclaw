// Package server 是面向桌面宿主的 stdio JSON-RPC 服务端。
//
// 它同时扮演两个角色：接宿主的请求（开会话、发轮次），也向宿主发请求
// （审批）。后者需要宿主回应，所以这里维护一张「等宿主回」的表。
package server

import (
	"bufio"
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/chowyu12/aiclaw/internal/i18n"
	"github.com/chowyu12/aiclaw/internal/model"
	"github.com/chowyu12/aiclaw/internal/store/gormstore"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/agent"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/appdb"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/llm"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/mcpclient"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/pluginhost"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/protocol"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/providers"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/searchengines"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/store"
	"go.opentelemetry.io/otel/log"
)

const (
	codeParseError     = -32700
	codeInvalidParams  = -32602
	codeMethodNotFound = -32601
	codeInternal       = -32603
)

type Options struct {
	SkillLogger log.Logger
	Version     string
	// DataHome 是会话文件目录。
	DataHome string
	// ScratchRoot optionally overrides the desktop temporary directory for embedded sessions.
	ScratchRoot string
	// APIKey 从环境变量来，不经协议帧。会话没指定模型服务时用它。
	APIKey string
	// AppDB 是应用库（AIClaw 沿用的 SQLite：模型服务、插件、通道授权）的路径。
	// 空表示不开：那时 provider/* 与 plugin/* 都报错，会话只能走环境变量的 Key。
	// 插件文件放在它所在目录下的 plugins/。
	AppDB string
	// ModelsOnly opens the shared model store without starting desktop plugins or channels.
	ModelsOnly bool
	Mobile     bool
	// ProtectedPaths 是宿主追加的敏感路径，给通道会话用（桌面会话由宿主按会话传）。
	ProtectedPaths []string
	Logf           func(format string, args ...any)
}

type Server struct {
	mobileConfigMu sync.Mutex
	sessionCleanup sync.WaitGroup
	lifecycleMu    sync.Mutex
	lifecycleEpoch map[string]uint64
	closing        bool
	oauth          *mcpclient.OAuthManager
	submissionMu   sync.Mutex
	activeTurns    map[string]string
	turnCancels    map[string]context.CancelFunc
	queuedTurns    map[string][]queuedTurn
	sessionTitleMu sync.Mutex
	options        Options
	out            io.Writer
	writeMu        sync.Mutex
	sessions       map[string]*agent.Session
	sessMu         sync.Mutex

	timelines           map[string]*liveTimeline // guarded by writeMu
	timelineGeneration  uint64
	liveTimelineEnabled atomic.Bool

	// db 是会话库。整个进程共用一个连接池。
	db *store.Store
	// appDB 是应用库；Options.AppDB 为空时下面三个都是 nil。
	appDB     *gormstore.GormStore
	providers *providers.Store
	plugins   *pluginhost.Service
	search    *searchengines.Store
	// collab 是子 agent 的协作树（见 collab.go）。
	collab *collabHub

	// channelRoles 是宿主推来的角色配置，通道会话每轮开始前按它刷新（见 channel.go）。
	channelMu    sync.Mutex
	channelRoles protocol.RoleModels

	// 向宿主发出的请求，等它回。
	outboundID        atomic.Int64
	outboundPending   map[int64]chan frame
	outboundMu        sync.Mutex
	outboundApprovals map[int64]frame

	searchMu          sync.Mutex
	searches          map[string]*sessionSearch
	searchRetired     bool
	cancelledSearches map[string]time.Time
	shutdown          chan struct{}
}

// New 建服务端并打开会话库。
//
// 旧版的 sessions/*.json 会在这里一次性搬进库；原文件保留不删，
// 万一搬错了还能翻回去看。
func New(options Options, out io.Writer) (*Server, error) {
	if options.Logf == nil {
		options.Logf = func(string, ...any) {}
	}
	db, err := store.Open(options.DataHome)
	if err != nil {
		return nil, err
	}
	if err := db.RecoverSubmissions(context.Background()); err != nil {
		db.Close()
		return nil, err
	}
	if imported, err := store.ImportLegacy(context.Background(), db, options.DataHome); err != nil {
		options.Logf("导入旧会话失败：%v", err)
	} else if imported > 0 {
		options.Logf("已从旧的 JSON 文件导入 %d 个会话", imported)
	}
	server := &Server{
		options:         options,
		out:             out,
		sessions:        map[string]*agent.Session{},
		outboundPending: map[int64]chan frame{},
		shutdown:        make(chan struct{}),
		db:              db,
	}
	if !options.ModelsOnly && os.Getenv("AICLAW_SYSTEM_PROXY") == "1" {
		transport := http.DefaultTransport.(*http.Transport).Clone()
		transport.Proxy = server.systemProxy
		http.DefaultTransport = transport
	}
	oauthDir := options.DataHome
	if options.AppDB != "" && !options.ModelsOnly {
		oauthDir = filepath.Dir(options.AppDB)
	}
	server.oauth, err = mcpclient.NewOAuthManager(oauthDir)
	if err != nil {
		db.Close()
		return nil, err
	}
	server.collab = newCollabHub(server)
	if options.AppDB != "" {
		server.appDB, err = appdb.Open(options.AppDB)
		if err != nil {
			_ = db.Close()
			return nil, err
		}
		server.providers = providers.New(server.appDB)
		server.search = searchengines.New(server.appDB)
		if options.ModelsOnly {
			return server, nil
		}
		// 插件系统与通道。通道收到消息经 channelGateway 变成一轮，见 channel.go。
		server.plugins, err = pluginhost.New(context.Background(), server.appDB,
			filepath.Dir(options.AppDB), &channelGateway{server: server}, options.Logf)
		if err != nil {
			_ = server.appDB.Close()
			_ = db.Close()
			return nil, err
		}
	}
	return server, nil
}

// keyFor 是交给会话的 Key 解析器：指定了模型服务就到库里查，否则用环境变量。
func (s *Server) keyFor(model *protocol.ModelConfig) (string, error) {
	if model.ProviderID == 0 {
		return s.options.APIKey, nil
	}
	if s.providers == nil {
		return "", i18n.E("没有打开模型配置库，无法按模型服务取 Key")
	}
	return s.providers.Resolve(context.Background(), model)
}

type frame struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      json.RawMessage `json:"id,omitempty"`
	Method  string          `json:"method,omitempty"`
	Params  json.RawMessage `json:"params,omitempty"`
	Result  json.RawMessage `json:"result,omitempty"`
	Error   *rpcError       `json:"error,omitempty"`
}

type rpcError struct {
	Code    int    `json:"code"`
	Message string `json:"message"`
}

// Serve 读 stdin 直到 EOF 或收到 shutdown。
func (s *Server) Serve(ctx context.Context, in io.Reader) error {
	s.collab.setContext(ctx)
	scanner := bufio.NewScanner(in)
	scanner.Buffer(make([]byte, 0, 64*1024), 16*1024*1024)

	lines := make(chan []byte)
	go func() {
		defer close(lines)
		for scanner.Scan() {
			line := append([]byte(nil), scanner.Bytes()...)
			if len(line) > 0 {
				select {
				case lines <- line:
				case <-ctx.Done():
					return
				}
			}
		}
	}()

	for {
		select {
		case <-ctx.Done():
			s.closeAll()
			return nil
		case <-s.shutdown:
			s.closeAll()
			return nil
		case line, ok := <-lines:
			if !ok {
				s.closeAll()
				return scanner.Err()
			}
			var f frame
			if err := json.Unmarshal(line, &f); err != nil {
				s.writeError(nil, codeParseError, "invalid JSON")
				continue
			}
			// 有 id 且带 result/error 的是宿主对我们请求（审批）的回应。
			if f.Method == "" && len(f.ID) > 0 {
				s.resolveOutbound(f)
				continue
			}
			go s.dispatch(ctx, f)
		}
	}
}

func (s *Server) dispatch(ctx context.Context, f frame) {
	switch f.Method {
	case "mobile/mail/list", "mobile/mail/save", "mobile/mail/select", "mobile/mail/delete", "mobile/mail/test":
		if !s.options.Mobile {
			s.writeError(f.ID, codeInvalidParams, "mobile runtime required")
			return
		}
		result, err := s.mobileMail(ctx, f)
		if err != nil {
			s.writeError(f.ID, codeInvalidParams, err.Error())
			return
		}
		s.writeResult(f.ID, result)
	case "mobile/mcp/test", "mobile/mcp/save", "mobile/mcp/toggle", "mobile/mcp/delete":
		if !s.options.Mobile {
			s.writeError(f.ID, codeInvalidParams, "mobile runtime required")
			return
		}
		result, err := s.mobileMCP(ctx, f)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		s.writeResult(f.ID, result)
	case "mobile/mcp/catalog":
		if !s.options.Mobile {
			s.writeError(f.ID, codeInvalidParams, "mobile runtime required")
			return
		}
		result, err := s.mobileMCPCatalog(ctx, f)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		s.writeResult(f.ID, result)
	case "diagnostics/network":
		s.handleNetworkDiagnostics(ctx, f)
	case "session/work", "session/context", "session/fork", "session/recover", "session/queueEdit", "goal/set", "goal/update", "changes/list", "changes/undo":
		s.handleWork(ctx, f)
	case protocol.MethodInitialize:
		var params protocol.InitializeParams
		if json.Unmarshal(f.Params, &params) == nil && params.LiveTimeline {
			s.liveTimelineEnabled.Store(true)
		}
		s.writeResult(f.ID, protocol.InitializeResult{
			Version:  s.options.Version,
			DataHome: s.options.DataHome,
			Tools: []string{
				"read_file", "write_file", "edit_file", "list_dir", "search_files", "run_command",
				"read_office", "write_docx", "edit_docx", "write_xlsx", "write_pptx",
			},
		})
	case protocol.MethodUsageSummary:
		var params protocol.UsageSummaryParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		days := params.Days
		if days <= 0 || days > 366 {
			days = 30
		}
		// 「最近 N 天」从 N-1 天前的零点算起，含今天：选 7 天看到的就是 7 根柱子。
		now := time.Now()
		start := time.Date(now.Year(), now.Month(), now.Day(), 0, 0, 0, 0, time.Local).AddDate(0, 0, -(days - 1))
		summary, err := s.db.Usage(ctx, start, time.Local)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		s.writeResult(f.ID, summary)
	case protocol.MethodConfigLocale:
		var params protocol.ConfigLocaleParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		i18n.SetDefault(params.Locale)
		// 之后拉起的子进程（随内核分发的联网搜索 MCP server）跟着用新的语言。
		_ = os.Setenv("AICLAW_LOCALE", i18n.Default())
		s.writeResult(f.ID, struct{}{})
	case protocol.MethodChannelMedia:
		var params protocol.ChannelMediaParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		s.channelMu.Lock()
		s.channelRoles = params.Roles
		s.channelMu.Unlock()
		s.writeResult(f.ID, map[string]any{})
	case protocol.MethodSessionStart:
		s.handleSessionStart(ctx, f)
	case protocol.MethodSessionResume:
		s.handleSessionResume(ctx, f)
	case "mcp/oauth/login", "mcp/oauth/status", "mcp/oauth/logout":
		s.handleOAuth(ctx, f)
	case protocol.MethodMCPProbe:
		s.handleMCPProbe(ctx, f)
	case protocol.MethodAudioTranscribe:
		s.handleAudioTranscribe(ctx, f)
	case protocol.MethodProviderList, protocol.MethodProviderCreate, protocol.MethodProviderUpdate,
		protocol.MethodProviderDelete, protocol.MethodProviderDiscover, protocol.MethodProviderModels, protocol.MethodProviderAutoMark:
		s.handleProvider(ctx, f)
	case protocol.MethodPluginList, protocol.MethodPluginInstall, protocol.MethodPluginToggle,
		protocol.MethodPluginDelete, protocol.MethodPluginConfig, protocol.MethodPluginSetConfig,
		protocol.MethodPluginContrib, protocol.MethodChannelStatus, protocol.MethodChannelBindings,
		protocol.MethodChannelAuthorize, protocol.MethodChannelRevoke,
		protocol.MethodConnectionCreate, protocol.MethodConnectionRename, protocol.MethodConnectionDelete,
		protocol.MethodWeChatLoginStart, protocol.MethodWeChatLoginPoll, protocol.MethodEmailTest:
		s.handlePlugin(ctx, f)
	case protocol.MethodSearchList, protocol.MethodSearchCreate, protocol.MethodSearchUpdate,
		protocol.MethodSearchDelete, protocol.MethodSearchTest:
		s.handleSearch(ctx, f)
	case protocol.MethodSessionSearch:
		s.handleSessionSearch(ctx, f)
	case "session/search/cancel":
		var params struct {
			RequestID string `json:"requestId"`
		}
		if json.Unmarshal(f.Params, &params) != nil || params.RequestID == "" || len(params.RequestID) > 128 {
			s.writeError(f.ID, codeInvalidParams, "invalid search request id")
			return
		}
		s.searchMu.Lock()
		if search := s.searches["request:"+params.RequestID]; search != nil {
			search.cancel()
		} else {
			if s.cancelledSearches == nil {
				s.cancelledSearches = map[string]time.Time{}
			}
			now := time.Now()
			for id, expiry := range s.cancelledSearches {
				if now.After(expiry) {
					delete(s.cancelledSearches, id)
				}
			}
			if len(s.cancelledSearches) < 128 {
				s.cancelledSearches[params.RequestID] = now.Add(30 * time.Second)
			}
		}
		s.searchMu.Unlock()
		s.writeResult(f.ID, map[string]bool{"cancelled": true})
	case protocol.MethodSessionList:
		summaries, err := agent.List(ctx, s.db)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		if summaries == nil {
			summaries = []agent.Summary{}
		}
		for i := range summaries {
			if summaries[i].ParentID != "" {
				summaries[i].AgentStatus = s.collab.sessionStatus(summaries[i].ID)
			}
		}
		s.writeResult(f.ID, map[string]any{"sessions": summaries})
	case protocol.MethodSessionRename:
		s.handleSessionRename(ctx, f)
	case protocol.MethodSessionDelete:
		var params protocol.SessionIDParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		deleted, err := s.deleteSessionTree(ctx, params.SessionID)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		s.writeResult(f.ID, map[string]any{"deleted": deleted})
	case protocol.MethodSessionArchive:
		var params protocol.SessionArchiveParams
		if err := json.Unmarshal(f.Params, &params); err != nil || params.SessionID == "" {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		changed, err := s.archiveSessionTree(ctx, params.SessionID, params.Archived)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		s.writeResult(f.ID, map[string]any{"sessions": changed})
	case protocol.MethodSessionArchived:
		summaries, err := agent.ListArchived(ctx, s.db)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		if summaries == nil {
			summaries = []agent.Summary{}
		}
		s.writeResult(f.ID, map[string]any{"sessions": summaries})
	case protocol.MethodSessionConfigure:
		var params protocol.SessionConfigureParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		session := s.session(params.SessionID)
		if session == nil {
			s.writeError(f.ID, codeInvalidParams, i18n.D("会话不存在或尚未恢复：{id}", "id", params.SessionID))
			return
		}
		if params.ApprovalPolicy != "" {
			// Hold queue dispatch through validation and the durable policy checkpoint.
			s.submissionMu.Lock()
			defer s.submissionMu.Unlock()
			if strings.HasPrefix(params.SessionID, channelSessionPrefix) || params.Workspace != nil || params.Model.Model != "" || params.ReasoningEffort != nil {
				s.writeError(f.ID, codeInvalidParams, "policy changes require a desktop session and a policy-only request")
				return
			}
			if err := session.ConfigureApproval(ctx, params.ApprovalPolicy); err != nil {
				s.writeError(f.ID, codeInvalidParams, err.Error())
				return
			}
			s.writeResult(f.ID, map[string]any{"model": session.Model()})
			return
		}
		if params.ReasoningEffort != nil {
			if strings.HasPrefix(params.SessionID, channelSessionPrefix) || params.Workspace != nil || params.Model.Model != "" {
				s.writeError(f.ID, codeInvalidParams, "reasoning changes require a desktop session and a reasoning-only request")
				return
			}
			s.submissionMu.Lock()
			defer s.submissionMu.Unlock()
			if err := session.ConfigureReasoning(ctx, *params.ReasoningEffort); err != nil {
				s.writeError(f.ID, codeInvalidParams, err.Error())
				return
			}
			s.writeResult(f.ID, map[string]any{"model": session.Model()})
			return
		}
		if params.Workspace != nil {
			if err := session.SetWorkspace(*params.Workspace); err != nil {
				s.writeError(f.ID, codeInvalidParams, err.Error())
				return
			}
		}
		// 模型名为空表示这次只改工作区。
		if strings.TrimSpace(params.Model.Model) != "" {
			if err := session.Configure(params.Model); err != nil {
				s.writeError(f.ID, codeInvalidParams, err.Error())
				return
			}
		}
		// 立刻落盘：换完模型没发消息就退出应用的话，下次恢复要能记得。
		if err := session.Save(ctx, s.db); err != nil {
			s.options.Logf("保存会话失败：%v", err)
		}
		s.writeResult(f.ID, map[string]any{"model": session.Model()})
	case protocol.MethodSessionSnapshot:
		var params protocol.SessionIDParams
		if err := json.Unmarshal(f.Params, &params); err != nil || params.SessionID == "" || !s.tracksLiveTimeline() {
			s.writeError(f.ID, codeInvalidParams, "invalid timeline snapshot request")
			return
		}
		s.writeTimelineSnapshot(ctx, f.ID, params.SessionID)
	case protocol.MethodSessionHistory:
		var params protocol.SessionIDParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		session := s.session(params.SessionID)
		if session == nil {
			items, err := agent.StoredHistory(ctx, s.db, params.SessionID)
			if err != nil {
				s.writeError(f.ID, codeInternal, err.Error())
				return
			}
			s.writeResult(f.ID, protocol.SessionHistoryResult{Items: items})
			return
		}
		s.writeResult(f.ID, protocol.SessionHistoryResult{Items: session.History()})
	case protocol.MethodTurnStart:
		s.handleTurnStart(ctx, f)
	case protocol.MethodTurnInterrupt:
		var params protocol.TurnInterruptParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		s.writeResult(f.ID, map[string]any{"interrupted": s.interruptTurn(params)})
	case protocol.MethodShutdown:
		s.writeResult(f.ID, map[string]any{})
		close(s.shutdown)
	default:
		if len(f.ID) == 0 {
			return // 未知通知，忽略
		}
		s.writeError(f.ID, codeMethodNotFound, fmt.Sprintf("method %q not supported", f.Method))
	}
}

// handleAudioTranscribe 处理语音输入：一段录音 → 听写角色 → 文字。
//
// 放在请求循环之外的 goroutine 里：一段一分钟的录音听写要好几秒，不能让它把
// 同一条管道上的其他请求（会话事件、审批回应）堵住。
func (s *Server) handleAudioTranscribe(ctx context.Context, f frame) {
	var params protocol.AudioTranscribeParams
	if err := json.Unmarshal(f.Params, &params); err != nil {
		s.writeError(f.ID, codeInvalidParams, "invalid params")
		return
	}
	if !params.Role.Configured() {
		s.writeError(f.ID, codeInvalidParams, i18n.D("还没有配听写模型：到「配置 → 多模态」里选一个听写模型"))
		return
	}
	audio, err := base64.StdEncoding.DecodeString(params.Audio)
	if err != nil || len(audio) == 0 {
		s.writeError(f.ID, codeInvalidParams, i18n.D("音频数据不对"))
		return
	}
	go func() {
		config := protocol.ModelConfig{ProviderID: params.Role.ProviderID, Model: params.Role.Model}
		apiKey, err := s.keyFor(&config)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		client, err := llm.ForModel(config, apiKey)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		name := strings.TrimSpace(params.Name)
		if name == "" {
			name = "voice.wav"
		}
		text, err := client.Transcribe(ctx, params.Role.Model, name, audio)
		if err != nil {
			s.writeError(f.ID, codeInternal, i18n.D("听写失败：{err}", "err", err))
			return
		}
		s.writeResult(f.ID, protocol.AudioTranscribeResult{Text: strings.TrimSpace(text)})
	}()
}

// sessionOptions 是用户会话（不含通道会话）建起来时要接上的东西。
//
// 邮箱只接给用户自己的会话：通道会话的另一头是外部的人，不该能让助手去翻用户的信箱。
func (s *Server) sessionOptions(id string) []agent.Option {
	options := []agent.Option{agent.WithSkillLogger(s.options.SkillLogger), agent.WithScratchRoot(s.options.ScratchRoot)}
	if strings.HasPrefix(id, channelSessionPrefix) {
		return options
	}
	// 子 agent 同理只给用户自己的会话：外部的人不该能借助手在用户电脑上开一群 agent。
	options = append(options, agent.WithCollaboration(s.collab), agent.WithThreads(threadSource{server: s}), agent.WithMCPAuth(s.oauth.Token), agent.WithChildModels(s.childModelChoices))
	if s.search != nil {
		options = append(options, agent.WithWebSearch(s.searchTool))
	}
	if s.options.Mobile {
		options = append(options, agent.WithMailbox(s.mobileMailbox()), agent.WithMobileMCPResolver(s.resolveMobileMCP))
	}
	if s.plugins != nil {
		options = append(options, agent.WithMailbox(s.plugins.EmailAccount))
	}
	return options
}

func (s *Server) handleSessionStart(ctx context.Context, f frame) {
	var params protocol.SessionStartParams
	if err := json.Unmarshal(f.Params, &params); err != nil {
		s.writeError(f.ID, codeInvalidParams, "invalid params")
		return
	}
	if s.options.Mobile {
		state, err := s.loadMobileMail(ctx)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		params.MailboxAddress = state.Selected
	}
	id := fmt.Sprintf("s_%d", time.Now().UnixNano())
	started := time.Now()
	session, err := agent.New(ctx, id, params, s.keyFor, s.sessionOptions(id)...)
	if err != nil {
		s.writeError(f.ID, codeInternal, err.Error())
		return
	}
	// 开会话慢的时候，日志里以前只有「运行时 ready」，没有任何线索说慢在哪一段。
	s.options.Logf("开会话 %s：挂 MCP %dms（%s）+ 其余 %dms = 共 %dms",
		id, session.MountMS(), describeDials(session.MCPDials()),
		time.Since(started).Milliseconds()-session.MountMS(), time.Since(started).Milliseconds())
	s.lifecycleMu.Lock()
	defer s.lifecycleMu.Unlock()
	if s.closing || ctx.Err() != nil {
		session.Close()
		s.writeError(f.ID, codeInvalidParams, "runtime is closing")
		return
	}
	s.guard(session)
	s.sessMu.Lock()
	s.sessions[id] = session
	s.sessMu.Unlock()
	if err := session.Save(ctx, s.db); err != nil {
		s.options.Logf("保存会话失败：%v", err)
	}
	s.writeResult(f.ID, protocol.SessionStartResult{
		SessionID:       id,
		Tools:           session.Tools(),
		MCPStatus:       session.MCPStatus(),
		MCPStartup:      session.MCPStartup(),
		Model:           session.Model().Model,
		ProviderID:      session.Model().ProviderID,
		ReasoningEffort: session.Model().ReasoningEffort,
		Skills:          session.Skills(),
		FoldedTools:     session.FoldedTools(),
		Workspace:       session.Workspace(),
	})
}

func (s *Server) handleSessionResume(ctx context.Context, f frame) {
	s.sessionTitleMu.Lock()
	defer s.sessionTitleMu.Unlock()
	var params protocol.SessionResumeParams
	if err := json.Unmarshal(f.Params, &params); err != nil {
		s.writeError(f.ID, codeInvalidParams, "invalid params")
		return
	}
	if s.options.Mobile && params.Refresh != nil {
		state, err := s.loadMobileMail(ctx)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		params.Refresh.MailboxAddress = state.Selected
	}
	if strings.HasPrefix(params.SessionID, channelSessionPrefix) {
		refresh, err := s.channelSessionRefresh(ctx, params.SessionID, params.Refresh)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		params.Refresh = refresh
	}
	s.lifecycleMu.Lock()
	epoch := s.lifecycleEpoch[params.SessionID]
	archived, err := s.db.IsArchived(ctx, params.SessionID)
	closing := s.closing
	if err != nil || archived || closing {
		s.lifecycleMu.Unlock()
		s.writeError(f.ID, codeInvalidParams, "session is archived, missing or closing")
		return
	}
	s.submissionMu.Lock()
	var previous *agent.Session
	if existing := s.session(params.SessionID); existing != nil {
		if params.Refresh != nil && params.Refresh.RecoveryModel != nil {
			s.submissionMu.Unlock()
			s.lifecycleMu.Unlock()
			s.writeError(f.ID, codeInvalidParams, "session is already active; configure its model instead")
			return
		}
		// 已经在内存里的会话，配置没变就直接回它现在的样子。
		//
		// 变了就卸掉重来（跑着的时候不动它：把会话卸了，那一轮的事件就没有
		// 出口了）。重来之前先存一次——内核只在每轮结束后写库，不存的话
		// 最后那一轮的历史会跟着被卸掉的会话一起没。
		fresh := params.Refresh != nil && !existing.MountsMatch(*params.Refresh)
		// A submitted turn may not yet have entered RunTurn/Busy. Do not retire
		// the session its scheduled goroutine is about to use.
		running, err := s.db.HasRunningSubmission(ctx, params.SessionID)
		if err != nil {
			s.submissionMu.Unlock()
			s.lifecycleMu.Unlock()
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		if !fresh || existing.Busy() || running {
			activeTurn := s.activeTurns[params.SessionID]
			if activeTurn == "" {
				activeTurn = existing.ActiveTurn()
			}
			s.submissionMu.Unlock()
			s.lifecycleMu.Unlock()
			s.writeResult(f.ID, protocol.SessionStartResult{
				SessionID: existing.ID, TurnID: activeTurn, Tools: existing.Tools(),
				MCPStatus: existing.MCPStatus(), MCPStartup: existing.MCPStartup(), Model: existing.Model().Model,
				ProviderID: existing.Model().ProviderID, ReasoningEffort: existing.Model().ReasoningEffort,
				Skills: existing.Skills(), FoldedTools: existing.FoldedTools(), Workspace: existing.Workspace(),
			})
			return
		}
		if err := existing.Save(ctx, s.db); err != nil {
			s.submissionMu.Unlock()
			s.lifecycleMu.Unlock()
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		previous = existing
		s.dropSession(params.SessionID)
	}
	// Slow MCP mounting must not block submissions to unrelated sessions.
	s.submissionMu.Unlock()
	s.lifecycleMu.Unlock()
	loadStarted := time.Now()
	session, err := agent.Load(ctx, s.db, params.SessionID, s.keyFor, params.Refresh, s.sessionOptions(params.SessionID)...)
	if err != nil {
		s.writeError(f.ID, codeInternal, err.Error())
		return
	}
	session.KeepCodeModeState(previous)
	s.options.Logf("恢复会话 %s：挂 MCP %dms（%s）+ 其余 %dms = 共 %dms",
		params.SessionID, session.MountMS(), describeDials(session.MCPDials()),
		time.Since(loadStarted).Milliseconds()-session.MountMS(), time.Since(loadStarted).Milliseconds())
	s.lifecycleMu.Lock()
	defer s.lifecycleMu.Unlock()
	if s.closing || s.lifecycleEpoch[params.SessionID] != epoch || ctx.Err() != nil {
		session.Close()
		s.writeError(f.ID, codeInvalidParams, "session changed while restoring; retry after checking its state")
		return
	}
	s.guard(session)
	if err = session.RecoverInterrupted(); err == nil {
		err = session.Checkpoint()
	}
	if err != nil {
		session.Close()
		s.writeError(f.ID, codeInternal, err.Error())
		return
	}
	s.sessMu.Lock()
	s.sessions[session.ID] = session
	s.sessMu.Unlock()
	s.writeResult(f.ID, protocol.SessionStartResult{
		SessionID: session.ID, Tools: session.Tools(),
		MCPStatus: session.MCPStatus(), MCPStartup: session.MCPStartup(), Model: session.Model().Model,
		ProviderID: session.Model().ProviderID, ReasoningEffort: session.Model().ReasoningEffort,
		Skills: session.Skills(), FoldedTools: session.FoldedTools(), Workspace: session.Workspace(),
	})
}

func (s *Server) handleTurnStart(ctx context.Context, f frame) {
	var params protocol.TurnStartParams
	if err := json.Unmarshal(f.Params, &params); err != nil {
		s.writeError(f.ID, codeInvalidParams, "invalid params")
		return
	}
	if params.Mode != "" && params.Mode != "queue" && params.Mode != "steer" {
		s.writeError(f.ID, codeInvalidParams, "mode must be queue or steer")
		return
	}
	s.submissionMu.Lock()
	defer s.submissionMu.Unlock()
	session := s.session(params.SessionID)
	if session == nil {
		s.writeError(f.ID, codeInvalidParams, i18n.D("会话不存在或尚未恢复：{id}", "id", params.SessionID))
		return
	}
	if params.RequestID == "" {
		params.RequestID = fmt.Sprintf("request_%d", time.Now().UnixNano())
	}
	encoded, _ := json.Marshal(params)
	fingerprint := fmt.Sprintf("%x", sha256.Sum256(encoded))
	prior, err := s.db.Submission(ctx, params.SessionID, params.RequestID)
	if err == nil {
		// Retries can cross a time-zone change or come from an upgraded client.
		// Compare the submitted content using the original request's clock fields.
		retryHash := fingerprint
		var original protocol.TurnStartParams
		if prior.Fingerprint != retryHash && json.Unmarshal(prior.Payload, &original) == nil {
			retry := params
			retry.TimeZone, retry.UTCOffsetMinutes = original.TimeZone, original.UTCOffsetMinutes
			retryBody, _ := json.Marshal(retry)
			retryHash = fmt.Sprintf("%x", sha256.Sum256(retryBody))
		}
		if prior.Fingerprint != retryHash {
			s.writeError(f.ID, codeInvalidParams, "requestId already used for different input")
		} else {
			s.writeResult(f.ID, protocol.TurnStartResult{TurnID: prior.TurnID, Queued: prior.State == "queued"})
		}
		return
	}
	if !errors.Is(err, sql.ErrNoRows) {
		s.writeError(f.ID, codeInternal, err.Error())
		return
	}
	if params.IdleOnly {
		running, e := s.db.HasRunningSubmission(ctx, params.SessionID)
		pending, pe := s.db.PendingSubmissions(ctx, params.SessionID)
		goal, ge := session.Goal()
		var execution store.Execution
		_ = s.db.State(ctx, params.SessionID, "execution", &execution)
		if e != nil || pe != nil || ge != nil || running || session.Busy() || len(pending) > 0 || execution.State == "uncertain" || (goal != nil && goal.Status != "complete") {
			s.writeError(f.ID, codeInvalidParams, "Follow-up requires an idle session with no unfinished goal or recovery notice")
			return
		}
	}
	if err = session.Checkpoint(); err != nil {
		s.writeError(f.ID, codeInternal, err.Error())
		return
	}
	result := protocol.TurnStartResult{TurnID: fmt.Sprintf("t_%d", time.Now().UnixNano())}
	if err = s.db.AcceptSubmission(ctx, params.SessionID, store.Submission{RequestID: params.RequestID, TurnID: result.TurnID, Payload: encoded, Fingerprint: fingerprint}); err != nil {
		s.writeError(f.ID, codeInternal, err.Error())
		return
	}
	if params.Mode == "queue" {
		result.Queued, err = s.scheduleTurn(ctx, session, result.TurnID, params, false)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		s.writeResult(f.ID, result)
		s.notifyQueue(params.SessionID)
		return
	}
	if running, queued, enqueueErr := session.EnqueueDurable(params, func(turn string) error { return s.db.RelinkSubmission(ctx, params.SessionID, params.RequestID, turn) }); enqueueErr != nil {
		s.writeError(f.ID, codeInternal, enqueueErr.Error())
		return
	} else if queued {
		result.TurnID = running
		result.Queued = true
	}
	if !result.Queued {
		result.Queued, err = s.scheduleTurn(ctx, session, result.TurnID, params, false)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
	}
	s.writeResult(f.ID, result)

}

// dropSession 把会话从内存里摘掉并关掉它的 MCP 连接。存档不动。
// Caller holds submissionMu while replacing a mounted session.
func (s *Server) dropSession(id string) {
	if cancel := s.turnCancels[id]; cancel != nil {
		cancel()
	}
	delete(s.turnCancels, id)
	delete(s.activeTurns, id)
	delete(s.queuedTurns, id)
	s.retireSession(id)
}

// A mount that finished after shutdown took its snapshot cannot start a turn.
func (s *Server) mountSession(session *agent.Session) error {
	s.sessMu.Lock()
	defer s.sessMu.Unlock()
	if s.sessions == nil {
		return errors.New("runtime is closing")
	}
	s.sessions[session.ID] = session
	return nil
}

// Register retirement before removing the session from shutdown's snapshot.
func (s *Server) retireSession(id string) {
	s.sessMu.Lock()
	session := s.sessions[id]
	if session != nil {
		s.sessionCleanup.Add(1)
		delete(s.sessions, id)
	}
	s.sessMu.Unlock()
	if session != nil {
		defer s.sessionCleanup.Done()
		session.CloseWithCleanup(s.sessionCleanup.Go)
	}
}

// handleMCPProbe 试连一个 MCP server 并列出工具。
//
// 连不上不是协议错误，是那个 server 的事：结果里带 ok=false 和原因，
// 让宿主显示在那一条上。回 JSON-RPC error 的话，宿主只能弹个全局错误条，
// 而用户正盯着配置页上某一行想知道它通不通。
// mcpProbeTimeout 是试连的时限。宿主那边用户正等着一个「通/不通」，
// 比开会话时的挂载更该早点给结论。
const mcpProbeTimeout = 20 * time.Second

func (s *Server) handleMCPProbe(ctx context.Context, f frame) {
	var params protocol.MCPProbeParams
	if err := json.Unmarshal(f.Params, &params); err != nil {
		s.writeError(f.ID, codeInvalidParams, "invalid params")
		return
	}
	probeCtx, cancel := context.WithTimeout(ctx, mcpProbeTimeout)
	defer cancel()

	var token func(context.Context, string) (string, error)
	if params.Server.OAuth {
		token = func(ctx context.Context, rejected string) (string, error) {
			return s.oauth.Token(ctx, params.Server.URL, rejected)
		}
	}
	started := time.Now()
	client, err := mcpclient.Start(probeCtx, mcpclient.Config{
		AccessToken:    token,
		Command:        params.Server.Command,
		Args:           params.Server.Args,
		Env:            params.Server.Env,
		URL:            params.Server.URL,
		Headers:        params.Server.Headers,
		StartupTimeout: mcpProbeTimeout,
	})
	ms := time.Since(started).Milliseconds()
	if err != nil {
		s.writeResult(f.ID, protocol.MCPProbeResult{OK: false, Error: mcpclient.StartupFailure(err), DurationMS: &ms})
		return
	}
	defer client.Close()

	tools := make([]protocol.MCPToolInfo, 0, len(client.Tools()))
	for _, tool := range client.Tools() {
		tools = append(tools, protocol.MCPToolInfo{
			Name:        tool.Name,
			Description: tool.Description,
			ReadOnly:    tool.ReadOnly(),
		})
	}
	s.writeResult(f.ID, protocol.MCPProbeResult{OK: true, Tools: tools, DurationMS: &ms})
}

func (s *Server) session(id string) *agent.Session {
	s.sessMu.Lock()
	defer s.sessMu.Unlock()
	return s.sessions[id]
}

func (s *Server) closeAll() {
	s.searchMu.Lock()
	s.searchRetired = true
	for _, search := range s.searches {
		search.cancel()
	}
	s.searchMu.Unlock()
	s.lifecycleMu.Lock()
	if s.closing {
		s.lifecycleMu.Unlock()
		return
	}
	s.closing = true
	if s.oauth != nil {
		s.oauth.Close()
	}
	s.sessMu.Lock()
	sessions := s.sessions
	s.sessions = nil
	s.sessMu.Unlock()
	s.lifecycleMu.Unlock()
	for _, session := range sessions {
		session.CloseWithCleanup(s.sessionCleanup.Go)
	}
	// A finishing turn can still need the session locks and database after
	// publishing turn/completed. Join its cleanup without holding either lock.
	s.sessionCleanup.Wait()
	if s.db != nil {
		if err := s.db.Close(); err != nil {
			s.options.Logf("关闭会话库失败：%v", err)
		}
	}
	// 通道先停：它们还可能往库里写授权记录。
	if s.plugins != nil {
		s.plugins.Close()
	}
	if s.appDB != nil {
		if err := s.appDB.Close(); err != nil {
			s.options.Logf("关闭应用库失败：%v", err)
		}
	}
}

// handleSearch 处理 search/* 五个方法。搜索引擎的增删改查与试搜。
func (s *Server) handleSearch(ctx context.Context, f frame) {
	if s.search == nil {
		s.writeError(f.ID, codeInternal, i18n.D("没有打开应用库（启动时未传 --app-db）"))
		return
	}
	switch f.Method {
	case protocol.MethodSearchList:
		list, err := s.search.List(ctx)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		s.writeResult(f.ID, map[string]any{"engines": list})
	case protocol.MethodSearchCreate:
		var params protocol.SearchEngineCreateParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		created, err := s.search.Create(ctx, params)
		if err != nil {
			s.writeError(f.ID, codeInvalidParams, err.Error())
			return
		}
		s.writeResult(f.ID, created)
	case protocol.MethodSearchUpdate:
		var params protocol.SearchEngineUpdateParams
		if err := json.Unmarshal(f.Params, &params); err != nil || params.ID == 0 {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		updated, err := s.search.Update(ctx, params)
		if err != nil {
			s.writeError(f.ID, codeInvalidParams, err.Error())
			return
		}
		s.writeResult(f.ID, updated)
	case protocol.MethodSearchDelete:
		var params protocol.SearchEngineIDParams
		if err := json.Unmarshal(f.Params, &params); err != nil || params.ID == 0 {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		if err := s.search.Delete(ctx, params.ID); err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		s.writeResult(f.ID, map[string]any{})
	case protocol.MethodSearchTest:
		var params protocol.SearchEngineTestParams
		if err := json.Unmarshal(f.Params, &params); err != nil || params.ID == 0 {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		result, err := s.search.Test(ctx, params)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		if result.Results == nil {
			result.Results = []protocol.SearchHit{}
		}
		s.writeResult(f.ID, result)
	}
}

// handlePlugin 处理 plugin/*、channel/*、wechat/* 方法。都是配置页上的操作。
func (s *Server) handlePlugin(ctx context.Context, f frame) {
	if s.plugins == nil {
		s.writeError(f.ID, codeInternal, i18n.D("没有打开应用库（启动时未传 --app-db）"))
		return
	}
	fail := func(code int, err error) { s.writeError(f.ID, code, err.Error()) }
	switch f.Method {
	case protocol.MethodPluginList:
		list, err := s.plugins.List(ctx)
		if err != nil {
			fail(codeInternal, err)
			return
		}
		s.writeResult(f.ID, map[string]any{"plugins": list})
	case protocol.MethodPluginInstall:
		var params protocol.PluginInstallParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		installed, err := s.plugins.Install(ctx, params.Path)
		if err != nil {
			fail(codeInvalidParams, err)
			return
		}
		s.writeResult(f.ID, installed)
	case protocol.MethodPluginToggle:
		var params protocol.PluginToggleParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		if err := s.plugins.Toggle(ctx, params.UUID, params.Enabled); err != nil {
			fail(codeInvalidParams, err)
			return
		}
		s.writeResult(f.ID, map[string]any{})
	case protocol.MethodPluginDelete:
		var params protocol.PluginUUIDParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		if err := s.plugins.Delete(ctx, params.UUID); err != nil {
			fail(codeInvalidParams, err)
			return
		}
		s.writeResult(f.ID, map[string]any{})
	case protocol.MethodPluginConfig:
		var params protocol.PluginConfigParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		fields, err := s.plugins.ConfigFields(ctx, params.UUID, params.ConnectionID)
		if err != nil {
			fail(codeInvalidParams, err)
			return
		}
		s.writeResult(f.ID, protocol.PluginConfigResult{Fields: fields})
	case protocol.MethodPluginSetConfig:
		var params protocol.PluginSetConfigParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		if err := s.plugins.SetConfig(ctx, params.UUID, params.ConnectionID, params.Key, params.Value); err != nil {
			fail(codeInvalidParams, err)
			return
		}
		s.writeResult(f.ID, map[string]any{})
	case protocol.MethodConnectionCreate:
		var params protocol.ConnectionCreateParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		view, err := s.plugins.CreateConnection(ctx, params.PluginUUID, params.Name)
		if err != nil {
			fail(codeInvalidParams, err)
			return
		}
		s.writeResult(f.ID, view)
	case protocol.MethodConnectionRename:
		var params protocol.ConnectionRenameParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		if err := s.plugins.RenameConnection(ctx, params.UUID, params.Name); err != nil {
			fail(codeInvalidParams, err)
			return
		}
		s.writeResult(f.ID, map[string]any{})
	case protocol.MethodConnectionDelete:
		var params protocol.PluginUUIDParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		if err := s.plugins.DeleteConnection(ctx, params.UUID); err != nil {
			fail(codeInvalidParams, err)
			return
		}
		s.writeResult(f.ID, map[string]any{})
	case protocol.MethodPluginContrib:
		contributions, err := s.plugins.Contributions(ctx)
		if err != nil {
			fail(codeInternal, err)
			return
		}
		s.writeResult(f.ID, contributions)
	case protocol.MethodChannelStatus:
		s.writeResult(f.ID, map[string]any{"channels": s.plugins.ChannelStatus()})
	case protocol.MethodChannelBindings:
		bindings, err := s.plugins.Bindings(ctx)
		if err != nil {
			fail(codeInternal, err)
			return
		}
		s.writeResult(f.ID, map[string]any{"bindings": bindings})
	case protocol.MethodChannelAuthorize:
		var params protocol.ChannelAuthorizeParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		if err := s.plugins.Authorize(ctx, params); err != nil {
			fail(codeInvalidParams, err)
			return
		}
		s.writeResult(f.ID, map[string]any{})
	case protocol.MethodChannelRevoke:
		var params protocol.ChannelBindingKey
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		if err := s.plugins.Revoke(ctx, params); err != nil {
			fail(codeInvalidParams, err)
			return
		}
		s.writeResult(f.ID, map[string]any{})
	case protocol.MethodWeChatLoginStart:
		result, err := s.plugins.WeChatLoginStart(ctx)
		if err != nil {
			fail(codeInternal, err)
			return
		}
		s.writeResult(f.ID, result)
	case protocol.MethodEmailTest:
		var params protocol.PluginUUIDParams
		if err := json.Unmarshal(f.Params, &params); err != nil || params.UUID == "" {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		s.writeResult(f.ID, s.plugins.TestEmail(ctx, params.UUID))
	case protocol.MethodWeChatLoginPoll:
		var params protocol.WeChatLoginPollParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		result, err := s.plugins.WeChatLoginPoll(ctx, params)
		if err != nil {
			fail(codeInternal, err)
			return
		}
		s.writeResult(f.ID, result)
	}
}

// handleProvider 处理 provider/* 五个方法。都是配置页上的同步操作，没有会话上下文。
func (s *Server) handleProvider(ctx context.Context, f frame) {
	if s.providers == nil {
		s.writeError(f.ID, codeInternal, i18n.D("没有打开模型配置库（启动时未传 --app-db）"))
		return
	}
	switch f.Method {
	case protocol.MethodProviderList:
		list, err := s.providers.List(ctx)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		s.writeResult(f.ID, protocol.ProviderListResult{Providers: list})
	case protocol.MethodProviderCreate:
		var params protocol.ProviderCreateParams
		if err := json.Unmarshal(f.Params, &params); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		created, err := s.providers.Create(ctx, params)
		if err != nil {
			s.writeError(f.ID, codeInvalidParams, err.Error())
			return
		}
		s.writeResult(f.ID, created)
	case protocol.MethodProviderUpdate:
		var params protocol.ProviderUpdateParams
		if err := json.Unmarshal(f.Params, &params); err != nil || params.ID == 0 {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		updated, err := s.providers.Update(ctx, params)
		if err != nil {
			s.writeError(f.ID, codeInvalidParams, err.Error())
			return
		}
		s.writeResult(f.ID, updated)
	case protocol.MethodProviderDelete:
		var params protocol.ProviderIDParams
		if err := json.Unmarshal(f.Params, &params); err != nil || params.ID == 0 {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		if err := s.providers.Delete(ctx, params.ID); err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		s.writeResult(f.ID, map[string]any{})
	case protocol.MethodProviderAutoMark:
		var params protocol.ProviderIDParams
		if err := json.Unmarshal(f.Params, &params); err != nil || params.ID == 0 {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		result, err := s.providers.AutoMark(ctx, params.ID)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		s.writeResult(f.ID, result)
	case protocol.MethodProviderDiscover:
		var draft protocol.ProviderCreateParams
		if err := json.Unmarshal(f.Params, &draft); err != nil {
			s.writeError(f.ID, codeInvalidParams, "invalid provider")
			return
		}
		local := model.ProviderType(draft.Type).IsLocal()
		endpoint, err := url.Parse(draft.BaseURL)
		if !local && (err != nil || endpoint.Scheme != "https" || endpoint.Hostname() == "" || endpoint.User != nil) {
			s.writeError(f.ID, codeInvalidParams, "HTTPS endpoint required")
			return
		}
		client, err := llm.ForModel(protocol.ModelConfig{BaseURL: draft.BaseURL, APIProtocol: draft.APIProtocol, ServiceProfile: draft.Type}, strings.TrimSpace(draft.APIKey))
		if err != nil {
			s.writeError(f.ID, codeInvalidParams, err.Error())
			return
		}
		deadline, cancel := context.WithTimeout(ctx, 15*time.Second)
		defer cancel()
		names, caps, err := client.ListModelsAndMetadata(deadline)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		s.writeResult(f.ID, protocol.ProviderModelsResult{Models: names, Capabilities: caps})
	case protocol.MethodProviderModels:
		var params protocol.ProviderIDParams
		if err := json.Unmarshal(f.Params, &params); err != nil || params.ID == 0 {
			s.writeError(f.ID, codeInvalidParams, "invalid params")
			return
		}
		catalog, err := s.providers.FetchModels(ctx, params.ID)
		if err != nil {
			s.writeError(f.ID, codeInternal, err.Error())
			return
		}
		s.writeResult(f.ID, catalog)
	}
}

// ---------- 向宿主发请求（审批） ----------

func (s *Server) requestHost(ctx context.Context, method string, params any) (json.RawMessage, error) {
	id := s.outboundID.Add(1)
	paramsRaw, err := json.Marshal(params)
	if err != nil {
		return nil, err
	}
	ch := make(chan frame, 1)
	idRaw, _ := json.Marshal(id)
	request := frame{JSONRPC: "2.0", ID: idRaw, Method: method, Params: paramsRaw}
	s.outboundMu.Lock()
	s.outboundPending[id] = ch
	if s.tracksLiveTimeline() && method == protocol.RequestApproval {
		if s.outboundApprovals == nil {
			s.outboundApprovals = make(map[int64]frame)
		}
		s.outboundApprovals[id] = request
	}
	s.outboundMu.Unlock()

	s.write(request)

	select {
	case result := <-ch:
		if result.Error != nil {
			return nil, fmt.Errorf("host %s (%d): %s", method, result.Error.Code, result.Error.Message)
		}
		return result.Result, nil
	case <-ctx.Done():
		s.outboundMu.Lock()
		_, pending := s.outboundPending[id]
		delete(s.outboundPending, id)
		delete(s.outboundApprovals, id)
		s.outboundMu.Unlock()
		if pending {
			params, _ := json.Marshal(map[string]any{"id": id, "method": method})
			s.write(frame{JSONRPC: "2.0", Method: "host/requestCancelled", Params: params})
		}
		return nil, ctx.Err()
	}
}

func (s *Server) resolveOutbound(f frame) {
	var id int64
	if err := json.Unmarshal(f.ID, &id); err != nil {
		return
	}
	s.outboundMu.Lock()
	ch, ok := s.outboundPending[id]
	if ok {
		delete(s.outboundPending, id)
		delete(s.outboundApprovals, id)
	}
	s.outboundMu.Unlock()
	if !ok {
		return
	}
	ch <- f
}

// emitter 把 agent 的事件翻成协议帧。
type emitter struct {
	server *Server
}

func (e *emitter) Notify(method string, params any) {
	raw, err := json.Marshal(params)
	if err != nil {
		e.server.options.Logf("编码通知失败：%v", err)
		return
	}
	e.server.write(frame{JSONRPC: "2.0", Method: method, Params: raw})
	if method == protocol.NotifyTurnCompleted {
		var completed protocol.TurnNotification
		if json.Unmarshal(raw, &completed) == nil {
			e.server.advanceQueue(completed)
		}
	}
}

func (e *emitter) RequestApproval(
	ctx context.Context,
	params protocol.ApprovalRequestParams,
) (protocol.ApprovalResponse, error) {
	// 审批不能无限等：用户离开了、宿主崩了，轮次都得能收尾。
	approvalCtx, cancel := context.WithTimeout(ctx, 30*time.Minute)
	defer cancel()
	raw, err := e.server.requestHost(approvalCtx, protocol.RequestApproval, params)
	if err != nil {
		if errors.Is(err, context.DeadlineExceeded) {
			return protocol.ApprovalResponse{}, i18n.E("等待确认超时，已按拒绝处理")
		}
		return protocol.ApprovalResponse{}, err
	}
	var response struct {
		Approved *bool                  `json:"approved"`
		Scope    protocol.ApprovalScope `json:"scope"`
	}
	if err := json.Unmarshal(raw, &response); err != nil {
		return protocol.ApprovalResponse{}, fmt.Errorf("%s%w", i18n.D("审批回应格式不对："), err)
	}
	if response.Approved == nil {
		return protocol.ApprovalResponse{}, i18n.E("审批回应缺少决定")
	}
	return protocol.ApprovalResponse{Approved: *response.Approved, Scope: response.Scope}, nil
}

// RequestComputer 请宿主代做一次屏幕操作。
//
// 超时比审批短得多：截屏和点击都是毫秒级的动作，卡住多半是宿主那边出了问题，
// 不该让整轮跟着挂。审批的三十分钟是在等人，这里没有人可等。
func (e *emitter) RequestComputer(
	ctx context.Context,
	params protocol.ComputerRequestParams,
) (protocol.ComputerResult, error) {
	actionCtx, cancel := context.WithTimeout(ctx, 60*time.Second)
	defer cancel()
	raw, err := e.server.requestHost(actionCtx, protocol.RequestComputer, params)
	if err != nil {
		if errors.Is(err, context.DeadlineExceeded) {
			return protocol.ComputerResult{}, i18n.E("屏幕操作超时（60 秒）")
		}
		return protocol.ComputerResult{}, err
	}
	var result protocol.ComputerResult
	if err := json.Unmarshal(raw, &result); err != nil {
		return protocol.ComputerResult{}, fmt.Errorf("%s%w", i18n.D("屏幕操作回应格式不对："), err)
	}
	return result, nil
}

// RequestBrowser 请宿主在浏览器窗口里做一步。
//
// 超时比屏幕操作长：打开一个网页要等它加载完，慢的站点十几秒是常态。
func (e *emitter) RequestBrowser(
	ctx context.Context,
	params protocol.BrowserRequestParams,
) (protocol.BrowserResult, error) {
	actionCtx, cancel := context.WithTimeout(ctx, 90*time.Second)
	defer cancel()
	raw, err := e.server.requestHost(actionCtx, protocol.RequestBrowser, params)
	if err != nil {
		if errors.Is(err, context.DeadlineExceeded) {
			return protocol.BrowserResult{}, i18n.E("浏览器操作超时（90 秒）")
		}
		return protocol.BrowserResult{}, err
	}
	var result protocol.BrowserResult
	if err := json.Unmarshal(raw, &result); err != nil {
		return protocol.BrowserResult{}, fmt.Errorf("%s%w", i18n.D("浏览器操作回应格式不对："), err)
	}
	return result, nil
}

// RequestUserInput 请用户回答模型提的一个问题。
//
// 等的是人，与审批同一个上限：用户离开了、宿主崩了，轮次也得能收尾。
func (e *emitter) RequestUserInput(
	ctx context.Context,
	params protocol.UserInputRequestParams,
) (protocol.UserInputResponse, error) {
	askCtx, cancel := context.WithTimeout(ctx, 30*time.Minute)
	defer cancel()
	raw, err := e.server.requestHost(askCtx, protocol.RequestUserInput, params)
	if err != nil {
		if errors.Is(err, context.DeadlineExceeded) {
			return protocol.UserInputResponse{}, i18n.E("等了 30 分钟用户没有回答")
		}
		return protocol.UserInputResponse{}, err
	}
	var response protocol.UserInputResponse
	if err := json.Unmarshal(raw, &response); err != nil {
		return protocol.UserInputResponse{}, fmt.Errorf("%s%w", i18n.D("回答的格式不对："), err)
	}
	return response, nil
}

// RequestSchedule 请宿主管理定时任务。都是改配置文件，几秒内就该回来。
func (e *emitter) RequestSchedule(
	ctx context.Context,
	params protocol.ScheduleRequestParams,
) (protocol.ScheduleResult, error) {
	actionCtx, cancel := context.WithTimeout(ctx, 30*time.Second)
	defer cancel()
	raw, err := e.server.requestHost(actionCtx, protocol.RequestSchedule, params)
	if err != nil {
		return protocol.ScheduleResult{}, err
	}
	var result protocol.ScheduleResult
	if err := json.Unmarshal(raw, &result); err != nil {
		return protocol.ScheduleResult{}, fmt.Errorf("%s%w", i18n.D("定时任务回应格式不对："), err)
	}
	return result, nil
}

// describeDials 把各个 server 的耗时排成一行。
//
// 并发挂载之后总耗时等于最慢的那一个，只报「4 个」说不出是谁——实测出现过一次
// 14.7 秒，而日志里没有任何线索指向具体哪个 server。列表已经按耗时倒序，
// 第一个就是罪魁；快的那些折成一句，免得四个 server 写成一行长的。
func describeDials(dials []agent.MCPDial) string {
	if len(dials) == 0 {
		return "0 个"
	}
	parts := make([]string, 0, len(dials))
	quick := 0
	for _, dial := range dials {
		switch {
		case dial.Failed:
			parts = append(parts, dial.Name+" 失败")
		case dial.Took >= 200*time.Millisecond:
			parts = append(parts, fmt.Sprintf("%s %dms", dial.Name, dial.Took.Milliseconds()))
		default:
			quick++
		}
	}
	if quick > 0 {
		parts = append(parts, fmt.Sprintf("另 %d 个均 <200ms", quick))
	}
	return fmt.Sprintf("%d 个：%s", len(dials), strings.Join(parts, "，"))
}

// ---------- 写出 ----------

func (s *Server) writeResult(id json.RawMessage, result any) {
	raw, err := json.Marshal(result)
	if err != nil {
		s.writeError(id, codeInternal, err.Error())
		return
	}
	s.write(frame{JSONRPC: "2.0", ID: id, Result: raw})
}

func (s *Server) writeError(id json.RawMessage, code int, message string) {
	if len(id) == 0 {
		id = json.RawMessage("null")
	}
	s.write(frame{JSONRPC: "2.0", ID: id, Error: &rpcError{Code: code, Message: message}})
}

func (s *Server) write(f frame) {
	s.writeMu.Lock()
	defer s.writeMu.Unlock()
	if s.tracksLiveTimeline() {
		s.captureTimeline(f)
	}
	s.writeLocked(f)
}

func (s *Server) writeLocked(f frame) {
	encoded, err := json.Marshal(f)
	if err != nil {
		s.options.Logf("编码帧失败：%v", err)
		return
	}
	if _, err := s.out.Write(append(encoded, '\n')); err != nil {
		s.options.Logf("写出失败：%v", err)
	}
}

// DefaultAppDB 是默认的模型配置库：AIClaw 旧版就放在 ~/.aiclaw/aiclaw.db，
// 沿用这个位置，升级上来的用户配过的模型服务原样可用。
func DefaultAppDB() string {
	home, err := os.UserHomeDir()
	if err != nil {
		return ""
	}
	return filepath.Join(home, ".aiclaw", "aiclaw.db")
}

// DefaultDataHome 是默认的数据目录。宿主通常会显式传，这里只做兜底。
func DefaultDataHome() string {
	home, err := os.UserHomeDir()
	if err != nil {
		return ".claw-agent"
	}
	return filepath.Join(home, ".claw-agent")
}

func (e *emitter) RequestAppConfig(ctx context.Context, params protocol.AppConfigRequest) (protocol.AppConfigResult, error) {
	actionCtx, cancel := context.WithTimeout(ctx, 30*time.Minute)
	defer cancel()
	raw, err := e.server.requestHost(actionCtx, "appConfig/request", params)
	if err != nil {
		return protocol.AppConfigResult{}, err
	}
	var result protocol.AppConfigResult
	err = json.Unmarshal(raw, &result)
	return result, err
}

func (e *emitter) RequestAttachment(ctx context.Context, params protocol.AttachmentRequest) (protocol.AttachmentResult, error) {
	actionCtx, cancel := context.WithTimeout(ctx, 2*time.Minute)
	defer cancel()
	raw, err := e.server.requestHost(actionCtx, "attachment/request", params)
	if err != nil {
		return protocol.AttachmentResult{}, err
	}
	var result protocol.AttachmentResult
	err = json.Unmarshal(raw, &result)
	return result, err
}
