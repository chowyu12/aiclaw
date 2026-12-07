package server

import (
	"context"
	"encoding/json"
	"slices"
	"sort"
	"strings"

	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/agent"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/protocol"
)

// The mobile WebView can miss notifications while suspended. Retain only the
// current turn, with deltas accumulated on their item, until it is in history.
type liveTimeline struct {
	turnID string
	order  []*liveTimelineItem
	items  map[string]*liveTimelineItem
}

type liveTimelineItem struct {
	item   protocol.Item
	deltas strings.Builder
}

func (s *Server) tracksLiveTimeline() bool {
	return s.options.Mobile || s.liveTimelineEnabled.Load()
}

func (s *Server) captureTimeline(f frame) {
	switch f.Method {
	case protocol.NotifyTurnStarted, protocol.NotifyTurnCompleted:
		var p protocol.TurnNotification
		if json.Unmarshal(f.Params, &p) != nil {
			return
		}
		if f.Method == protocol.NotifyTurnStarted {
			if s.timelines == nil {
				s.timelines = make(map[string]*liveTimeline)
			}
			s.timelines[p.SessionID] = &liveTimeline{turnID: p.TurnID, items: make(map[string]*liveTimelineItem)}
			s.timelineGeneration++
		} else if live := s.timelines[p.SessionID]; live != nil && live.turnID == p.TurnID {
			delete(s.timelines, p.SessionID)
			s.timelineGeneration++
		}
	case protocol.NotifyItemStarted, protocol.NotifyItemCompleted:
		var p protocol.ItemNotification
		if json.Unmarshal(f.Params, &p) != nil {
			return
		}
		if live := s.timelines[p.SessionID]; live != nil && live.turnID == p.TurnID {
			entry := live.items[p.Item.ID]
			if entry == nil {
				entry = &liveTimelineItem{}
				live.items[p.Item.ID] = entry
				live.order = append(live.order, entry)
			}
			entry.item = p.Item
			entry.deltas.Reset()
		}
	case protocol.NotifyItemDelta:
		var p protocol.ItemDeltaNotification
		if json.Unmarshal(f.Params, &p) != nil {
			return
		}
		if live := s.timelines[p.SessionID]; live != nil && live.turnID == p.TurnID {
			if entry := live.items[p.ItemID]; entry != nil {
				entry.deltas.WriteString(p.Delta)
			}
		}
	}
}

type timelineSnapshot struct {
	Items     []protocol.Item `json:"items"`
	LiveItems []protocol.Item `json:"liveItems,omitempty"`
	TurnID    string          `json:"turnId,omitempty"`
	Approvals []frame         `json:"approvals,omitempty"`
}

// Read the durable history without holding the output lock. Retry only if a
// turn starts or finishes during that read. The reply and live notifications
// share the output lock, so subsequent deltas always follow the snapshot.
func (s *Server) writeTimelineSnapshot(ctx context.Context, id json.RawMessage, sessionID string) {
	for ctx.Err() == nil {
		s.writeMu.Lock()
		generation := s.timelineGeneration
		s.writeMu.Unlock()
		snapshot := timelineSnapshot{}
		if session := s.session(sessionID); session != nil {
			snapshot.Items = session.History()
		} else {
			items, err := agent.StoredHistory(ctx, s.db, sessionID)
			if err != nil {
				s.writeError(id, codeInternal, err.Error())
				return
			}
			snapshot.Items = items
		}
		s.writeMu.Lock()
		if generation != s.timelineGeneration {
			s.writeMu.Unlock()
			continue
		}
		if live := s.timelines[sessionID]; live != nil {
			snapshot.TurnID = live.turnID
			// Persisted tool calls have synthetic IDs until the tool returns.
			// Match the last persisted occurrence only when its live ID is absent.
			latestToolID := make(map[string]string)
			for _, item := range snapshot.Items {
				if item.Kind == protocol.ItemToolCall {
					latestToolID[item.CallID] = item.ID
				}
			}
			duplicates := make(map[string]bool)
			for _, entry := range live.order {
				if entry.item.Kind == protocol.ItemToolCall && entry.item.CallID != "" {
					duplicates[latestToolID[entry.item.CallID]] = true
				}
			}
			snapshot.Items = slices.DeleteFunc(snapshot.Items, func(item protocol.Item) bool {
				return live.items[item.ID] != nil || duplicates[item.ID]
			})
			for _, entry := range live.order {
				item := entry.item
				item.Text += entry.deltas.String()
				snapshot.LiveItems = append(snapshot.LiveItems, item)
			}
		}
		s.outboundMu.Lock()
		var requestIDs []int64
		for key, request := range s.outboundApprovals {
			var p protocol.ApprovalRequestParams
			if json.Unmarshal(request.Params, &p) == nil && p.SessionID == sessionID {
				requestIDs = append(requestIDs, key)
			}
		}
		sort.Slice(requestIDs, func(i, j int) bool { return requestIDs[i] < requestIDs[j] })
		for _, key := range requestIDs {
			snapshot.Approvals = append(snapshot.Approvals, s.outboundApprovals[key])
		}
		s.outboundMu.Unlock()
		raw, err := json.Marshal(snapshot)
		if err == nil {
			s.writeLocked(frame{JSONRPC: "2.0", ID: id, Result: raw})
		}
		s.writeMu.Unlock()
		if err != nil {
			s.writeError(id, codeInternal, err.Error())
		}
		return
	}
}
