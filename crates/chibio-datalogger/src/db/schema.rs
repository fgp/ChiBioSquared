//! The schema of `experiment.sqlite` (docs/design.md, "The experiment database").
//!
//! There is one schema, created fresh with the database ([`SCHEMA`]).
//! `PRAGMA user_version` is [`SCHEMA_VERSION`] and is checked for equality
//! only: a database of any other version is refused. There are no migrations.

// Defined with the readers (`chibio-store-read`).
pub use chibio_store_read::{APPLICATION_ID, SCHEMA_VERSION};

/// Limit of `experiment.notes` in bytes (UTF-8).
pub const MAX_NOTES_BYTES: usize = 64 * 1024;

/// Page size of new databases. Set before the first table is created
/// (chosen by measuring the flash writes of 4096 vs 1024).
pub const PAGE_SIZE: u32 = 4096;

/// Creates the schema in an empty database (inside a transaction).
pub const SCHEMA: &str = r#"
-- Experiment metadata; the manager's.
CREATE TABLE experiment (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  folder TEXT NOT NULL,
  name TEXT NOT NULL,
  created INTEGER NOT NULL,
  created_clock TEXT NOT NULL,
  -- The "ending" mark (proposal 6.2), written first by end_experiment.
  ending INTEGER,
  ended INTEGER,
  -- Free text, at most MAX_NOTES_BYTES.
  notes TEXT NOT NULL DEFAULT '',
  -- The scripts offered first when a reactor is added (JSON RunConfig);
  -- NULL: the standard set.
  default_config TEXT
) STRICT;

-- Devices. The reactor inserts its own row at its first start (joined_at);
-- the supervisor owns `name` and may insert a row to name a device that has
-- not joined (joined_at NULL).
CREATE TABLE devices (
  dev INTEGER PRIMARY KEY,
  device_id TEXT NOT NULL UNIQUE,
  name TEXT,
  joined_at INTEGER
) STRICT;

-- The members (proposal 6.2): per chosen device, the scripts of its first
-- start (JSON [ScriptRow {name, path, sha256}]) and which to activate (JSON
-- [name]); written by the manager. No leave: a member stays one until the
-- end. In the order added (rowid).
CREATE TABLE members (
  device_id TEXT NOT NULL UNIQUE,
  scripts TEXT NOT NULL,
  activate TEXT NOT NULL,
  added_at INTEGER NOT NULL
) STRICT;

-- The experiment's copy of the script library (<experiment>/scripts/),
-- written by the supervisor when it creates the database, never changed.
-- Paths and hashes only: the database holds no script source (user,
-- 2026-12-15); the hash lets a reactor refuse a copy that was altered.
-- The declarations of each copied file, loaded at the creation: `info` the
-- JSON ScriptInfo (title, description, standard, needs, owns, exports), or
-- `error` the reason it does not load.
CREATE TABLE scripts (
  path TEXT PRIMARY KEY,
  sha256 TEXT NOT NULL,
  info TEXT,
  error TEXT,
  CHECK ((info IS NULL) <> (error IS NULL))
) STRICT;

-- Segments, derived from the records by the writer in the same transaction.
CREATE TABLE segments (
  dev INTEGER NOT NULL REFERENCES devices,
  segment INTEGER NOT NULL,
  tentative INTEGER NOT NULL,
  gap_s REAL,
  true_resume_wall INTEGER,
  unresolved INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (dev, segment)
) STRICT, WITHOUT ROWID;

-- The data stream (proposal-rpc-redesign 5.1): numbered per device by the
-- datalogger. kind: 0 a history row (its values in sample_values), 1 an
-- event (2 and 3, phase A's clock records, are no longer written). t_mono
-- (CLOCK_MONOTONIC, ns) and boot_id when the datalogger read it: the
-- tentative wall times of the current boot are corrected from them once the
-- clock is trusted. t_exp and segment are NULL without a run context.
CREATE TABLE records (
  dev INTEGER NOT NULL REFERENCES devices,
  seq INTEGER NOT NULL,
  kind INTEGER NOT NULL CHECK (kind BETWEEN 0 AND 3),
  t_wall INTEGER NOT NULL,
  t_mono INTEGER NOT NULL DEFAULT 0,
  boot_id TEXT NOT NULL DEFAULT '',
  t_exp REAL,
  t_tentative INTEGER NOT NULL,
  segment INTEGER,
  slot TEXT,
  source TEXT NOT NULL,
  event TEXT,
  data TEXT,
  PRIMARY KEY (dev, seq)
) STRICT, WITHOUT ROWID;
CREATE INDEX records_event ON records(dev, event) WHERE event IS NOT NULL;
CREATE INDEX records_t_exp ON records(dev, t_exp);
CREATE INDEX records_tentative ON records(boot_id) WHERE t_tentative;

CREATE TABLE variables (
  var INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  type TEXT NOT NULL CHECK (type IN ('bool', 'int', 'float', 'string')),
  UNIQUE (name, type)
) STRICT;

-- History: only the record variables a checkpoint changed (all of them at
-- the first checkpoint after the device's state started over and the first
-- of a segment). Readers fill forward; a NULL value ends a variable (its key
-- was removed).
CREATE TABLE sample_values (
  dev INTEGER NOT NULL,
  seq INTEGER NOT NULL,
  var INTEGER NOT NULL REFERENCES variables,
  value ANY,
  PRIMARY KEY (dev, seq, var),
  FOREIGN KEY (dev, seq) REFERENCES records
) STRICT, WITHOUT ROWID;
CREATE INDEX sample_values_var ON sample_values(dev, var, seq);

-- A device's consistent state as of its last commit (proposal 5.1): one row
-- per key. Scalars as SQLite values, arrays and maps as JSON text; meta the
-- key's metadata as JSON. All rows of a device are replaced at the first
-- write after its run/generation changed.
CREATE TABLE state (
  dev INTEGER NOT NULL REFERENCES devices,
  key TEXT NOT NULL,
  value ANY,
  meta TEXT,
  PRIMARY KEY (dev, key)
) STRICT, WITHOUT ROWID;

-- The checkpoint the stored state is from: the highest seq given before it,
-- its stamps, and when it was written.
CREATE TABLE state_commits (
  dev INTEGER PRIMARY KEY REFERENCES devices,
  seq INTEGER NOT NULL,
  t_wall INTEGER NOT NULL,
  t_mono INTEGER NOT NULL,
  boot_id TEXT NOT NULL,
  t_exp REAL,
  t_tentative INTEGER NOT NULL,
  written_at INTEGER NOT NULL
) STRICT;

-- The datalogger's clean-stop mark (proposal 5.3): written when it stopped
-- after every reactor's last messages were written; removed when it opens
-- the experiment again. Without it at an open, uncommitted records of the
-- last run may have been lost.
CREATE TABLE clean_stop (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  at INTEGER NOT NULL
) STRICT;

-- History values (changes only: fill forward) with the clock corrections
-- applied and the epoch, as in the CSV export: 0 if the time is known, else
-- the number (1, 2, ...) of the segment among those whose times are
-- provisional.
CREATE VIEW samples AS
SELECT d.device_id AS device_id,
       coalesce(d.name, d.device_id) AS reactor,
       r.seq AS seq,
       r.t_wall + CASE WHEN r.t_tentative AND s.gap_s IS NOT NULL
                       THEN CAST(round(s.gap_s * 1000) AS INTEGER) ELSE 0 END AS t_wall,
       r.t_exp + CASE WHEN r.t_tentative AND s.gap_s IS NOT NULL
                      THEN s.gap_s ELSE 0 END AS t_exp,
       CASE WHEN r.t_tentative AND s.gap_s IS NULL
            THEN (SELECT count(*) FROM segments p
                  WHERE p.dev = r.dev AND p.segment <= r.segment AND p.tentative AND p.gap_s IS NULL)
            ELSE 0 END AS epoch,
       r.slot AS slot,
       r.source AS source,
       v.name AS variable,
       sv.value AS value
FROM sample_values sv
JOIN records r ON r.dev = sv.dev AND r.seq = sv.seq
JOIN devices d ON d.dev = r.dev
JOIN variables v ON v.var = sv.var
LEFT JOIN segments s ON s.dev = r.dev AND s.segment = r.segment;
"#;

