# The existing-session fixture proves the installed app reached Rust startup.
seed_rust_session_db() {
  if [[ -e "$1" ]]; then
    echo "Use a clean simulator for the Rust smoke test. Database already exists at $1." >&2
    return 1
  fi
  sqlite3 "$1" <<'SQL'
CREATE TABLE sessions (
  id TEXT PRIMARY KEY, title TEXT, created_at INTEGER, updated_at INTEGER,
  workdir TEXT, model TEXT, turn_count INTEGER, config TEXT
);
INSERT INTO sessions VALUES ('rust-smoke', 'Migrated chat', 0, 0, '', '', 0, '{}');
CREATE TABLE work_state (session_id TEXT, kind TEXT, body TEXT);
INSERT INTO work_state VALUES ('rust-smoke', 'goal', '{"status":"active"}');
SQL
}

rust_session_was_opened() {
  [[ "$(sqlite3 -readonly "$1" "SELECT json_extract(body,'$.status') FROM work_state WHERE session_id='rust-smoke'" 2>/dev/null)" == paused ]]
}
