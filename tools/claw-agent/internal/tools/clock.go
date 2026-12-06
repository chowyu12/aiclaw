package tools

import (
	"context"
	"encoding/json"
	"fmt"
	"time"
	_ "time/tzdata"
)

type deviceZoneKey struct{}

// WithDeviceUTCOffset uses the device's offset for this turn, including tool calls.
func WithDeviceUTCOffset(ctx context.Context, minutes *int) context.Context {
	if minutes == nil || *minutes < -14*60 || *minutes > 14*60 {
		return ctx
	}
	return context.WithValue(ctx, deviceZoneKey{}, time.FixedZone("", *minutes*60))
}

func WithDeviceTimeZone(ctx context.Context, name string, minutes *int) context.Context {
	if name != "" && name != "Local" && len(name) <= 128 {
		if zone, err := time.LoadLocation(name); err == nil {
			return context.WithValue(ctx, deviceZoneKey{}, zone)
		}
	}
	return WithDeviceUTCOffset(ctx, minutes)
}

func DeviceNow(ctx context.Context) time.Time {
	now := time.Now()
	if zone, ok := ctx.Value(deviceZoneKey{}).(*time.Location); ok {
		return now.In(zone)
	}
	return now
}

func currentTimeTool() Tool {
	return Tool{
		Name: "current_time",
		Description: "Get the local machine's current date and time (including weekday and time zone). " +
			"Whenever you need to work out a relative date such as \"today/yesterday/the last N days\" or \"this month\", call this first instead of guessing.",
		Effect: EffectRead,
		Schema: schema(map[string]any{}),
		Handler: func(ctx context.Context, _ json.RawMessage, _ *Env) (string, error) {
			return DescribeNow(DeviceNow(ctx)), nil
		},
	}
}

// DescribeNow 把一个时刻写成给模型看的一行。
//
// 导出是因为系统提示词也用它——两处用同一种写法，模型不用适应两种格式。
// 带上星期与时区：「最近一周」按周几算，而时区错了整件事就偏一天。
func DescribeNow(now time.Time) string {
	zone, _ := now.Zone()
	if zone != "" {
		zone += ", "
	}
	return fmt.Sprintf(
		"%s %s %s (time zone %sUTC%s)",
		now.Format("2006-01-02"),
		now.Weekday().String(),
		now.Format("15:04"),
		zone,
		now.Format("-07:00"),
	)
}
