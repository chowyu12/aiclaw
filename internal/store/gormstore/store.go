package gormstore

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	stdlog "log"
	"os"
	"time"

	log "github.com/sirupsen/logrus"
	"gorm.io/gorm"
	"gorm.io/gorm/logger"

	sqliteDriver "github.com/glebarez/sqlite"
	mysqlDriver "gorm.io/driver/mysql"
	pgDriver "gorm.io/driver/postgres"

	"github.com/chowyu12/aiclaw/internal/config"
	"github.com/chowyu12/aiclaw/internal/model"
	"github.com/chowyu12/aiclaw/internal/secrets"
	"github.com/chowyu12/aiclaw/internal/sqlitedriver"
	"github.com/chowyu12/aiclaw/internal/sqlitehealth"
)

type GormStore struct {
	db *gorm.DB
	// cipher 非空时凭据列（模型服务 / 搜索引擎的 Key、插件的 secret 配置）
	// 写入加密、读出解密。见 secrets.go。
	cipher *secrets.Cipher
}

func New(cfg config.DatabaseConfig) (*GormStore, error) {
	var dialector gorm.Dialector
	switch cfg.Driver {
	case "mysql":
		dialector = mysqlDriver.Open(cfg.DSN)
	case "postgres":
		dialector = pgDriver.Open(cfg.DSN)
	case "sqlite":
		dialector = &sqliteDriver.Dialector{DSN: cfg.DSN, DriverName: sqlitedriver.Name}
	default:
		return nil, fmt.Errorf("unsupported database driver: %s", cfg.Driver)
	}

	db, err := gorm.Open(dialector, &gorm.Config{
		// The kernel reserves stdout for JSON-RPC frames.
		Logger: logger.New(stdlog.New(os.Stderr, "", stdlog.LstdFlags), logger.Config{
			LogLevel:             logger.Warn,
			SlowThreshold:        200 * time.Millisecond,
			ParameterizedQueries: true,
		}),
		SkipDefaultTransaction: true,
	})
	if err != nil {
		if db != nil {
			if sqlDB, closeErr := db.DB(); closeErr == nil {
				sqlDB.Close()
			}
		}
		return nil, fmt.Errorf("open database: %w", err)
	}

	sqlDB, err := db.DB()
	if err != nil {
		return nil, fmt.Errorf("get underlying db: %w", err)
	}
	if cfg.MaxOpenConns > 0 {
		sqlDB.SetMaxOpenConns(cfg.MaxOpenConns)
	}
	if cfg.MaxIdleConns > 0 {
		sqlDB.SetMaxIdleConns(cfg.MaxIdleConns)
	}
	if cfg.Driver == "sqlite" {
		if err := sqlitehealth.Check(context.Background(), sqlDB); err != nil {
			sqlDB.Close()
			return nil, fmt.Errorf("check database: %w", err)
		}
	}

	if cfg.AutoMigrate == nil || *cfg.AutoMigrate {
		if err := autoMigrate(db); err != nil {
			sqlDB.Close()
			return nil, fmt.Errorf("auto migrate: %w", err)
		}
		log.WithField("driver", cfg.Driver).Info("database connected and migrated")
	} else {
		log.WithField("driver", cfg.Driver).Info("database connected (auto_migrate disabled)")
	}

	return &GormStore{db: db}, nil
}

func autoMigrate(db *gorm.DB) error {
	legacyRouting := db.Migrator().HasTable(&model.Provider{}) && !db.Migrator().HasColumn(&model.Provider{}, "routing_mode")
	if err := dropReplacedIndexes(db); err != nil {
		return err
	}
	if err := db.AutoMigrate(
		&model.Provider{},
		&model.MCPServer{},
		&model.Project{},
		&model.Thread{},
		&model.RolloutItem{},
		&model.MemoryItem{},
		&model.MemoryRevision{},
		&model.MemoryEvidence{},
		&model.File{},
		&model.SearchEngineConfig{},
		&model.Skill{},
		&model.Plugin{},
		&model.PluginConfig{},
		&model.ChannelBinding{},
		&model.ChannelConnection{},
		&model.AppSetting{},
	); err != nil {
		return err
	}
	if legacyRouting {
		// Older Claude/Gemini presets explicitly meant OpenAI-compatible endpoints.
		// Preserve those contracts, and any explicit native protocol from development builds.
		if err := db.Model(&model.Provider{}).Where("api_protocol <> ? OR type IN ?", model.APIChatCompletions, []model.ProviderType{model.ProviderClaude, model.ProviderGemini}).Update("routing_mode", "manual").Error; err != nil {
			return err
		}
	}
	return migrateChannelConnections(db)
}

func TestConnection(cfg config.DatabaseConfig) error {
	var dialector gorm.Dialector
	switch cfg.Driver {
	case "mysql":
		dialector = mysqlDriver.Open(cfg.DSN)
	case "postgres":
		dialector = pgDriver.Open(cfg.DSN)
	case "sqlite":
		dialector = &sqliteDriver.Dialector{DSN: cfg.DSN, DriverName: sqlitedriver.Name}
	default:
		return fmt.Errorf("unsupported database driver: %s", cfg.Driver)
	}

	db, err := gorm.Open(dialector, &gorm.Config{
		Logger: logger.Default.LogMode(logger.Silent),
	})
	if err != nil {
		return fmt.Errorf("open database: %w", err)
	}
	sqlDB, err := db.DB()
	if err != nil {
		return fmt.Errorf("get underlying db: %w", err)
	}
	defer sqlDB.Close()
	return sqlDB.Ping()
}

func (s *GormStore) Close() error {
	sqlDB, err := s.db.DB()
	if err != nil {
		return err
	}
	return sqlDB.Close()
}

func notFound(err error) error {
	if errors.Is(err, gorm.ErrRecordNotFound) {
		return sql.ErrNoRows
	}
	return err
}

func paginate(q model.ListQuery) (offset, limit int) {
	page := q.Page
	if page < 1 {
		page = 1
	}
	size := q.PageSize
	if size < 1 {
		size = 20
	}
	return (page - 1) * size, size
}

func isValidSQLIdentifier(s string) bool {
	if s == "" {
		return false
	}
	for _, r := range s {
		if !((r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') || (r >= '0' && r <= '9') || r == '_') {
			return false
		}
	}
	return true
}

func setRelation(tx *gorm.DB, table, col1, col2 string, id int64, relIDs []int64) error {
	if !isValidSQLIdentifier(table) || !isValidSQLIdentifier(col1) || !isValidSQLIdentifier(col2) {
		return fmt.Errorf("invalid SQL identifier in setRelation: table=%q col1=%q col2=%q", table, col1, col2)
	}
	if err := tx.Exec("DELETE FROM "+table+" WHERE "+col1+" = ?", id).Error; err != nil {
		return err
	}
	for _, rid := range relIDs {
		if err := tx.Exec("INSERT INTO "+table+" ("+col1+", "+col2+") VALUES (?, ?)", id, rid).Error; err != nil {
			return err
		}
	}
	return nil
}
