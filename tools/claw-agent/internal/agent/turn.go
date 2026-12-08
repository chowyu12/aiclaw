package agent

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/store"
	"math/rand"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/chowyu12/aiclaw/internal/i18n"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/llm"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/protocol"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/tools"
)

// maxModelRetries 是一次采样最多重试几回。
//
// 四次配上下面的退避大约覆盖 15 秒，够扛过限流和上游抖动；再多用户已经
// 在盯着一个没动静的界面了，不如早点把失败说出来。
const maxModelRetries = 4

type inputRequestKey struct{}
type wakeReservationKey struct{}

func (s *Session) RunReservedTurn(ctx context.Context, turnID, text string, emitter Emitter, generation uint64) {
	s.RunTurn(context.WithValue(ctx, wakeReservationKey{}, generation), turnID, text, nil, nil, emitter)
}

// RunRequest associates the user event with a stable client submission identity.
func (s *Session) RunRequest(ctx context.Context, turnID string, input protocol.TurnStartParams, emitter Emitter) {
	ctx = tools.WithDeviceTimeZone(ctx, input.TimeZone, input.UTCOffsetMinutes)
	s.RunTurn(context.WithValue(ctx, inputRequestKey{}, input.RequestID), turnID, input.Text, input.Images, input.AudioPaths, emitter, input.References...)
}

// RunTurn 跑一轮：接收用户输入，循环调模型与工具直到模型给出最终回答。
//
// 事件顺序固定为：turn/started → 若干 item/* → turn/completed。
// 任何路径退出都会发 turn/completed（成功或带 error），宿主据此收尾，
// 不用另猜「这轮到底结束没有」。
func (s *Session) RunTurn(
	parent context.Context,
	turnID, text string,
	images [][]byte,
	audioPaths []string,
	emitter Emitter,
	refs ...protocol.ThreadRef,
) {
	s.runMu.Lock()
	defer s.runMu.Unlock()
	turnStart := time.Now()
	requestID, _ := parent.Value(inputRequestKey{}).(string)
	ctx, cancel := context.WithCancel(parent)
	ctx = context.WithValue(ctx, skillUsageKey{}, s.newSkillUsage(turnID))
	if len(s.skills) > 0 {
		ctx = context.WithValue(ctx, turnSkillPromptsKey{}, &turnSkillPrompts{selected: make(map[string]bool)})
	}
	ctx = context.WithValue(ctx, computerBackgroundOnlyKey{}, computerBackgroundOnly(text))
	ctx = context.WithValue(ctx, computerActivityKey{}, &atomic.Bool{})
	ctx = context.WithValue(ctx, computerRememberAllowedKey{}, computerRememberAllowed(text))
	s.mu.Lock()
	if generation, automatic := parent.Value(wakeReservationKey{}).(uint64); automatic && (parent.Err() != nil || s.wakeStopped || generation != s.wakeGeneration) {
		s.mu.Unlock()
		cancel()
		return
	}
	// Another queued wakeup may already have consumed the mailbox while this
	// goroutine waited for the preceding turn to finish.
	if text == "" && len(images) == 0 && len(audioPaths) == 0 && len(s.pending) == 0 {
		s.mu.Unlock()
		cancel()
		return
	}
	if _, automatic := parent.Value(wakeReservationKey{}).(uint64); !automatic && parent.Err() == nil {
		s.wakeStopped = false
	}
	s.cancelTurn = cancel
	s.finishing = false
	s.currentTurn = turnID
	s.interruptedTurn = ""
	s.emitter = emitter
	s.turnCount++
	s.mu.Unlock()
	policy := s.admitTurnPolicy()

	defer func() {
		cancel()
		s.mu.Lock()
		s.cancelTurn = nil
		s.turnPolicy = nil
		s.currentTurn = ""
		s.emitter = nil
		s.UpdatedAt = time.Now()
		s.mu.Unlock()
	}()

	if err := s.Checkpoint(); err != nil {
		emitter.Notify(protocol.NotifyTurnCompleted, protocol.TurnNotification{SessionID: s.ID, TurnID: turnID, Error: err.Error()})
		return
	}
	if s.db != nil && requestID != "" {
		if err := s.db.SetSubmission(context.Background(), s.ID, requestID, turnID, "running"); err != nil {
			emitter.Notify(protocol.NotifyTurnCompleted, protocol.TurnNotification{SessionID: s.ID, TurnID: turnID, Error: err.Error()})
			return
		}
	}
	execution := store.Execution{TurnID: turnID, State: "running", StartedAt: time.Now().UnixMilli()}
	if s.db != nil {
		if err := s.db.PutState(context.Background(), s.ID, "execution", execution); err != nil {
			emitter.Notify(protocol.NotifyTurnCompleted, protocol.TurnNotification{SessionID: s.ID, TurnID: turnID, Error: err.Error()})
			return
		}
	}
	s.startGoalClock(cancel)
	defer s.stopGoalClock()
	emitter.Notify(protocol.NotifyTurnStarted, protocol.TurnNotification{SessionID: s.ID, TurnID: turnID})

	// Resolve native audio capability first; otherwise use the configured STT role.
	// Transcripts are model context; visible audio references remain in the user message.
	transcript, audio := s.prepareAttachedAudio(ctx, audioPaths)
	// 上一轮被中断时排着队的输入还在 pending 里：先放它们，再放这一条——历史里的
	// 先后要和用户发送的先后一致（早先它们会被插到这一条后面）。
	pendingCtx := ctx
	if ctx.Err() == nil {
		pendingCtx = s.drainPending(ctx, turnID, emitter)
	}
	// 没有新输入的一轮：由邮箱里的消息开起来的（子 agent 完成、followup_task），
	// 排着的那几条上面已经插进去了，不再补一条空的用户消息。
	if text != "" || transcript != "" || len(images) > 0 || len(audioPaths) > 0 {
		s.acceptUserInput(ctx, turnID, text, transcript, images, audioPaths, audio, emitter, refs, requestID)
	} else {
		ctx = pendingCtx
	}

	var usage protocol.Usage
	err := ctx.Err()
	stoppedBeforeExecution := err != nil
	if !stoppedBeforeExecution {
		s.addGoalContext()
		usage, err = s.loop(ctx, turnID, emitter, policy, turnStart)
	}
	if s.codeCells != nil {
		if running := s.codeCells.FinishTurn(); running > 0 && err == nil {
			err = errors.New("The turn ended with uncollected running code-mode cells. They were canceled; inspect current state before repeating side effects.")
		}
	}
	if goalErr := s.accountGoal(0); err == nil {
		err = goalErr
	}
	s.mu.Lock()
	s.finishing = true
	s.mu.Unlock()

	if err != nil {
		if g, _ := s.Goal(); g != nil && g.Status == "active" {
			reason := err.Error()
			_, _ = s.UpdateGoal(GoalUpdate{Status: "paused", Evidence: &reason}, true)
		}
	}
	completed := protocol.TurnNotification{SessionID: s.ID, TurnID: turnID, Usage: &usage}
	if err != nil {
		if errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded) {
			s.recordInterruption()
			completed.Error = i18n.D("已中断")
			if g, _ := s.Goal(); g != nil && g.Status == "budget_exhausted" {
				completed.Error = errGoalBudget.Error()
			}
		} else {
			s.recordStopped(recoveryMarker)
			completed.Error = err.Error()
		}
	}
	saveStarted := time.Now()
	if saveErr := s.Checkpoint(); saveErr != nil {
		completed.Error = saveErr.Error()
	} else if s.db != nil {
		state := "completed"
		if completed.Error != "" && !stoppedBeforeExecution {
			state = "uncertain"
		}
		execution.State = state
		if e := s.db.PutState(context.Background(), s.ID, "execution", execution); e != nil {
			completed.Error = e.Error()
		}
		if saveErr = s.db.FinishSubmissions(context.Background(), s.ID, turnID, state); saveErr != nil {
			completed.Error = saveErr.Error()
		}
	}
	saveItem := protocol.Item{ID: newID("save"), Kind: protocol.ItemNotice, Phase: "save", Text: i18n.D("保存会话"), StartedAt: saveStarted.UnixMilli(), DurationMS: time.Since(saveStarted).Milliseconds()}
	s.recordPhase(saveItem)
	s.mu.Lock()
	if s.persistenceErr != nil {
		completed.Error = s.persistenceErr.Error()
	}
	s.mu.Unlock()
	var apiErr *llm.Error
	if errors.As(err, &apiErr) && completed.Error == err.Error() {
		completed.ErrorCode = apiErr.SpendLimitCode()
	}
	emitter.Notify(protocol.NotifyItemCompleted, protocol.ItemNotification{SessionID: s.ID, TurnID: turnID, Item: saveItem})
	emitter.Notify(protocol.NotifyTurnCompleted, completed)
}

// acceptUserInput 把一条用户输入同时交给宿主和模型历史。
//
// 对话模型不认图时，图先由视觉模型转成文字接在消息后面——时间线上仍然显示
// 原图（用户发的就是图），进模型历史的是转述。不转的话那几张图要么被上游
// 拒绝（一句看不懂的报错），要么被静默忽略（模型答非所问，而用户以为它看见了）。
//
// text 是用户原话，transcript 是附带音频的转写（没有就是空串）。两者分开传：
// 界面上显示原话，进模型历史的是原话加转写与转述；存档里两份都留（Message.Shown），
// 切回会话时还原的才是用户发的那一版。
func (s *Session) acceptUserInput(ctx context.Context, turnID, text, transcript string, images [][]byte, audioPaths []string, audio []llm.Audio, emitter Emitter, refs []protocol.ThreadRef, requestID string) {
	if s.db != nil && requestID != "" {
		if err := s.db.SetSubmission(context.Background(), s.ID, requestID, turnID, "running"); err != nil {
			s.mu.Lock()
			s.persistenceErr = err
			s.mu.Unlock()
			return
		}
	}
	if ctx.Err() != nil {
		for _, path := range audioPaths {
			text += "\n[Audio: " + filepath.Base(path) + "]"
		}
	} else {
		for _, clip := range audio {
			text += "\n[Audio: " + filepath.Base(clip.Path) + "]"
		}
	}
	userID := newID("user")
	images = limitImages(images)
	refs = s.cleanReferences(refs)
	// 用户消息本身也是一个条目，让宿主的时间线和模型看到的历史一致。
	emitter.Notify(protocol.NotifyItemCompleted, protocol.ItemNotification{
		SessionID: s.ID, TurnID: turnID,
		Item: protocol.Item{
			ID: userID, RequestID: requestID, Kind: protocol.ItemUserMessage, Text: text, Images: images,
			At: time.Now().UnixMilli(), References: refs,
		},
	})
	// 引用了别的会话：给模型的那份按 Codex 的格式附上引用说明（见 threads.go），
	// 时间线与存档里还原的仍是用户的原话。
	content := withReferences(text, refs) + transcript
	if strings.TrimSpace(content) == "" && len(images) > 0 {
		// 只发了图、没配文字：明说这是一条新消息。空着的话模型看到的是一条没有
		// 正文的 user 消息，常常当成「继续」接着做上一件事（见 interruptMarker）。
		content = fmt.Sprintf("(The user sent %d image(s) with no text.)", len(images))
	}
	message := llm.Message{ID: userID, RequestID: requestID, Role: llm.RoleUser, Content: content, Images: images, Audio: audio}
	if ctx.Err() == nil && len(images) > 0 && !s.config.ModelSeesImages {
		if described := s.describeImages(ctx, images); described != "" {
			message.Content += described
			message.Images = nil
		}
	}
	if message.Content != text || len(message.Images) != len(images) {
		message.Shown = &llm.Shown{Text: text, Images: images, References: toLLMRefs(refs)}
	}
	s.appendMessage(message)
	if ctx.Err() == nil {
		s.selectTurnSkills(ctx, userID, text)
	}
	s.mu.Lock()
	if s.Title == "" {
		s.Title = firstLine(text, 40)
	}
	s.mu.Unlock()
}

// Enqueue 在有轮次进行中时把输入排队，返回 true 与那一轮的 id。
//
// 带音频的调用方用 EnqueueInput；转写在下一次采样前完成。
//
// 没有进行中的轮次时返回 false，调用方按常规起新一轮。
func (s *Session) Enqueue(text string, images [][]byte, refs ...protocol.ThreadRef) (string, bool) {
	return s.EnqueueInput(text, images, nil, refs...)
}

// EnqueueInput retains attachments while steering a running turn.
func (s *Session) EnqueueInput(text string, images [][]byte, audioPaths []string, refs ...protocol.ThreadRef) (string, bool) {
	return s.EnqueueRequest(protocol.TurnStartParams{Text: text, Images: images, AudioPaths: audioPaths, References: refs})
}

func (s *Session) EnqueueRequest(input protocol.TurnStartParams) (string, bool) {
	turn, queued, _ := s.EnqueueDurable(input, nil)
	return turn, queued
}

// EnqueueDurable records the receipt before the running turn can consume the input.
func (s *Session) EnqueueDurable(input protocol.TurnStartParams, before func(string) error) (string, bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.cancelTurn == nil || s.finishing {
		return "", false, nil
	}
	if before != nil {
		if err := before(s.currentTurn); err != nil {
			return "", false, err
		}
	}
	s.pending = append(s.pending, userInput{text: input.Text, images: input.Images, audioPaths: input.AudioPaths, refs: input.References, requestID: input.RequestID, timeZone: input.TimeZone, utcOffsetMinutes: input.UTCOffsetMinutes})
	if s.cancelSample != nil {
		s.cancelSample()
	}
	if s.cancelTools != nil {
		s.cancelTools()
	}
	defer s.signalPending()
	return s.currentTurn, true, nil
}
func (s *Session) RemovePending(requestID string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := s.pending[:0]
	for _, p := range s.pending {
		if p.requestID != requestID {
			out = append(out, p)
		}
	}
	s.pending = out
}

// limitImages 兜住图片的张数与大小。
//
// 缩放是宿主的活（它有 canvas），这里只防「宿主没缩、或者调用方不是宿主」：
// 一张没缩过的 4K 截图 base64 之后好几 MB，进了历史就每一轮都重发一遍，
// 还要原样写进会话库。超限的整张丢掉而不是截断——截断的图片解不出来，
// 上游只会回一个看不懂的 400。
func limitImages(images [][]byte) [][]byte {
	const (
		maxCount = 4
		maxBytes = 4 << 20
		maxTotal = 8 << 20
	)
	kept := make([][]byte, 0, len(images))
	total := 0
	for _, image := range images {
		if len(image) == 0 || len(image) > maxBytes || len(kept) >= maxCount {
			continue
		}
		if total+len(image) > maxTotal {
			break
		}
		total += len(image)
		kept = append(kept, image)
	}
	if len(kept) == 0 {
		return nil
	}
	return kept
}

// userHome 取用户主目录。取不到就空着——Env 那边会自己再试一次。
func userHome() string {
	home, err := os.UserHomeDir()
	if err != nil {
		return ""
	}
	return home
}

// drainPending 把排队的输入插进历史，在下一次打模型之前调用。
func (s *Session) drainPending(ctx context.Context, turnID string, emitter Emitter) context.Context {
	s.mu.Lock()
	queued := s.pending
	s.pending = nil
	s.mu.Unlock()
	for _, input := range queued {
		if input.mail {
			s.acceptAgentMail(turnID, input, emitter)
			continue
		}
		ctx = tools.WithDeviceTimeZone(ctx, input.timeZone, input.utcOffsetMinutes)
		transcript, audio := s.prepareAttachedAudio(ctx, input.audioPaths)
		s.acceptUserInput(ctx, turnID, input.text, transcript, input.images, input.audioPaths, audio, emitter, input.refs, input.requestID)
	}
	return ctx
}

// Capture the permission floor before turn/started, including turns that spend
// time resolving audio or references before their first tool call.
func (s *Session) admitTurnPolicy() *protocol.ApprovalPolicy {
	s.policyMu.Lock()
	defer s.policyMu.Unlock()
	s.mu.Lock()
	defer s.mu.Unlock()
	policy := s.config.ApprovalPolicy
	s.turnPolicy = nil
	switch policy {
	case protocol.ApprovalBypass, protocol.ApprovalAuto, protocol.ApprovalAlways:
		s.turnPolicy = &policy
	}
	return &policy
}

// Native and nested Code Mode calls share the turn's approval floor.
func (s *Session) toolEnv(turnID string, emitter Emitter, policy *protocol.ApprovalPolicy) *tools.Env {
	s.mu.Lock()
	defer s.mu.Unlock()
	env := &tools.Env{
		Workspace:      s.config.Workdir,
		ScratchDir:     s.scratchDir,
		Home:           userHome(),
		ProtectedPaths: append([]string(nil), s.config.ProtectedPaths...),
		Sandbox:        !s.config.DisableSandbox,
		Grants:         s.Grants,
		Grant:          s.Grant,
		Shells:         s.shells,
		SaveOutput:     s.saveToolOutput,
		Policy:         *policy,
		Approve:        emitter.RequestApproval,
		SessionID:      s.ID,
		TurnID:         turnID,
	}
	model := s.config.Model
	if key, err := s.keyFor(&model); err == nil {
		env.SecretValues = append(env.SecretValues, key)
	}
	for _, server := range s.config.MCPServers {
		for name, value := range server.Env {
			env.AddSecret(name, value)
		}
		for name, value := range server.Headers {
			env.AddSecret(name, value)
		}
	}
	if s.turnPolicy == policy {
		env.LivePolicy = func() protocol.ApprovalPolicy {
			s.mu.Lock()
			defer s.mu.Unlock()
			return *policy
		}
	}
	if env.Policy == protocol.ApprovalAuto || env.Policy == protocol.ApprovalBypass {
		env.Review = s.approvalReviewer(turnID, emitter, s.llm, s.config.Model)
		env.Approve = s.approvalWaiter(turnID, emitter)
	}
	return env
}

func (s *Session) loop(ctx context.Context, turnID string, emitter Emitter, policy *protocol.ApprovalPolicy, turnStart time.Time) (protocol.Usage, error) {
	var total protocol.Usage
	// 步骤序号按轮次重置：用户看的是「这一轮做了几步」，不是自会话开始以来的累计。
	steps := &stepCounter{turnStart: turnStart}
	s.mu.Lock()
	if err := s.prepareScratchLocked(); err != nil {
		s.mu.Unlock()
		return total, fmt.Errorf("prepare session temporary directory: %w", err)
	}
	s.refreshSystemPromptLocked()
	s.mu.Unlock()
	env := s.toolEnv(turnID, emitter, policy)
	env.RunContext = ctx
	if usage, _ := ctx.Value(skillUsageKey{}).(*skillUsage); usage != nil {
		env.SkillLoaded = usage.loaded
		env.FileRead = usage.read
	}

	if s.db != nil {
		env.WriteFile = func(ctx context.Context, path string, data, expected []byte) error {
			return s.db.WriteTracked(ctx, s.ID, turnID, path, data, expected)
		}
	}
	var lastGoalRevision int64
	stalls := 0
	for iteration := 0; ; iteration++ {
		if err := s.Checkpoint(); err != nil {
			return total, err
		}
		if err := s.accountGoal(0); err != nil {
			return total, err
		}
		if ctx.Err() != nil {
			return total, ctx.Err()
		}

		if iteration > 0 && iteration%iterationCheckpointInterval == 0 {
			s.notify(emitter, turnID, i18n.D("已完成 {n} 次模型循环，进度已保存，继续执行；可随时停止。", "n", iteration))
		}

		// 转向输入必须在采样之前插进去，不然模型这一次看到的还是旧要求，
		// 用户会觉得「我都说了别改那个文件了它还在改」。
		ctx = s.drainPending(ctx, turnID, emitter)

		// Register cancellation under the same lock as enqueueing so input arriving
		// between draining the queue and starting the HTTP request cannot be missed.
		sampleCtx, cancelSample := context.WithCancel(ctx)
		s.mu.Lock()
		s.cancelSample = cancelSample
		if len(s.pending) > 0 {
			cancelSample()
		}
		s.mu.Unlock()
		response, err := s.sample(sampleCtx, turnID, emitter, &total, steps, iteration+1)
		s.mu.Lock()
		s.cancelSample = nil
		steered := sampleCtx.Err() != nil && ctx.Err() == nil
		s.mu.Unlock()
		cancelSample()
		if steered {
			if strings.TrimSpace(response.Content) != "" || response.Sampling != nil {
				s.appendMessage(llm.Message{ID: response.LocalItemID, Role: llm.RoleAssistant, Content: response.Content, Sampling: response.Sampling})
			}
			continue
		}
		if err != nil {
			// 最后一次采样断在半截（用户中断、重试用尽）：已经给用户看过的那段正文
			// 记进历史——模型下一轮知道自己说到哪了，切回会话也还在。工具调用不记：
			// 断在半截的调用没有结果，记了下一次请求就是 400。与 Codex 0.156 同一个修复。
			if strings.TrimSpace(response.Content) != "" || response.Sampling != nil {
				s.appendMessage(llm.Message{ID: response.LocalItemID, Role: llm.RoleAssistant, Content: response.Content, Sampling: response.Sampling})
			}
			return total, err
		}

		// A completed response can race with new input. Do not dispatch its stale
		// tool calls; no tool-call message has entered history yet.
		if s.hasPending() && ctx.Err() == nil {
			if strings.TrimSpace(response.Content) != "" || response.Sampling != nil {
				s.appendMessage(llm.Message{ID: response.LocalItemID, Role: llm.RoleAssistant, Content: response.Content, Sampling: response.Sampling})
			}
			continue
		}
		s.appendMessage(llm.Message{
			ID:            response.LocalItemID,
			Role:          llm.RoleAssistant,
			Content:       response.Content,
			ToolCalls:     response.ToolCalls,
			ProviderState: response.ProviderState,
			Sampling:      response.Sampling,
		})

		if len(response.ToolCalls) == 0 {
			// 没有工具调用就是这一轮说完了——除非用户在期间又发了话，
			// 那就接着跑，别让他等下一次回车。
			s.mu.Lock()
			pending := len(s.pending) > 0

			s.mu.Unlock()
			if pending {
				continue
			}
			g, goalErr := s.Goal()
			if goalErr != nil {
				return total, goalErr
			}
			if g != nil && g.Status == "active" {
				if g.Revision == lastGoalRevision {
					stalls++
				} else {
					stalls = 0
				}
				lastGoalRevision = g.Revision
				if stalls >= 2 {
					reason := "No plan progress after repeated continuations; user review required."
					_, err := s.UpdateGoal(GoalUpdate{Status: "blocked", Evidence: &reason}, false)
					return total, err
				}
				s.mu.Lock()
				s.finishing = false
				s.mu.Unlock()
				s.addGoalContext()
				continue
			}
			s.mu.Lock()
			pending = len(s.pending) > 0
			if !pending {
				s.finishing = true
			}
			s.mu.Unlock()
			if pending {
				continue
			}
			return total, nil
		}

		if err := s.Checkpoint(); err != nil {
			return total, err
		}
		toolCtx, cancelTools := context.WithCancel(ctx)
		s.mu.Lock()
		s.cancelTools = cancelTools
		if len(s.pending) > 0 {
			cancelTools()
		}
		s.mu.Unlock()
		// 每个 tool_call 都必须有一条对应的结果消息，中断也不例外——
		// 缺一条下一次请求就是 400。executeTools 因此保证返回等长的结果。
		for _, result := range s.executeTools(toolCtx, turnID, response.ToolCalls, env, emitter, steps) {
			s.appendMessage(result)
		}
		s.mu.Lock()
		s.cancelTools = nil
		steeredTools := toolCtx.Err() != nil && ctx.Err() == nil
		s.mu.Unlock()
		cancelTools()
		if steeredTools {
			if s.codeCells != nil {
				s.codeCells.CancelAll()
			}
			s.appendMessage(llm.Message{Role: llm.RoleUser, Content: "The user changed direction while tools were running. Canceled operations may have partially executed. Preserve completed results, follow the new input, and verify actual state before repeating any action.", Shown: &llm.Shown{Hidden: true}})
		}
		// 工具产出的图片（截屏）作为紧随其后的一条 user 消息送进去。
		// Chat Completions 的 tool 消息必须是纯字符串，图没地方放；
		// 而模型看不到截图的话，computer use 就只是在瞎点。
		if images := env.TakeAttachments(); len(images) > 0 {
			s.appendMessage(llm.Message{
				Role:    llm.RoleUser,
				Content: "(Screenshot from the previous step)",
				Images:  images,
				Shown:   &llm.Shown{Hidden: true},
			})
		}
		if ctx.Err() != nil {
			return total, ctx.Err()
		}
	}
}

// sample 打一次模型，按失败的类型决定重试、压缩还是直接放弃。
//
// 三条分支对应三种不同的病因，混在一起处理会两头不讨好：超窗重试多少次
// 都是同一个错，而网络抖动压缩历史也救不了。
// stepCounter 发轮次内的步骤序号。并发安全：一批工具是并行执行的。
type stepCounter struct {
	mu          sync.Mutex
	n           int
	turnStart   time.Time
	requestSent bool
}

func (c *stepCounter) next() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.n++
	return c.n
}

func (s *Session) sample(
	ctx context.Context,
	turnID string,
	emitter Emitter,
	total *protocol.Usage,
	steps *stepCounter,
	round int,
) (llm.Response, error) {
	compacted := false
	for attempt := 1; ; attempt++ {
		s.refreshMCP(ctx, turnID, emitter)
		model, client, err := s.samplingClient()
		if err != nil {
			return llm.Response{}, err
		}
		selection, _ := ctx.Value(turnSkillPromptsKey{}).(*turnSkillPrompts)
		extraTokens := 0
		if selection != nil {
			extraTokens = approxTokens(selection.prompt.String())
		}
		if attempt == 1 && s.needsCompaction(extraTokens) {
			if err := s.compact(ctx, turnID, emitter); err != nil {
				return llm.Response{}, err
			}
			model, client, err = s.samplingClient()
			if err != nil {
				return llm.Response{}, err
			}
		}
		response, err := s.callModel(ctx, turnID, emitter, steps, round, model, client)
		if err != nil && response.Sampling != nil {
			s.recordPhase(*response.Sampling)
			if response.Content != "" && response.LocalItemID != "" {
				s.recordPhase(protocol.Item{ID: response.LocalItemID, Kind: protocol.ItemAgentMessage, Text: response.Content, At: time.Now().UnixMilli()})
			}
		}
		total.InputTokens += response.Usage.InputTokens
		total.OutputTokens += response.Usage.OutputTokens
		total.TotalTokens += response.Usage.TotalTokens

		if err == nil {
			return response, nil
		}
		// 中断优先于一切：用户点了停止就别再重试了。
		if ctx.Err() != nil {
			return response, ctx.Err()
		}

		var apiErr *llm.Error
		isAPIErr := errors.As(err, &apiErr)
		switch {
		case isAPIErr && apiErr.ContextWindowExceeded():
			// 历史塞不下。先压一次；压过还超就从头丢，直到丢无可丢。
			if !compacted {
				s.notify(emitter, turnID, i18n.D("历史超出模型上下文，正在压缩后重试。"))
				if cerr := s.compact(ctx, turnID, emitter); cerr != nil {
					return response, cerr
				}
				compacted = true
				continue
			}
			if !s.dropOldest() {
				return response, err
			}
			continue
		}
		if err = s.retryModel(ctx, turnID, emitter, attempt, err); err != nil {
			return response, err
		}
	}
}

// retryModel waits only for transient failures; it never replays tools or installs partial summaries.
func (s *Session) retryModel(ctx context.Context, turnID string, emitter Emitter, attempt int, err error) error {
	if ctx.Err() != nil {
		return ctx.Err()
	}
	var apiErr *llm.Error
	isAPI := errors.As(err, &apiErr)
	if attempt > maxModelRetries || isAPI && (!apiErr.Retryable() || apiErr.ContextWindowExceeded()) {
		return err
	}
	delay := s.backoff(attempt)
	if isAPI && apiErr.RetryAfter > delay {
		delay = min(apiErr.RetryAfter, maxRetryAfter)
	}
	s.notify(emitter, turnID, retryNotice(delay, attempt, err))
	return sleepCtx(ctx, delay)
}

// maxRetryAfter 是听从上游 Retry-After 的上限。
const maxRetryAfter = 2 * time.Minute

// retryNotice 是「模型调用失败、过一会儿重试」那条提示。
func retryNotice(d time.Duration, attempt int, err error) string {
	if d < time.Second {
		return i18n.D("模型调用失败，马上重试（{attempt}/{max}）：{err}",
			"attempt", attempt, "max", maxModelRetries, "err", err)
	}
	return i18n.D("模型调用失败，{seconds} 秒后重试（{attempt}/{max}）：{err}",
		"seconds", int(d.Round(time.Second)/time.Second), "attempt", attempt, "max", maxModelRetries, "err", err)
}

// backoffDelay 是第 n 次重试前等待的时长：1s、2s、4s、8s，封顶 30s，带抖动。
//
// 抖动不是讲究：限流往往是多个会话同时撞上的，不加抖动它们会一起醒来
// 再一起被限，整齐地反复失败。
func backoffDelay(attempt int) time.Duration {
	const (
		base = time.Second
		max  = 30 * time.Second
	)
	delay := base << (attempt - 1)
	if delay > max || delay <= 0 {
		delay = max
	}
	jitter := time.Duration(rand.Int63n(int64(delay / 4)))
	return delay - delay/8 + jitter
}

func sleepCtx(ctx context.Context, d time.Duration) error {
	timer := time.NewTimer(d)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-timer.C:
		return nil
	}
}

// Attach a fresh clock to the model request without modifying the stored chat.
func addCurrentTime(messages []llm.Message, now time.Time) {
	if len(messages) == 0 {
		return
	}
	clock := tools.DescribeNow(now)
	if messages[0].Role == llm.RoleSystem {
		messages[0].Content += "\nCurrent local time for this request: " + clock +
			". Use this date as the reference for today, relative dates, and whether an event is still upcoming. " +
			"Earlier chat messages and source publication dates are historical. When searching for current schedules or forecasts, " +
			"anchor the query to this date, check the event or forecast dates, and distinguish past events from upcoming ones.\n"
	}
	for i := len(messages) - 1; i >= 0; i-- {
		msg := &messages[i]
		if msg.Role == llm.RoleUser && (msg.Shown == nil || !msg.Shown.Hidden) {
			msg.Content = "[Current local time for this request: " + clock + "]\n\n" + msg.Content
			break
		}
	}
}

// callModel 打一次模型并把正文增量流给宿主。
func (s *Session) callModel(
	ctx context.Context,
	turnID string,
	emitter Emitter,
	steps *stepCounter,
	round int,
	model protocol.ModelConfig,
	client *llm.Client,
) (llm.Response, error) {
	itemID := newID("msg")
	started := false
	var streamed strings.Builder

	// 这次采样本身也是一个执行步骤。先把它标出来，用户才看得见「正在等模型」
	// 与「正在跑工具」的区别——两者的耗时经常差两个数量级。
	llmItemID := newID("llm")
	llmStart := time.Now()
	llmSeq := steps.next()
	var preparation, firstByte *int64
	var ttft, thinkStart time.Duration
	var thinking time.Duration
	var reasoning strings.Builder

	emitter.Notify(protocol.NotifyItemStarted, protocol.ItemNotification{
		SessionID: s.ID, TurnID: turnID,
		Item: protocol.Item{
			ID: llmItemID, Kind: protocol.ItemLLM,
			Summary: model.Model, Model: model.Model,
			Seq: llmSeq, Round: round, StartedAt: llmStart.UnixMilli(),
		},
	})

	ensureStarted := func() {
		if started {
			return
		}
		started = true
		emitter.Notify(protocol.NotifyItemStarted, protocol.ItemNotification{
			SessionID: s.ID, TurnID: turnID,
			Item: protocol.Item{ID: itemID, Kind: protocol.ItemAgentMessage},
		})
	}
	completeMessage := func(text string) {
		ensureStarted()
		emitter.Notify(protocol.NotifyItemCompleted, protocol.ItemNotification{
			SessionID: s.ID, TurnID: turnID,
			Item: protocol.Item{ID: itemID, Kind: protocol.ItemAgentMessage, Text: text, At: time.Now().UnixMilli()},
		})
	}

	var temperature *float64
	if model.Temperature > 0 {
		value := model.Temperature
		temperature = &value
	}

	selection, _ := ctx.Value(turnSkillPromptsKey{}).(*turnSkillPrompts)
	messages := selection.include(s.audioMessages(model))
	addCurrentTime(messages, tools.DeviceNow(ctx))
	response, err := client.Stream(ctx, llm.Request{
		Model:               model.Model,
		Messages:            messages,
		Tools:               s.llmTools(),
		Temperature:         temperature,
		MaxTokens:           model.MaxTokens,
		ReasoningEffort:     model.ReasoningEffort,
		ReasoningSummary:    s.config.ReasoningSummary,
		ReasoningPreference: !model.ReasoningExplicit,
		OnRequest: func() {
			llmStart = time.Now()
			if !steps.requestSent && !steps.turnStart.IsZero() {
				ms := llmStart.Sub(steps.turnStart).Milliseconds()
				preparation = &ms
				steps.requestSent = true
			}
		},
		OnFirstByte: func() {
			ms := time.Since(llmStart).Milliseconds()
			firstByte = &ms
		},
	}, func(delta llm.Delta) {
		// 首字节：正文与推理哪个先来都算。慢在等模型还是慢在生成，
		// 是两种完全不同的问题。
		if ttft == 0 && (delta.Content != "" || delta.Reasoning != "") {
			ttft = time.Since(llmStart)
		}
		if delta.Content != "" {
			// 正文一开始，推理就结束了。
			if thinkStart != 0 && thinking == 0 {
				thinking = time.Since(llmStart) - thinkStart
			}
			ensureStarted()
			streamed.WriteString(delta.Content)
			emitter.Notify(protocol.NotifyItemDelta, protocol.ItemDeltaNotification{
				SessionID: s.ID, TurnID: turnID, ItemID: itemID, Delta: delta.Content,
			})
		}
		if delta.Reasoning != "" {
			if thinkStart == 0 {
				thinkStart = time.Since(llmStart)
			}
			reasoning.WriteString(delta.Reasoning)
			// 推理增量挂在 llm 条目上：它是这次采样的一部分，不是独立一步。
			emitter.Notify(protocol.NotifyItemDelta, protocol.ItemDeltaNotification{
				SessionID: s.ID, TurnID: turnID, ItemID: llmItemID, Delta: delta.Reasoning,
			})
		}
	})

	s.recordAudioRejection(model, messages, err)
	if thinkStart != 0 && thinking == 0 {
		thinking = time.Since(llmStart) - thinkStart
	}
	response.LocalItemID = itemID
	usage := response.Usage
	s.recordUsage(store.UsageEvent{
		Kind: store.UsageModel, Model: model.Model,
		Input: usage.InputTokens, Output: usage.OutputTokens, Total: usage.TotalTokens,
		Failed: err != nil, DurationMS: time.Since(llmStart).Milliseconds(),
	})
	response.Sampling = &protocol.Item{
		ID: llmItemID, Kind: protocol.ItemLLM,
		Summary: model.Model, Model: model.Model,
		Text:          strings.TrimSpace(reasoning.String()),
		Seq:           llmSeq,
		Round:         round,
		StartedAt:     llmStart.UnixMilli(),
		DurationMS:    time.Since(llmStart).Milliseconds(),
		PreparationMS: preparation,
		FirstByteMS:   firstByte,
		TTFTMS:        ttft.Milliseconds(),
		ThinkMS:       thinking.Milliseconds(),
		ToolCalls:     len(response.ToolCalls),
		Usage: &protocol.Usage{
			InputTokens:  usage.InputTokens,
			OutputTokens: usage.OutputTokens,
			TotalTokens:  usage.TotalTokens,
		},
		ToolFailed: err != nil,
	}
	emitter.Notify(protocol.NotifyItemCompleted, protocol.ItemNotification{SessionID: s.ID, TurnID: turnID, Item: *response.Sampling})
	if err != nil {
		s.mu.Lock()
		if s.config.Model == model {
			s.lastInputTokens = 0
			s.estimateCompaction = true
		}
		s.mu.Unlock()
		// 流断在半截时已经有文字发给宿主了。把那个条目收尾成它实际收到的
		// 内容，否则界面上会永远留一条转着圈的半截消息；重试产生的是
		// 一个新条目，用户看到的顺序是「半截 → 重试提示 → 完整回答」。
		if started {
			completeMessage(streamed.String())
			// 把已经流出来的正文带回去：这一次如果就是最后一次（用户中断、重试用尽），
			// 调用方要把它记进历史，不然界面上看得见的半截回答，模型下一轮不知道
			// 自己说过、切回会话也看不到了。重试成功的话调用方不会用它。
			response.Content = streamed.String()
		}
		return response, err
	}
	s.mu.Lock()
	if s.config.Model == model {
		s.lastInputTokens = response.Usage.InputTokens
		s.estimateCompaction = response.Usage.InputTokens <= 0
	}
	s.mu.Unlock()
	// 只有产生了正文才发 completed；纯工具调用的轮次没有正文条目。
	if started || response.Content != "" {
		completeMessage(response.Content)
	}
	return response, nil
}

// executeTools 执行一批工具调用，按模型给出的顺序返回等长的结果。
//
// 并发靠一把读写锁控制，这是 Codex 的做法：只读工具拿读锁，可以彼此并行；
// 有副作用的工具拿写锁，于是它既不会和别的写并行，也不会和正在跑的读并行。
// 用一把锁而不是「读的并行、写的串行」两条路，是因为后者挡不住
// 「read_file 和 write_file 同时落在一个文件上」。
//
// 顺序不能乱：Chat Completions 要求 tool 结果与 tool_calls 一一对应，
// 顺序错了部分上游会拒收。
func (s *Session) executeTools(
	ctx context.Context,
	turnID string,
	calls []llm.ToolCall,
	env *tools.Env,
	emitter Emitter,
	steps *stepCounter,
) []llm.Message {
	results := make([]llm.Message, len(calls))
	var gate sync.RWMutex
	var wg sync.WaitGroup
	for index, call := range calls {
		wg.Add(1)
		go func(index int, call llm.ToolCall) {
			defer wg.Done()
			parallel := s.callIsParallelSafe(call)
			if parallel {
				gate.RLock()
				defer gate.RUnlock()
			} else {
				gate.Lock()
				defer gate.Unlock()
			}
			results[index] = s.executeOne(ctx, turnID, call, env, emitter, steps)
		}(index, call)
	}
	wg.Wait()
	return results
}

// callIsParallelSafe 查这次调用的工具能不能并发跑。未知的工具按不能算——
// 它马上就会以「没有这个工具」失败，不值得为它放开闸门。
func (s *Session) callIsParallelSafe(call llm.ToolCall) bool {
	tool, ok := s.registry.Get(call.Name)
	return ok && tool.ParallelSafe()
}

func (s *Session) executeOne(
	ctx context.Context,
	turnID string,
	call llm.ToolCall,
	env *tools.Env,
	emitter Emitter,
	steps *stepCounter,
) llm.Message {
	scope := &toolExecutionScope{turnID: turnID, emitter: emitter, steps: steps}
	item, output, err := s.executeRecorded(ctx, call, env, scope, "", func(ctx context.Context) (string, error) { return s.runTool(ctx, call, env) })
	if err != nil {
		if output != "" {
			output += "\n"
		}
		output += toolErrorResult(err.Error())
	}
	saved := &protocol.Item{ID: item.ID, StartedAt: item.StartedAt, DurationMS: item.DurationMS, ApprovalOutcome: item.ApprovalOutcome}
	if item.ApprovalOutcome != "" {
		saved.ToolResult = s.historyOutput(ctx, item.ToolResult)
	}
	result := llm.Message{ID: newID("result"), Role: llm.RoleTool, ToolCallID: call.ID, Content: s.historyOutput(ctx, output), Artifacts: item.Artifacts, OutputContent: item.Content, Sources: item.Sources, At: time.Now().UnixMilli(), Sampling: saved}
	s.journalMessage(result)
	emitter.Notify(protocol.NotifyItemCompleted, protocol.ItemNotification{SessionID: s.ID, TurnID: turnID, Item: item})
	return result
}

// executeRecorded is shared by direct and nested tools. Nested results are UI evidence,
// not additional model-history messages: the script still selects what the model sees.
func (s *Session) executeRecorded(ctx context.Context, call llm.ToolCall, env *tools.Env, scope *toolExecutionScope, source string, invoke func(context.Context) (string, error)) (protocol.Item, string, error) {
	itemID := newID("tool")
	started := time.Now()
	item := protocol.Item{ID: itemID, Kind: protocol.ItemToolCall, ToolName: call.Name, ToolArgs: call.Arguments, Summary: summarizeCall(call), StartedAt: started.UnixMilli()}
	if scope != nil {
		item.ParentID = scope.parentID
		item.Seq = scope.steps.next()
		scope.emitter.Notify(protocol.NotifyItemStarted, protocol.ItemNotification{SessionID: s.ID, TurnID: scope.turnID, Item: item})
		child := *scope
		child.parentID = itemID
		if call.ID != "" {
			child.parentCallID = call.ID
		}
		ctx = context.WithValue(ctx, toolExecutionKey{}, &child)
	}
	if source == "exec" && scope != nil {
		pending := item
		pending.ToolFailed = true
		pending.ToolResult = "Operation started but completion has not been recorded; inspect state before retrying."
		s.recordCodeTrace(scope.parentCallID, pending)
	}
	artifacts := &tools.ArtifactSink{}
	sources := &tools.SourceSink{}
	output, err := invoke(tools.WithSources(tools.WithArtifacts(ctx, artifacts), sources))
	for _, path := range artifacts.Paths() {
		if !env.IsTemporaryPath(path) {
			item.Artifacts = append(item.Artifacts, path)
		}
	}
	item.Content = artifacts.Content()
	item.Sources = sources.Sources()
	item.ToolResult = output
	if err != nil {
		item.ToolFailed = true
		var approval *tools.ApprovalError
		if errors.As(err, &approval) {
			item.ApprovalOutcome = approval.Status
		}
		if output != "" {
			item.ToolResult += "\n"
		}
		item.ToolResult += err.Error()
	}
	item.DurationMS = time.Since(started).Milliseconds()
	s.recordToolUsage(call.Name, []byte(call.Arguments), started, err != nil, source)
	if source == "exec" && scope != nil {
		s.recordCodeTrace(scope.parentCallID, item)
		scope.emitter.Notify(protocol.NotifyItemCompleted, protocol.ItemNotification{SessionID: s.ID, TurnID: scope.turnID, Item: item})
	}
	for _, path := range item.Artifacts {
		tools.Produce(ctx, path)
	}
	tools.RecordSources(ctx, item.Sources)
	return item, output, err
}

type toolExecutionKey struct{}
type toolExecutionScope struct {
	turnID       string
	parentID     string
	parentCallID string
	emitter      Emitter
	steps        *stepCounter
}

func (s *Session) runTool(ctx context.Context, call llm.ToolCall, env *tools.Env) (string, error) {
	// 取消之后仍然会走到这里（一批调用里排在后面的那些）。提前退出，
	// 但仍旧返回一条结果，让历史保持完整。
	if ctx.Err() != nil {
		return "", i18n.E("用户中断，这次调用未执行")
	}
	tool, ok := s.registry.Get(call.Name)
	if !ok {
		return "", i18n.E("没有名为 {name} 的工具；可用工具：{tools}", "name", fmt.Sprintf("%q", call.Name), "tools", strings.Join(s.registry.Names(), i18n.D("、")))
	}
	var args json.RawMessage
	if strings.TrimSpace(call.Arguments) == "" {
		args = json.RawMessage(`{}`)
	} else {
		args = json.RawMessage(call.Arguments)
		if !json.Valid(args) {
			return "", errors.New(tools.ExplainBadArguments(call.Arguments, i18n.E("json 解析失败")))
		}
	}
	// 单个工具的墙钟上限。exec 有自己更短的超时，这里防的是没有自身上限的工具
	//（比如一个卡住的 MCP server）把整轮拖死。
	return invokeToolHandler(ctx, tool, args, env)
}

func invokeToolHandler(ctx context.Context, tool tools.Tool, args json.RawMessage, env *tools.Env) (string, error) {
	if err := ctx.Err(); err != nil {
		return "", err
	}
	if !json.Valid(args) {
		return "", errors.New("tool arguments are not valid JSON")
	}
	toolCtx, cancel := context.WithTimeout(ctx, 10*time.Minute)
	defer cancel()
	return tool.Handler(toolCtx, args, env)
}

// recordInterruption 在用户中断之后把历史补成可以继续用的形状。
//
// 两件事，缺一不可：
//  1. 给没有结果的 tool_call 补上结果。Chat Completions 要求一一对应，
//     少一条下一轮开口就是 400，会话直接废掉；
//  2. 写一句中断说明，否则模型下一轮会把那些半截结果当成正常完成的操作。
const recoveryMarker = "The previous execution stopped unexpectedly. Some operations may already have completed even when their results were not recorded. Inspect current state before repeating any side effect; ask the user when the outcome cannot be established."

func (s *Session) recordInterruption() { s.recordStopped(interruptMarker) }
func (s *Session) recordStopped(marker string) {
	s.mu.Lock()
	defer s.mu.Unlock()

	answered := map[string]bool{}
	for _, message := range s.messages {
		if message.Role == llm.RoleTool {
			answered[message.ToolCallID] = true
		}
	}
	var missing []llm.Message
	for _, message := range s.messages {
		if message.Role != llm.RoleAssistant {
			continue
		}
		for _, call := range message.ToolCalls {
			if answered[call.ID] {
				continue
			}
			answered[call.ID] = true
			missing = append(missing, llm.Message{
				Role:       llm.RoleTool,
				ToolCallID: call.ID,
				Content:    toolErrorResult(i18n.D("执行结果未记录，操作可能已经完成；请先检查状态，不要直接重试。")),
			})
		}
	}
	s.messages = append(s.messages, missing...)
	s.messages = append(s.messages, llm.Message{
		Role: llm.RoleUser, Content: marker, Shown: &llm.Shown{Hidden: true},
	})
}

func (s *Session) hasPending() bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return len(s.pending) > 0
}

func (s *Session) llmTools() []llm.Tool {
	list := s.registry.List()
	out := make([]llm.Tool, 0, len(list))
	for _, tool := range list {
		out = append(out, llm.Tool{
			Name:        tool.Name,
			Description: tool.Description,
			Parameters:  tool.Schema,
		})
	}
	return out
}

func (s *Session) appendMessage(message llm.Message) {
	// 在这一处统一打时间，而不是在各个调用点：进历史的路径有七八条（提问、
	// 回答、工具结果、截屏回灌、压缩摘要），漏一处就有一类消息没有时间。
	if message.ID == "" {
		message.ID = newID("message")
	}
	if message.At == 0 {
		message.At = time.Now().UnixMilli()
	}
	s.mu.Lock()
	s.messages = append(s.messages, message)
	s.UpdatedAt = time.Now()
	s.mu.Unlock()
	s.journalMessage(message)
}

func (s *Session) snapshotMessages() []llm.Message {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]llm.Message(nil), s.messages...)
}

// summarizeCall 给工具调用一句人能看的摘要，宿主直接显示。
//
// 可信 server 的工具不弹审批之后，这里是用户唯一能看见「它到底调了什么」的地方，
// 所以认不出来的工具也要给出点东西：把参数压成一行，总比只显示一个
// api_operation_87 强。
func summarizeCall(call llm.ToolCall) string {
	var args map[string]any
	_ = json.Unmarshal([]byte(call.Arguments), &args)
	pick := func(keys ...string) string {
		for _, key := range keys {
			if value, ok := args[key].(string); ok && value != "" {
				return value
			}
		}
		return ""
	}
	switch call.Name {
	case "run_command":
		return firstLine(pick("command"), 120)
	case "read_file", "write_file", "edit_file", "list_dir",
		"read_office", "write_docx", "edit_docx", "write_xlsx", "write_pptx":
		return pick("path")
	case "search_files":
		return pick("pattern")
	case "ask_user":
		return i18n.D("提问：{question}", "question", firstLine(pick("question"), 100))
	case "spawn_agent":
		return i18n.D("开子 agent {name}：{message}", "name", pick("task_name"), "message", firstLine(pick("message"), 80))
	case "send_message", "followup_task":
		return i18n.D("→ {target}：{message}", "target", pick("target"), "message", firstLine(pick("message"), 80))
	case "wait_agent":
		return i18n.D("等子 agent 的结果")
	case "list_agents":
		return i18n.D("看看子 agent 们在干什么")
	case "interrupt_agent":
		return i18n.D("打断 {target}", "target", pick("target"))
	case "exec":
		if title := strings.TrimSpace(pick("title")); title != "" {
			return firstLine(title, 100)
		}
		return summarizeCode(pick("code"))
	default:
		if detail := pick("query", "keyword", "path", "name", "text", "q"); detail != "" {
			return detail
		}
		return compactArgs(args)
	}
}

// compactArgs 把参数压成「键=值」一行。
//
// 键排序，让同一个工具每次显示的顺序一致——顺序乱跳会让人以为参数变了。
func compactArgs(args map[string]any) string {
	if len(args) == 0 {
		return ""
	}
	keys := make([]string, 0, len(args))
	for key := range args {
		keys = append(keys, key)
	}
	sort.Strings(keys)

	parts := make([]string, 0, len(keys))
	for _, key := range keys {
		parts = append(parts, fmt.Sprintf("%s=%v", key, args[key]))
	}
	return firstLine(strings.Join(parts, " "), 120)
}

func firstLine(text string, limit int) string {
	text = strings.TrimSpace(text)
	if index := strings.IndexByte(text, '\n'); index >= 0 {
		text = text[:index]
	}
	runes := []rune(text)
	if len(runes) > limit {
		return string(runes[:limit]) + "…"
	}
	return text
}

var idCounter struct {
	sync.Mutex
	n int64
}

func newID(prefix string) string {
	idCounter.Lock()
	idCounter.n++
	n := idCounter.n
	idCounter.Unlock()
	return fmt.Sprintf("%s_%d_%d", prefix, time.Now().UnixMilli(), n)
}
