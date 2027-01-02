CREATE TABLE IF NOT EXISTS providers (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL UNIQUE,
  url TEXT NOT NULL,                            -- empty: Anthropic itself
  key TEXT NOT NULL,
  enabled INTEGER NOT NULL,
  key_at INTEGER,                               -- when the key was entered, NULL: before this was recorded
  key_notice INTEGER NOT NULL DEFAULT 0         -- 1: the human was told that it expires soon
);

CREATE TABLE IF NOT EXISTS models (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  provider_id INTEGER NOT NULL REFERENCES providers(id),
  name TEXT NOT NULL UNIQUE,                    -- for agents
  api_name TEXT NOT NULL,                       -- for the provider
  description TEXT NOT NULL,
  input REAL NOT NULL,                          -- prices in USD per million tokens
  cache_read REAL NOT NULL,
  cache_write REAL NOT NULL,
  output REAL NOT NULL,
  effort TEXT NOT NULL,                         -- empty: don't send any
  context_limit INTEGER NOT NULL,               -- tokens
  enabled INTEGER NOT NULL,
  is_default INTEGER NOT NULL DEFAULT 0
);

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
  quiet_at INTEGER,                             -- wake at this time to take notes, unless something happens before
  budget_notice INTEGER NOT NULL DEFAULT 0,     -- start of the day of the last budget notice
  dreamed INTEGER NOT NULL DEFAULT 0,           -- the last run before the last dream
  memory_limit REAL,                            -- GB of RAM, NULL: the default
  model_id INTEGER,                             -- NULL or not enabled: the default model
  created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS agent_names ON agents(parent_id, name) WHERE state != 'destroyed';

CREATE TABLE IF NOT EXISTS messages (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  from_id INTEGER REFERENCES agents(id),        -- NULL: see via
  via TEXT,                                     -- human | hub | task:<id> | inbox:<name>, which can also have a from_id
  to_id INTEGER REFERENCES agents(id),          -- NULL: to_url or, without one, the human or PARENT_URL
  to_url TEXT,                                  -- an inbox on another hub
  body TEXT NOT NULL,
  refs TEXT NOT NULL DEFAULT '[]',
  images TEXT NOT NULL DEFAULT '[]',            -- file names in uploads/
  files TEXT NOT NULL DEFAULT '[]',             -- see files.rs
  secrets TEXT NOT NULL DEFAULT '[]',           -- where they are, never the values, see secrets.rs
  question TEXT,                                -- NULL: not a question to the human, else see db.rs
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

CREATE TABLE IF NOT EXISTS tasks (              -- commands that run right now, deleted when they end
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  agent_id INTEGER NOT NULL REFERENCES agents(id),
  place_id INTEGER NOT NULL REFERENCES agents(id), -- in whose container it runs
  command TEXT NOT NULL,
  started_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS runs (               -- what happened in them is in the log files
  id INTEGER PRIMARY KEY,
  agent_id INTEGER NOT NULL REFERENCES agents(id),
  started_at INTEGER NOT NULL,
  ended_at INTEGER,
  outcome TEXT,
  dream INTEGER NOT NULL DEFAULT 0              -- 1: the agent was asked to dream in it
);
CREATE INDEX IF NOT EXISTS agent_runs ON runs(agent_id);

CREATE TABLE IF NOT EXISTS calls (              -- one row per model call, for budgets
  id INTEGER PRIMARY KEY,
  run_id INTEGER NOT NULL REFERENCES runs(id),
  agent_id INTEGER NOT NULL REFERENCES agents(id),
  at INTEGER NOT NULL,
  model TEXT NOT NULL,                          -- as the API reported it
  model_id INTEGER,
  input INTEGER NOT NULL,
  cache_read INTEGER NOT NULL,
  cache_write INTEGER NOT NULL,
  output INTEGER NOT NULL,
  cost REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS agent_calls ON calls(agent_id, at);

CREATE TABLE IF NOT EXISTS voice (              -- at most one row
  id INTEGER PRIMARY KEY CHECK (id = 1),
  url TEXT NOT NULL,                            -- empty: OpenAI itself
  key TEXT NOT NULL,
  model TEXT NOT NULL,
  voice TEXT NOT NULL,
  video_price REAL NOT NULL DEFAULT 0.02,       -- USD per minute of video, on top of the price
  price REAL NOT NULL                           -- USD per minute
);

CREATE TABLE IF NOT EXISTS voice_lines (
  token TEXT PRIMARY KEY,
  agent_id INTEGER NOT NULL REFERENCES agents(id),
  name TEXT NOT NULL,
  callers TEXT NOT NULL,                        -- who has the URL and how far to trust them
  instructions TEXT NOT NULL,                   -- for the voice
  greeting TEXT NOT NULL,                       -- empty: the voice waits for the caller
  update_minutes INTEGER,                       -- NULL: no regular updates
  voice TEXT NOT NULL DEFAULT '',               -- empty: the one from the settings
  UNIQUE (agent_id, name)
);

CREATE TABLE IF NOT EXISTS voice_calls (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  agent_id INTEGER NOT NULL REFERENCES agents(id),
  line TEXT,                                    -- NULL: the human, from the web UI
  session TEXT NOT NULL DEFAULT '',             -- its id at the provider
  started_at INTEGER NOT NULL,
  ended_at INTEGER,
  seconds INTEGER NOT NULL DEFAULT 0,           -- as billed
  video_seconds INTEGER NOT NULL DEFAULT 0,     -- how many of them with video
  cost REAL NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS agent_voice_calls ON voice_calls(agent_id, started_at);
