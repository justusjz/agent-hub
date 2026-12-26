CREATE TABLE IF NOT EXISTS agents (
  id INTEGER PRIMARY KEY,
  parent_id INTEGER REFERENCES agents(id),      -- NULL: the root agent
  name TEXT NOT NULL,
  brief TEXT NOT NULL,
  budget REAL NOT NULL,                         -- USD per UTC day, including descendants
  disk_limit REAL NOT NULL,                     -- GB, home directory and container
  disk_mark INTEGER NOT NULL DEFAULT 0,         -- 0: fine, 1: warned, else: bytes when last stopped
  state TEXT NOT NULL DEFAULT 'active',         -- active | stopped | destroyed
  failures INTEGER NOT NULL DEFAULT 0,          -- consecutive failed runs
  retry_at INTEGER,                             -- wake at this time even without new messages
  budget_notice INTEGER NOT NULL DEFAULT 0,     -- start of the day of the last budget notice
  created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS agent_names ON agents(parent_id, name) WHERE state != 'destroyed';

CREATE TABLE IF NOT EXISTS messages (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  from_id INTEGER REFERENCES agents(id),        -- NULL: see via
  via TEXT,                                     -- human | hub | inbox:<name>, which can also have a from_id
  to_id INTEGER REFERENCES agents(id),          -- NULL: to_url or, without one, the human or PARENT_URL
  to_url TEXT,                                  -- an inbox on another hub
  body TEXT NOT NULL,
  refs TEXT NOT NULL DEFAULT '[]',
  created_at INTEGER NOT NULL,
  delivered_at INTEGER,                         -- shown to the agent, or accepted by ntfy / PARENT_URL
  handled_at INTEGER
);
CREATE INDEX IF NOT EXISTS open_messages ON messages(to_id, handled_at);

CREATE TABLE IF NOT EXISTS inboxes (            -- besides those that every agent has for its parent and children
  token TEXT PRIMARY KEY,
  agent_id INTEGER NOT NULL REFERENCES agents(id),
  name TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  UNIQUE (agent_id, name)
);

CREATE TABLE IF NOT EXISTS runs (
  id INTEGER PRIMARY KEY,
  agent_id INTEGER NOT NULL REFERENCES agents(id),
  started_at INTEGER NOT NULL,
  ended_at INTEGER,
  outcome TEXT
);
CREATE INDEX IF NOT EXISTS agent_runs ON runs(agent_id);

CREATE TABLE IF NOT EXISTS events (             -- what happened in a run, for debugging
  id INTEGER PRIMARY KEY,
  run_id INTEGER NOT NULL REFERENCES runs(id),
  at INTEGER NOT NULL,
  kind TEXT NOT NULL,                           -- input | output
  body TEXT NOT NULL                            -- JSON content blocks
);
CREATE INDEX IF NOT EXISTS run_events ON events(run_id);

CREATE TABLE IF NOT EXISTS calls (              -- one row per model call, for budgets
  id INTEGER PRIMARY KEY,
  run_id INTEGER NOT NULL REFERENCES runs(id),
  agent_id INTEGER NOT NULL REFERENCES agents(id),
  at INTEGER NOT NULL,
  model TEXT NOT NULL,
  input INTEGER NOT NULL,
  cache_read INTEGER NOT NULL,
  cache_write INTEGER NOT NULL,
  output INTEGER NOT NULL,
  cost REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS agent_calls ON calls(agent_id, at);
