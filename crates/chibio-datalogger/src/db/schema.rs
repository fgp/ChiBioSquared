//! The schema of `experiment.sqlite` (docs/design.md, "The experiment database").
//!
//! There is one schema, created fresh with the database ([`SCHEMA`]).
//! `PRAGMA user_version` is [`SCHEMA_VERSION`] and is checked for equality
//! only: a database of any other version is refused. There are no migrations.

// Defined with the readers (`chibio-store-read`).
pub use chibio_store_read::{APPLICATION_ID, SCHEMA_VERSION};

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
  -- Free text.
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

-- The experiment's time base (docs/design.md, "Experiment time and the
-- time base"): one row per boot of the experiment (its segment), naming one
-- instant in three bases: exp (experiment time, s), boot (CLOCK_BOOTTIME of
-- that boot, s) and real (epoch ms; NULL: floating, the boot's real time is
-- not known). The first row (segment 0) is the start (exp 0) and always has
-- real; a later row is a boot's instant (boot 0) at the highest experiment
-- time stored before it. Written by the manager (a row per boot, at its
-- first resume) and the datalogger (real, while the clock is trusted;
-- only the current boot's row). boot_id finds the current boot's row.
CREATE TABLE time_base (
  segment INTEGER PRIMARY KEY,
  exp REAL NOT NULL,
  boot REAL NOT NULL,
  real INTEGER,
  boot_id TEXT NOT NULL UNIQUE
) STRICT;

-- The data stream (proposal-rpc-redesign 5.1): numbered per device by the
-- datalogger. kind: 0 a history row (its values in sample_values), 1 an
-- event. The only time is the experiment time when the datalogger read it
-- (NULL without a run context); real time comes from time_base.
CREATE TABLE records (
  dev INTEGER NOT NULL REFERENCES devices,
  seq INTEGER NOT NULL,
  kind INTEGER NOT NULL CHECK (kind BETWEEN 0 AND 1),
  t_exp REAL,
  slot TEXT,
  source TEXT NOT NULL,
  event TEXT,
  data TEXT,
  PRIMARY KEY (dev, seq)
) STRICT, WITHOUT ROWID;
CREATE INDEX records_event ON records(dev, event) WHERE event IS NOT NULL;
CREATE INDEX records_t_exp ON records(dev, t_exp);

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

-- The checkpoint the stored state is from: the highest seq given before it
-- and its experiment time.
CREATE TABLE state_commits (
  dev INTEGER PRIMARY KEY REFERENCES devices,
  seq INTEGER NOT NULL,
  t_exp REAL
) STRICT;

-- The datalogger's clean-stop mark (proposal 5.3): written when it stopped
-- after every reactor's last messages were written; removed when it opens
-- the experiment again. Without it at an open, uncommitted records of the
-- last run may have been lost.
CREATE TABLE clean_stop (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  at INTEGER NOT NULL
) STRICT;

-- History values (changes only: fill forward) with experiment time and
-- real time (epoch ms) as in the CSV export: the row of a time is the last
-- with exp < t_exp (the first for the start), its real time that of the
-- last anchored row at or before it, carried forward.
CREATE VIEW samples AS
SELECT d.device_id AS device_id,
       coalesce(d.name, d.device_id) AS reactor,
       r.seq AS seq,
       r.t_exp AS t_exp,
       (SELECT a.real + CAST(round((r.t_exp - a.exp) * 1000) AS INTEGER)
          FROM time_base a
         WHERE a.real IS NOT NULL
           AND a.segment <= coalesce((SELECT max(b.segment) FROM time_base b WHERE b.exp < r.t_exp),
                                     (SELECT min(b.segment) FROM time_base b))
         ORDER BY a.segment DESC LIMIT 1) AS t_real,
       r.slot AS slot,
       r.source AS source,
       v.name AS variable,
       sv.value AS value
FROM sample_values sv
JOIN records r ON r.dev = sv.dev AND r.seq = sv.seq
JOIN devices d ON d.dev = r.dev
JOIN variables v ON v.var = sv.var;
"#;

