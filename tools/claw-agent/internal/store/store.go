// Package store 把会话存进 data home 下的一个 SQLite 库。
//
// Android 使用通过 NDK libc 访问私有目录的 SQLite C 驱动。
// 桌面驱动用 github.com/glebarez/go-sqlite——modernc.org/sqlite 的一个分支，同样是把
// SQLite 翻译成 Go 的纯 Go 实现，**不需要 cgo**。选它而不是 modernc 本尊，是因为
// 同一个二进制里应用库（gorm + glebarez/sqlite）已经带着它，而两个包都注册名为
// "sqlite" 的 database/sql 驱动，同时链进来进程一启动就 panic：
// "sql: Register called twice for driver sqlite"。
// 这一点是硬要求：开了 cgo 就没法交叉编译（macOS 上出不了 Windows 包），
// 还要求每台构建机装好 C 工具链。换驱动前先确认新的那个也不需要 cgo。
//
// 为什么不是一个会话一个 JSON 文件（最早的做法）：
//   - 列表要读全部文件再逐个解析，会话一多就慢，而列表每轮都要刷；
//   - 写到一半被杀会留下坏文件，得靠「临时文件 + 改名」自己保证原子性；
//   - 跨会话查询（按更新时间排序、按工作目录筛）只能在内存里做。
//
// SQLite 把这三件事都变成别人的问题。
package store

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"golang.org/x/text/cases"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/chowyu12/aiclaw/internal/i18n"
	"github.com/chowyu12/aiclaw/internal/sqlitedriver"
	"github.com/chowyu12/aiclaw/internal/sqlitehealth"
)

// Session 是一个会话的完整存档。Config 与 Messages 由调用方给出原始 JSON——
// store 不关心它们的内部结构，避免每加一个字段就要改这里。
type Session struct {
	ID        string
	Title     string
	CreatedAt time.Time
	UpdatedAt time.Time
	Workdir   string
	Model     string
	TurnCount int
	Config    json.RawMessage
	Messages  json.RawMessage
}

// Summary 是会话列表里的一行，不带消息正文。
type Summary struct {
	ID        string
	Title     string
	CreatedAt time.Time
	UpdatedAt time.Time
	Workdir   string
	Model     string
	TurnCount int
	/** 搜索时命中的那一小段正文。只有 Search 会填。 */
	Snippet     string
	MatchItemID string
	/** 子 agent 的父会话 id（存在 config 的 parentId 里）；普通会话为空。 */
	ParentID string
	/** 归档的时刻；没归档是零值。 */
	ArchivedAt time.Time
}

type Store struct {
	db *sql.DB
	// usage 是用量记录的后台写入队列（见 usage.go）。
	usage *usageWriter
}

const schema = `
CREATE TABLE IF NOT EXISTS sessions (
  id          TEXT PRIMARY KEY,
  title       TEXT NOT NULL DEFAULT '',
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL,
  workdir     TEXT NOT NULL DEFAULT '',
  model       TEXT NOT NULL DEFAULT '',
  turn_count  INTEGER NOT NULL DEFAULT 0,
  config      TEXT NOT NULL DEFAULT '{}',
  messages    TEXT NOT NULL DEFAULT '[]'
);
CREATE INDEX IF NOT EXISTS sessions_updated_at ON sessions (updated_at DESC);
`

// Open 打开（必要时创建）data home 下的会话库。
func Open(dataHome string) (*Store, error) {
	if err := os.MkdirAll(dataHome, 0o755); err != nil {
		return nil, fmt.Errorf("%s%w", i18n.D("创建数据目录失败："), err)
	}
	path := filepath.Join(dataHome, "sessions.db")

	// WAL：读不挡写。列表查询和轮次结束后的写入会撞在一起，默认的
	// 回滚日志模式下后者会把前者堵住。
	// busy_timeout：撞上了就等，而不是立刻返回 SQLITE_BUSY——那会让
	// 「保存会话失败」变成一个随机出现的错误。
	dsn := "file:" + path + sqlitedriver.ForeignKeys
	db, err := sql.Open(sqlitedriver.Name, dsn)
	if err != nil {
		return nil, fmt.Errorf("%s%w", i18n.D("打开会话库失败："), err)
	}
	// 单连接。modernc 的驱动本身是并发安全的，但把写串起来能彻底避开
	// SQLITE_BUSY；这个库的写入量是「每轮一次」，不值得为并发写调优。
	db.SetMaxOpenConns(1)
	if err := sqlitehealth.Check(context.Background(), db); err != nil {
		db.Close()
		return nil, sqlitehealth.Preserve(path, err)
	}
	if _, err := db.ExecContext(context.Background(), "PRAGMA busy_timeout(5000); PRAGMA journal_mode(WAL)"); err != nil {
		db.Close()
		return nil, sqlitehealth.Preserve(path, err)
	}

	if _, err := db.ExecContext(context.Background(), schema+workSchema); err != nil {
		db.Close()
		return nil, fmt.Errorf("%s%w", i18n.D("初始化会话库失败："), err)
	}
	if err := ensureUsageSchema(context.Background(), db); err != nil {
		db.Close()
		return nil, err
	}
	if err := ensureArchiveColumn(context.Background(), db); err != nil {
		db.Close()
		return nil, err
	}
	if err := ensureManualTitleColumn(context.Background(), db); err != nil {
		db.Close()
		return nil, err
	}
	store := &Store{db: db}
	store.startUsageWriter()
	return store, nil
}

// Close 先把还在队列里的用量记录写完，再关库。
func (s *Store) Close() error {
	s.flushUsage()
	return s.db.Close()
}

// Save 写入或覆盖一个会话。
func (s *Store) Save(ctx context.Context, session Session) error {
	if session.Config == nil {
		session.Config = json.RawMessage("{}")
	}
	if session.Messages == nil {
		session.Messages = json.RawMessage("[]")
	}
	_, err := s.db.ExecContext(ctx, `
INSERT INTO sessions (id, title, created_at, updated_at, workdir, model, turn_count, config, messages)
VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
ON CONFLICT(id) DO UPDATE SET
  title = CASE WHEN sessions.manual_title <> '' THEN sessions.manual_title ELSE excluded.title END,
  updated_at = excluded.updated_at,
  workdir = excluded.workdir,
  model = excluded.model,
  turn_count = excluded.turn_count,
  config = excluded.config,
  messages = excluded.messages`,
		session.ID, session.Title,
		session.CreatedAt.UnixMilli(), session.UpdatedAt.UnixMilli(),
		session.Workdir, session.Model, session.TurnCount,
		string(session.Config), string(session.Messages),
	)
	if err != nil {
		return fmt.Errorf("%s%w", i18n.D("保存会话失败："), err)
	}
	return nil
}

// ErrNotFound 表示库里没有这个会话。
var ErrNotFound error = notFoundError{}

// notFoundError 在取文字时才翻译：包级变量初始化时界面语言还没定下来。
type notFoundError struct{}

func (notFoundError) Error() string { return i18n.D("会话不存在") }

func (s *Store) Load(ctx context.Context, id string) (Session, error) {
	row := s.db.QueryRowContext(ctx, `
SELECT id, title, created_at, updated_at, workdir, model, turn_count, config, messages
FROM sessions WHERE id = ?`, id)

	var session Session
	var created, updated int64
	var config, messages string
	err := row.Scan(&session.ID, &session.Title, &created, &updated,
		&session.Workdir, &session.Model, &session.TurnCount, &config, &messages)
	if err == sql.ErrNoRows {
		return Session{}, ErrNotFound
	}
	if err != nil {
		return Session{}, fmt.Errorf("%s%w", i18n.D("读取会话失败："), err)
	}
	session.CreatedAt = time.UnixMilli(created)
	session.UpdatedAt = time.UnixMilli(updated)
	session.Config = json.RawMessage(config)
	session.Messages = json.RawMessage(messages)
	return session, nil
}

// ensureArchiveColumn 给老库补上 archived_at 列（3.6.7 之前没有）。
func ensureArchiveColumn(ctx context.Context, db *sql.DB) error {
	rows, err := db.QueryContext(ctx, `PRAGMA table_info(sessions)`)
	if err != nil {
		return fmt.Errorf("%s%w", i18n.D("读会话表结构失败："), err)
	}
	has := false
	for rows.Next() {
		var (
			cid      int
			name     string
			kind     string
			notNull  int
			fallback sql.NullString
			primary  int
		)
		if err := rows.Scan(&cid, &name, &kind, &notNull, &fallback, &primary); err != nil {
			rows.Close()
			return fmt.Errorf("%s%w", i18n.D("读会话表结构失败："), err)
		}
		has = has || name == "archived_at"
	}
	rows.Close()
	if has {
		return nil
	}
	if _, err := db.ExecContext(ctx, `ALTER TABLE sessions ADD COLUMN archived_at INTEGER NOT NULL DEFAULT 0`); err != nil {
		return fmt.Errorf("%s%w", i18n.D("给会话表加归档列失败："), err)
	}
	return nil
}

// List 按更新时间倒序列出没归档的会话，不带消息正文。
func (s *Store) List(ctx context.Context) ([]Summary, error) {
	return s.listWhere(ctx, `archived_at = 0`, `updated_at DESC`)
}

// ListArchived 列出归档了的会话，最近归档的在前。
func (s *Store) ListArchived(ctx context.Context) ([]Summary, error) {
	return s.listWhere(ctx, `archived_at > 0`, `archived_at DESC`)
}

// ListAll 列出全部会话，归档的也在内。删除、归档一整支时按它找子会话。
func (s *Store) ListAll(ctx context.Context) ([]Summary, error) {
	return s.listWhere(ctx, `1 = 1`, `updated_at DESC`)
}

func (s *Store) listWhere(ctx context.Context, where, order string) ([]Summary, error) {
	rows, err := s.db.QueryContext(ctx, `
SELECT id, title, created_at, updated_at, workdir, model, turn_count,
  COALESCE(json_extract(config, '$.parentId'), ''), archived_at
FROM sessions WHERE `+where+` ORDER BY `+order)
	if err != nil {
		return nil, fmt.Errorf("%s%w", i18n.D("列出会话失败："), err)
	}
	defer rows.Close()

	summaries := []Summary{}
	for rows.Next() {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		var summary Summary
		var created, updated, archived int64
		if err := rows.Scan(&summary.ID, &summary.Title, &created, &updated,
			&summary.Workdir, &summary.Model, &summary.TurnCount, &summary.ParentID, &archived); err != nil {
			return nil, fmt.Errorf("%s%w", i18n.D("列出会话失败："), err)
		}
		summary.CreatedAt = time.UnixMilli(created)
		summary.UpdatedAt = time.UnixMilli(updated)
		if archived > 0 {
			summary.ArchivedAt = time.UnixMilli(archived)
		}
		summaries = append(summaries, summary)
	}
	return summaries, rows.Err()
}

// SetArchived 归档（at 非零）或恢复（at 为零）几个会话。
func (s *Store) SetArchived(ctx context.Context, ids []string, at time.Time) error {
	value := int64(0)
	if !at.IsZero() {
		value = at.UnixMilli()
	}
	for _, id := range ids {
		if _, err := s.db.ExecContext(ctx, `UPDATE sessions SET archived_at = ? WHERE id = ?`, value, id); err != nil {
			return fmt.Errorf("%s%w", i18n.D("归档会话失败："), err)
		}
	}
	return nil
}

// Search matches decoded titles and non-system message text with Unicode case folding.
func (s *Store) Search(ctx context.Context, keyword string, limit int) ([]Summary, error) {
	return s.SearchStream(ctx, keyword, limit, nil)
}

// SearchStream emits verified provisional matches; only the final list defines ordering.
func (s *Store) SearchStream(ctx context.Context, keyword string, limit int, partial func([]Summary)) ([]Summary, error) {
	keyword = strings.TrimSpace(keyword)
	if keyword == "" {
		return s.List(ctx)
	}
	if limit <= 0 {
		limit = 50
	}
	seen := map[string]bool{}
	batch := []Summary{}
	emit := func(item Summary) {
		if partial == nil || seen[item.ID] {
			return
		}
		seen[item.ID] = true
		batch = append(batch, item)
		if len(batch) == 10 {
			partial(batch)
			batch = nil
		}
	}
	flush := func() {
		if len(batch) > 0 {
			partial(batch)
			batch = nil
		}
	}
	if partial != nil {
		rows, err := s.db.QueryContext(ctx, `SELECT id,title,created_at,updated_at,workdir,model,turn_count,COALESCE(json_extract(config,'$.parentId'),'') FROM sessions WHERE archived_at=0 ORDER BY updated_at DESC`)
		if err != nil {
			return nil, err
		}
		for rows.Next() {
			if err := ctx.Err(); err != nil {
				rows.Close()
				return nil, err
			}
			var item Summary
			var created, updated int64
			if err = rows.Scan(&item.ID, &item.Title, &created, &updated, &item.Workdir, &item.Model, &item.TurnCount, &item.ParentID); err != nil {
				rows.Close()
				return nil, err
			}
			if foldedIndex(item.Title, keyword) >= 0 || foldedIndex(item.Workdir, keyword) >= 0 {
				item.CreatedAt = time.UnixMilli(created)
				item.UpdatedAt = time.UnixMilli(updated)
				emit(item)
			}
			if len(seen) >= limit {
				break
			}
		}
		err = rows.Err()
		rows.Close()
		if err != nil {
			return nil, err
		}
		flush()
	}
	rows, err := s.db.QueryContext(ctx, `
SELECT id, title, created_at, updated_at, workdir, model, turn_count, messages,
  COALESCE(json_extract(config, '$.parentId'), '')
FROM sessions
WHERE archived_at = 0
ORDER BY updated_at DESC`)
	if err != nil {
		return nil, fmt.Errorf("%s%w", i18n.D("搜索会话失败："), err)
	}
	defer rows.Close()

	summaries := []Summary{}
	for rows.Next() {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		var summary Summary
		var created, updated int64
		var messages string
		if err := rows.Scan(&summary.ID, &summary.Title, &created, &updated,
			&summary.Workdir, &summary.Model, &summary.TurnCount, &messages, &summary.ParentID); err != nil {
			return nil, fmt.Errorf("%s%w", i18n.D("搜索会话失败："), err)
		}
		summary.CreatedAt = time.UnixMilli(created)
		summary.UpdatedAt = time.UnixMilli(updated)
		summary.Snippet, summary.MatchItemID = snippet(messages, keyword)
		if foldedIndex(summary.Title, keyword) < 0 && foldedIndex(summary.Workdir, keyword) < 0 && summary.Snippet == "" {
			continue
		}
		summaries = append(summaries, summary)
		emit(summary)
		if len(summaries) == limit {
			break
		}
	}
	if ctx.Err() != nil {
		return nil, ctx.Err()
	}
	flush()
	return summaries, rows.Err()
}

// snippet 从消息正文里取一段含关键词的上下文，给搜索结果显示。
//
// 解析成消息数组再找，而不是在原始 JSON 上找：后者会把转义序列、字段名、
// base64 的图片一起搜进去，显示出来是一串乱码。
func snippet(messages, keyword string) (string, string) {
	var parsed []struct {
		ID         string
		ToolCallID string
		Shown      *struct {
			Text   string
			Hidden bool
		}
		Role    string `json:"Role"`
		Content string `json:"Content"`
	}
	if json.Unmarshal([]byte(messages), &parsed) != nil {
		return "", ""
	}
	for _, message := range parsed {
		// 系统提示词里有工作目录、工具名这些，命中了对用户没有意义。
		if strings.EqualFold(message.Role, "system") {
			continue
		}
		if message.Shown != nil {
			if message.Shown.Hidden {
				continue
			}
			message.Content = message.Shown.Text
		}
		at := foldedIndex(message.Content, keyword)
		if at < 0 {
			continue
		}
		runes := []rune(message.Content)
		// 按 rune 切，别把一个汉字劈成两半。
		start := at
		from := max(0, start-30)
		to := min(len(runes), start+len([]rune(keyword))+40)
		text := strings.TrimSpace(string(runes[from:to]))
		if from > 0 {
			text = "…" + text
		}
		if to < len(runes) {
			text += "…"
		}
		if message.Role == "tool" {
			return text, message.ToolCallID
		}
		return text, message.ID
	}
	return "", ""
}

// Delete 删除一个会话。不存在时不算错误——调用方多半只是想确保它没了。
func (s *Store) Delete(ctx context.Context, id string) error {
	if _, err := s.db.ExecContext(ctx, `DELETE FROM sessions WHERE id = ?`, id); err != nil {
		return fmt.Errorf("%s%w", i18n.D("删除会话失败："), err)
	}
	return nil
}

func (s *Store) IsArchived(ctx context.Context, id string) (bool, error) {
	var at int64
	err := s.db.QueryRowContext(ctx, `SELECT archived_at FROM sessions WHERE id = ?`, id).Scan(&at)
	return at != 0, err
}

// Map every folded byte back to its source rune, including expanding folds
// such as ß -> ss. Never apply transformed byte offsets to original UTF-8.
func foldedIndex(text, keyword string) int {
	fold := cases.Fold()
	at := strings.Index(fold.String(text), fold.String(keyword))
	if at < 0 {
		return -1
	}
	offset := 0
	for index, r := range []rune(text) {
		offset += len(fold.String(string(r)))
		if offset > at {
			return index
		}
	}
	return -1
}
