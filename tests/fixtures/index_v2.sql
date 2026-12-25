BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS events (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  commit_oid TEXT NOT NULL,
  ts_ns INTEGER NOT NULL,
  before_tree TEXT,
  after_tree TEXT NOT NULL,
  cause TEXT NOT NULL,
  actor TEXT NOT NULL,
  session_id TEXT,
  turn INTEGER,
  prompt_id TEXT,
  agent_id TEXT,
  agent_type TEXT,
  tool TEXT,
  tool_use_id TEXT,
  lane TEXT NOT NULL DEFAULT 'main',
  note TEXT,
  ambiguous TEXT
);
CREATE INDEX IF NOT EXISTS events_ts ON events (ts_ns);
CREATE INDEX IF NOT EXISTS events_turn ON events (turn);
CREATE TABLE IF NOT EXISTS event_paths (
  seq INTEGER NOT NULL,
  path TEXT NOT NULL,
  before_oid TEXT,
  after_oid TEXT,
  before_mode INTEGER,
  after_mode INTEGER,
  added INTEGER,
  removed INTEGER,
  PRIMARY KEY (path, seq)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS event_paths_seq ON event_paths (seq);
CREATE TABLE IF NOT EXISTS spans (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  parent TEXT,
  session_id TEXT,
  number INTEGER,
  agent_type TEXT,
  start_seq INTEGER NOT NULL,
  end_seq INTEGER,
  start_ns INTEGER,
  end_ns INTEGER,
  summary TEXT
);
CREATE INDEX IF NOT EXISTS spans_kind ON spans (kind, number);
CREATE TABLE IF NOT EXISTS commit_offers (
  turn_end_seq INTEGER PRIMARY KEY,
  offered_ns INTEGER,
  committed_oid TEXT
);
CREATE TABLE IF NOT EXISTS stat_cache (
  lane TEXT NOT NULL,
  path TEXT NOT NULL,
  mtime_ns INTEGER NOT NULL,
  ctime_ns INTEGER NOT NULL,
  size INTEGER NOT NULL,
  ino INTEGER NOT NULL,
  mode INTEGER NOT NULL,
  oid TEXT NOT NULL,
  racy INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (lane, path)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS intents (
  tool_use_id TEXT PRIMARY KEY,
  path TEXT NOT NULL,
  opened_ns INTEGER NOT NULL,
  pre_oid TEXT,
  pre_mode INTEGER,
  agent_id TEXT,
  session_id TEXT
);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT);
COMMIT;
PRAGMA journal_mode = WAL;
PRAGMA user_version = 2;
