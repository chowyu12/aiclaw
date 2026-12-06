package agent

import (
	"context"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/llm"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/tools"
)

func TestRequestClockPrefersNamedZoneAndFallsBackToClientOffset(t *testing.T) {
	offset := -5 * 60
	for _, tc := range []struct {
		name    string
		seconds int
	}{
		{"Asia/Kathmandu", (5*60 + 45) * 60},
		{"Invalid/Zone", offset * 60},
	} {
		ctx := tools.WithDeviceTimeZone(context.Background(), tc.name, &offset)
		if _, actual := tools.DeviceNow(ctx).Zone(); actual != tc.seconds {
			t.Errorf("%s offset = %d, want %d", tc.name, actual, tc.seconds)
		}
	}
}

func TestCurrentTimeRefreshesAcrossDaysWithoutChangingHistory(t *testing.T) {
	history := []llm.Message{
		{Role: llm.RoleSystem, Content: "system"},
		{Role: llm.RoleUser, Content: "Check the concert schedule"},
		{Role: llm.RoleAssistant, Content: "November 28 is today"},
		{Role: llm.RoleUser, Content: "What is still upcoming?"},
		{Role: llm.RoleUser, Content: "(Screenshot)", Shown: &llm.Shown{Hidden: true}},
	}
	zone := time.FixedZone("Shanghai", 8*3600)
	for _, day := range []int{5, 6} {
		now := time.Date(2026, 12, day, 0, 15, 0, 0, zone)
		req := slices.Clone(history)
		addCurrentTime(req, now)
		for _, index := range []int{0, 3} {
			if !strings.Contains(req[index].Content, now.Format("2006-01-02")) ||
				!strings.Contains(req[index].Content, "UTC+08:00") {
				t.Fatalf("message %d has no current local date: %q", index, req[index].Content)
			}
		}
		for _, index := range []int{1, 2, 4} {
			if req[index].Content != history[index].Content {
				t.Fatalf("message %d changed: %q", index, req[index].Content)
			}
		}
	}
	if history[0].Content != "system" || history[3].Content != "What is still upcoming?" {
		t.Fatal("persisted messages absorbed the request clock")
	}
}
