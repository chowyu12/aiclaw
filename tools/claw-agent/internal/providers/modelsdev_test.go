package providers

import (
	"context"
	"path/filepath"
	"testing"
	"time"

	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/appdb"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/protocol"
)

// models.dev 的解析。
//
// 映射错了不会报错，只会「我同步了，那个视觉模型还是不在候选里」——用户
// 无从排查，所以按真实数据的形状逐条钉。样本取自那份表里实际出现过的组合。
const sample = `{
  "openrouter": {
    "models": {
      "google/gemini-3-pro": {
        "id": "google/gemini-3-pro",
        "modalities": {"input": ["audio","image","pdf","text","video"], "output": ["text"]},
        "limit": {"context": 1048576, "output": 65536}
      },
      "openai/gpt-5.4": {
        "id": "openai/gpt-5.4",
        "modalities": {"input": ["text"], "output": ["text"]},
        "limit": {"context": 272000}
      }
    }
  },
  "digitalocean": {
    "models": {
      "stable-diffusion-3.5-large": {
        "id": "stable-diffusion-3.5-large",
        "modalities": {"input": ["text"], "output": ["image"]}
      },
      "mimo-tts": {
        "id": "mimo-tts",
        "modalities": {"input": ["text"], "output": ["audio"]}
      },
      "green-s": {
        "id": "green-s",
        "modalities": {"input": ["audio"], "output": ["text"]}
      },
      "only-video": {
        "id": "only-video",
        "modalities": {"input": ["text"], "output": ["video"]}
      }
    }
  }
}`

func catalog(t *testing.T) *Catalog {
	t.Helper()
	parsed, err := ParseCatalog([]byte(sample))
	if err != nil {
		t.Fatalf("解析失败：%v", err)
	}
	return parsed
}

func TestRolesFromModalities(t *testing.T) {
	c := catalog(t)
	for _, tc := range []struct {
		model string
		want  []protocol.ModelRole
		why   string
	}{
		{"google/gemini-3-pro", []protocol.ModelRole{protocol.RoleVision, protocol.RoleSTT}, "输入有图有音频"},
		{"openai/gpt-5.4", nil, "纯文本模型不该有任何标记"},
		{"stable-diffusion-3.5-large", []protocol.ModelRole{protocol.RoleImage}, "输出是图"},
		{"mimo-tts", []protocol.ModelRole{protocol.RoleTTS}, "输出是音频"},
		{"green-s", []protocol.ModelRole{protocol.RoleSTT}, "输入是音频"},
		{"only-video", nil, "视频不映射：内核没有处理它的路径"},
	} {
		got := c.Roles(tc.model)
		if len(got) != len(tc.want) {
			t.Errorf("%s 的能力 = %v，想要 %v（%s）", tc.model, got, tc.want, tc.why)
			continue
		}
		for _, want := range tc.want {
			if !hasRole(got, want) {
				t.Errorf("%s 少了 %s（%s）", tc.model, want, tc.why)
			}
		}
	}
}

func TestRolesFallsBackToBareName(t *testing.T) {
	c := catalog(t)
	// 同一个模型在 OpenRouter 里填 `google/gemini-3-pro`，在官方端点里填
	// `gemini-3-pro`——两种写法都要认出来。
	if roles := c.Roles("gemini-3-pro"); len(roles) == 0 {
		t.Error("去掉 provider 前缀之后应当仍能匹配")
	}
	if roles := c.Roles("完全不存在的模型"); roles != nil {
		t.Errorf("没有的模型应当返回 nil，实际 %v", roles)
	}
}

func TestRolesIgnoresCaseAndSpace(t *testing.T) {
	c := catalog(t)
	if roles := c.Roles("  MIMO-TTS  "); len(roles) != 1 || roles[0] != protocol.RoleTTS {
		t.Errorf("大小写与空格不该影响匹配：%v", roles)
	}
}

func TestRolesDoesNotMatchByPrefix(t *testing.T) {
	c := catalog(t)
	// `gpt-5.4` 与 `gpt-5.4-mini` 是两个能力不同的模型。按前缀匹配会把
	// 前者的能力安到后者头上，那种错没人查得出来。
	if roles := c.Roles("gpt-5.4-mini"); roles != nil {
		t.Errorf("不该按前缀匹配：%v", roles)
	}
}

func TestContextWindowComesFromTheTable(t *testing.T) {
	c := catalog(t)
	entry, ok := c.Lookup("google/gemini-3-pro")
	if !ok || entry.Context != 1048576 {
		t.Errorf("窗口 = %d，想要 1048576", entry.Context)
	}
	// 纯文本模型没有能力标记，但仍然要能查到窗口——那正是用户最需要自动填的那格。
	plain, ok := c.Lookup("gpt-5.4")
	if !ok {
		t.Fatal("纯文本模型也要进索引：它有窗口")
	}
	if len(plain.Roles) != 0 || plain.Context != 272000 {
		t.Errorf("纯文本模型 = %+v，想要没有能力、窗口 272000", plain)
	}
}

func TestParseCatalogRejectsGarbage(t *testing.T) {
	if _, err := ParseCatalog([]byte("not json")); err == nil {
		t.Error("坏数据应当报错，而不是当成一张空表——空表会让同步静默无效")
	}
}

func TestAutoMarkDoesNotTurnNameHintsIntoCapabilities(t *testing.T) {
	db, err := appdb.Open(filepath.Join(t.TempDir(), "app.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	store := New(db)
	ctx := context.Background()
	p, err := store.Create(ctx, protocol.ProviderCreateParams{Name: "fixture", Models: []string{"unknown-vl", "legacy-vl#vision", "known"}})
	if err != nil {
		t.Fatal(err)
	}
	prior, at := cachedResult, cachedAt
	cachedResult, cachedAt = &Catalog{byName: map[string]Entry{"known": {Roles: []protocol.ModelRole{protocol.RoleVision}}}}, time.Now()
	t.Cleanup(func() { cachedResult, cachedAt = prior, at })
	result, err := store.AutoMark(ctx, p.ID)
	if err != nil {
		t.Fatal(err)
	}
	view := result.Provider
	if result.Guessed != 2 || result.Matched != 1 || view.Models[0] != "unknown-vl" || view.ModelRoutes["unknown-vl"].Capabilities.Vision != "" {
		t.Fatalf("name hints promoted: %+v", result)
	}
	if !hasRole(view.ModelRoutes["legacy-vl"].UnverifiedRoles, protocol.RoleVision) || view.Models[1] != "legacy-vl#vision" {
		t.Fatal("legacy mark should be retained with uncertain provenance")
	}
	if route := view.ModelRoutes["known"]; route.Evidence["vision"].Source != "public-catalog" || len(route.UnverifiedRoles) != 0 {
		t.Fatal("lost verified catalog role", route)
	}
}
