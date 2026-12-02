//go:build android || aiclaw_native_sqlite

package sqlitedriver

import (
	"errors"

	sqlite3 "github.com/mattn/go-sqlite3"
)

// Use SQLite's C implementation with the Android NDK libc filesystem APIs.
const Name = "sqlite3"
const ForeignKeys = "?_foreign_keys=on"

func IsCorruption(err error) bool {
	var sqliteErr sqlite3.Error
	return errors.As(err, &sqliteErr) && (sqliteErr.Code == sqlite3.ErrCorrupt || sqliteErr.Code == sqlite3.ErrNotADB)
}
