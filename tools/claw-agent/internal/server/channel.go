package server

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"sync"
	"time"

	"github.com/chowyu12/aiclaw/internal/i18n"
	"github.com/chowyu12/aiclaw/internal/model"
	pluginpkg "github.com/chowyu12/aiclaw/internal/plugin"
	legacy "github.com/chowyu12/aiclaw/internal/protocol"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/agent"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/protocol"
)

// channelGateway 把通道（微信、企业微信）收到的消息变成一轮对话。
//
// 这是入站消息变成一轮的**唯一**入口，它守两条规则：没见过的外部会话只记下来
// 等用户放行，不服务；放行后使用该外部会话保存的审批模式，默认无人值守，
// 只有桌面用户明确选择的会话才使用全部放行。
//
// 通道插件是按旧版的事件模型（internal/protocol.Event）写的，这里把内核的
// 通知翻成那几种事件，插件代码一行不用改。
type channelGateway struct {
	server *Server
}

// 通道会话的 id 前缀，与桌面会话（s_）区分开，侧边栏里一眼能认出来。
const channelSessionPrefix = "c_"

// Submit 实现 plugin.Gateway。
func (g *channelGateway) Submit(ctx context.Context, pluginUUID string, message pluginpkg.Inbound, observe func(legacy.Event) error) error {
	s := g.server
	channelID := strings.TrimSpace(message.ChannelID)
	externalKey := strings.TrimSpace(message.ExternalKey)
	connectionID := strings.TrimSpace(message.ConnectionID)
	if pluginUUID == "" || channelID == "" || externalKey == "" {
		return i18n.E("入站消息缺少插件、通道或会话标识")
	}
	// 放行记录按连接分开：同一个人找两个微信号，是两条记录、两个会话。
	binding, err := s.appDB.GetChannelBinding(ctx, pluginUUID, channelID, connectionID, externalKey)
	if err != nil {
		return err
	}
	if binding == nil {
		// 第一次见到这个外部会话：记下来让用户去放行，这次什么都不做。
		pending := &model.ChannelBinding{
			PluginUUID: pluginUUID, ChannelID: channelID, ConnectionID: connectionID, ExternalKey: externalKey,
			DisplayName: strings.TrimSpace(message.DisplayName), Allowed: false,
			LastMessage: time.Now(),
		}
		if err := s.appDB.SaveChannelBinding(ctx, pending); err != nil {
			return err
		}
		return pluginpkg.ErrBindingNotAllowed
	}
	binding.LastMessage = time.Now()
	if !binding.Allowed {
		if err := s.appDB.SaveChannelBinding(ctx, binding); err != nil {
			return err
		}
		return pluginpkg.ErrBindingNotAllowed
	}
	if binding.ProviderID == 0 || strings.TrimSpace(binding.ModelName) == "" {
		return i18n.E("会话「{name}」还没选模型", "name", bindingLabel(binding))
	}

	session, err := g.sessionFor(ctx, binding)
	if err != nil {
		return err
	}
	if err := s.appDB.SaveChannelBinding(ctx, binding); err != nil {
		return err
	}
	if session.Busy() {
		// 通道自己按会话串行派发，正常到不了这里；到了也别把输入排进队列——
		// 排队的输入没有出口，发消息的人会等一个永远不来的回复。
		return i18n.E("上一条消息还在处理")
	}

	g.applyMedia(ctx, session, binding)
	text, images, audioPaths := g.prepareAttachments(session.ID, message)
	if strings.TrimSpace(text) == "" && len(images) == 0 && len(audioPaths) == 0 {
		return i18n.E("这条消息里没有能交给助手的内容")
	}

	turnID := fmt.Sprintf("t_%d", time.Now().UnixNano())
	emitter := &channelEmitter{server: s, observe: observe, kinds: map[string]protocol.ItemKind{}}
	session.RunTurn(ctx, turnID, text, images, audioPaths, emitter)
	if err := session.Save(ctx, s.db); err != nil {
		s.options.Logf("保存通道会话失败：%v", err)
	}
	return emitter.err
}

// sessionFor 找到或建出一个外部会话对应的本地会话。
//
// 会话是持久的（存在会话库里，桌面端的侧边栏也能看到它的历史），所以同一个
// 外部会话多次来消息接的是同一段上下文。模型来自放行时的选择，不跟桌面默认值走。
func (g *channelGateway) sessionFor(ctx context.Context, binding *model.ChannelBinding) (*agent.Session, error) {
	s := g.server
	s.sessionTitleMu.Lock()
	defer s.sessionTitleMu.Unlock()
	if id := strings.TrimSpace(binding.ThreadUUID); id != "" {
		refresh, err := s.channelSessionRefresh(ctx, id, nil)
		if err != nil {
			return nil, err
		}
		if existing := s.session(id); existing != nil {
			if existing.Busy() || existing.MountsMatch(*refresh) {
				return existing, nil
			}
			if err := existing.Save(ctx, s.db); err != nil {
				return nil, err
			}
			s.dropSession(id)
		}
		loaded, err := agent.Load(ctx, s.db, id, s.keyFor, refresh)
		if err == nil {
			s.guard(loaded)
			if err := s.mountSession(loaded); err != nil {
				loaded.Close()
				return nil, err
			}
			return loaded, nil
		}
		// 旧会话丢了（用户删了它）就重建一个，别让这个外部会话从此聊不了。
		s.options.Logf("通道会话 %s 恢复失败，重建：%v", id, err)
	}
	servers, err := s.channelSearchServers(ctx)
	if err != nil {
		return nil, err
	}
	id := channelSessionPrefix + fmt.Sprint(time.Now().UnixNano())
	session, err := agent.New(ctx, id, protocol.SessionStartParams{
		Model:          protocol.ModelConfig{ProviderID: binding.ProviderID, Model: binding.ModelName},
		ApprovalPolicy: channelApprovalPolicy(binding),
		MCPServers:     servers,
		ProtectedPaths: s.options.ProtectedPaths,
	}, s.keyFor)
	if err != nil {
		return nil, err
	}
	s.guard(session)
	session.Title = g.sessionTitle(ctx, binding)
	if err := s.mountSession(session); err != nil {
		session.Close()
		return nil, err
	}
	if err := session.Save(ctx, s.db); err != nil {
		return nil, err
	}
	binding.ThreadUUID = id
	return session, nil
}

// sessionTitle 是通道会话的标题：连接名 · 对方。几个微信号、几个企微机器人同时在用时，
// 侧边栏里看得出是哪个连接上的谁。对方的名字已经以连接名开头（升级迁移出来的
// 「企业微信」连接，对方是「企业微信 张三」）就不重复。
func (g *channelGateway) sessionTitle(ctx context.Context, binding *model.ChannelBinding) string {
	label := bindingLabel(binding)
	connections, err := g.server.appDB.ListChannelConnections(ctx, binding.PluginUUID)
	if err != nil {
		return label
	}
	for _, connection := range connections {
		if connection.UUID != binding.ConnectionID {
			continue
		}
		name := strings.TrimSpace(connection.Name)
		if name == "" || strings.HasPrefix(label, name) {
			return label
		}
		return name + " · " + label
	}
	return label
}

func bindingLabel(binding *model.ChannelBinding) string {
	if name := strings.TrimSpace(binding.DisplayName); name != "" {
		return name
	}
	return binding.ChannelID + ":" + binding.ExternalKey
}

// channelEmitter 把内核的通知翻成通道插件认的事件。
//
// 只翻三种：模型正文的增量（流式回复用）、轮次完成（带最终正文）、轮次失败。
// 工具步骤不翻——对聊天窗口另一头的人来说那是噪音。
type channelEmitter struct {
	server  *Server
	observe func(legacy.Event) error

	mu    sync.Mutex
	kinds map[string]protocol.ItemKind
	final string
	// err 是 observe 第一次报的错；通道据此知道回复没送出去。
	err error
}

func (e *channelEmitter) Notify(method string, params any) {
	e.mu.Lock()
	defer e.mu.Unlock()
	switch method {
	case protocol.NotifyItemStarted:
		if n, ok := params.(protocol.ItemNotification); ok {
			e.kinds[n.Item.ID] = n.Item.Kind
		}
	case protocol.NotifyItemDelta:
		n, ok := params.(protocol.ItemDeltaNotification)
		if !ok || e.kinds[n.ItemID] != protocol.ItemAgentMessage {
			return
		}
		e.emit(legacy.Event{Kind: legacy.EventAssistantDelta, Delta: n.Delta})
	case protocol.NotifyItemCompleted:
		if n, ok := params.(protocol.ItemNotification); ok && n.Item.Kind == protocol.ItemAgentMessage {
			e.final = n.Item.Text
		}
	case protocol.NotifyTurnCompleted:
		n, ok := params.(protocol.TurnNotification)
		if !ok {
			return
		}
		if e.server != nil {
			defer e.server.advanceQueue(n)
		}
		if n.Error != "" {
			e.emit(legacy.Event{Kind: legacy.EventTurnFailed, Error: n.Error})
			return
		}
		e.emit(legacy.Event{Kind: legacy.EventTurnCompleted, Output: e.final})
	}
}

func (e *channelEmitter) emit(event legacy.Event) {
	if e.observe == nil {
		return
	}
	if err := e.observe(event); err != nil && e.err == nil {
		e.err = err
	}
}

// RequestApproval 通道不弹审批：无人值守直接拒绝，全部放行由策略在调用前放过。
// 万一调到了也按拒绝处理——另一头没有人能点「允许」。
func (e *channelEmitter) RequestApproval(context.Context, protocol.ApprovalRequestParams) (protocol.ApprovalResponse, error) {
	return protocol.ApprovalResponse{}, i18n.E("通道会话无人值守，需要确认的操作不执行")
}

// RequestComputer 同理：屏幕操作只能由桌面会话发起。
func (e *channelEmitter) RequestComputer(context.Context, protocol.ComputerRequestParams) (protocol.ComputerResult, error) {
	return protocol.ComputerResult{}, i18n.E("通道会话不能操作屏幕")
}

// RequestUserInput 同理：通道那一头看不到选项卡片。正常到不了这里（通道会话是
// 无人值守档位，不注册 ask_user），万一到了就让模型把问题写进回复里问。
func (e *channelEmitter) RequestUserInput(context.Context, protocol.UserInputRequestParams) (protocol.UserInputResponse, error) {
	return protocol.UserInputResponse{}, i18n.E("这个会话里没有人能点选项卡片；把问题直接写在回复里问对方")
}

// RequestSchedule 同理：外部的人不该能在用户的电脑上排定时任务。通道会话本来就不挂
// 这组工具，这里再挡一次。
func (e *channelEmitter) RequestSchedule(context.Context, protocol.ScheduleRequestParams) (protocol.ScheduleResult, error) {
	return protocol.ScheduleResult{}, i18n.E("通道会话不能管理定时任务")
}

// RequestBrowser 同理：浏览器窗口在桌面上，外部用户不该驾驭它。
func (e *channelEmitter) RequestBrowser(context.Context, protocol.BrowserRequestParams) (protocol.BrowserResult, error) {
	return protocol.BrowserResult{}, i18n.E("通道会话不能操作浏览器")
}

// channelApprovalPolicy fails closed for legacy, invalid or revoked authorizations.
func channelApprovalPolicy(binding *model.ChannelBinding) protocol.ApprovalPolicy {
	if binding != nil && binding.Allowed && binding.ApprovalPolicy == string(protocol.ApprovalBypass) {
		return protocol.ApprovalBypass
	}
	return protocol.ApprovalNever
}

// Only our own read-only search MCP is shared with external conversations.
func (s *Server) channelSearchServers(ctx context.Context) (map[string]protocol.MCPServerConfig, error) {
	servers := map[string]protocol.MCPServerConfig{}
	if s.search == nil {
		return servers, nil
	}
	enabled, err := s.search.AnyEnabled(ctx)
	if err != nil {
		return nil, err
	}
	if enabled {
		command, err := os.Executable()
		if err != nil {
			return nil, err
		}
		servers["web_search"] = protocol.MCPServerConfig{Command: command, Args: []string{"mcp-search", "--app-db=" + s.options.AppDB}, Trusted: true}
	}
	return servers, nil
}

func (s *Server) channelSessionRefresh(ctx context.Context, id string, proposed *protocol.SessionRefresh) (*protocol.SessionRefresh, error) {
	refresh := proposed
	if refresh == nil {
		refresh = &protocol.SessionRefresh{}
		if current := s.session(id); current != nil {
			data, err := json.Marshal(current.Config())
			if err != nil {
				return nil, err
			}
			if err := json.Unmarshal(data, refresh); err != nil {
				return nil, err
			}
		} else if record, err := s.db.Load(ctx, id); err == nil {
			if err := json.Unmarshal(record.Config, refresh); err != nil {
				return nil, err
			}
		}
	}
	var binding *model.ChannelBinding
	if s.appDB != nil {
		var err error
		binding, err = s.appDB.GetChannelBindingByThread(ctx, id)
		if err != nil {
			return nil, err
		}
	}
	pinChannelPolicy(id, refresh, channelApprovalPolicy(binding))
	servers, err := s.channelSearchServers(ctx)
	if err != nil {
		return nil, err
	}
	refresh.MCPServers = servers
	return refresh, nil
}
