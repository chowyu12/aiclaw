# The installed app must recover the old goal and reopen an existing chat.
seed_rust_session_db() {
  if [[ -e "$1" ]]; then
    echo "Use a clean simulator for the Rust smoke test. Database already exists at $1." >&2
    return 1
  fi
  sqlite3 "$1" <<'SQL'
CREATE TABLE sessions (
  id TEXT PRIMARY KEY, title TEXT, created_at INTEGER, updated_at INTEGER,
  workdir TEXT, model TEXT, turn_count INTEGER, config TEXT, messages TEXT
);
INSERT INTO sessions VALUES (
  'rust-smoke', 'Migrated chat', 0, 0, '', 'smoke-fixture', 1,
  '{"model":{"model":"smoke-fixture"}}',
  '[{"Role":"user","Content":"Restore this message","ID":"smoke-message"}]'
);
CREATE TABLE work_state (session_id TEXT, kind TEXT, body TEXT);
INSERT INTO work_state VALUES ('rust-smoke', 'goal', '{"status":"active"}');
SQL
}

rust_session_was_restored() {
  [[ "$(sqlite3 -readonly "$1" "
    SELECT COUNT(*) FROM sessions JOIN work_state ON work_state.session_id=sessions.id
    WHERE sessions.id='rust-smoke' AND sessions.workdir LIKE '%/workspace'
      AND work_state.kind='goal' AND json_extract(body,'$.status')='paused'
      AND json_extract(config,'$.approvalPolicy') IN ('always','on-write');
  " 2>/dev/null)" == 1 ]]
}
