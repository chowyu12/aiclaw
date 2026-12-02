//go:build !android && !aiclaw_native_sqlite

// Package sqlitedriver selects the SQLite implementation for the host platform.
package sqlitedriver

import _ "github.com/glebarez/go-sqlite"

const Name = "sqlite"
const ForeignKeys = "?_pragma=foreign_keys(1)"

func IsCorruption(error) bool { return false }
