//! Experiment folders, metadata and the current-experiment pointer
//! (docs/design.md, "Storage layout on disk").
//!
//! The metadata (name, creation, join list, readable names, `ended`) lives in
//! the experiment database `experiments/<folder>/experiment.sqlite`; the
//! pointer `state/current_experiment.json` stays a JSON file.
//!
//! Ownership: the supervisor calls everything that writes (create, names,
//! end, the pointer, the durability [`tick`](ExperimentStore::tick)); it keeps
//! one cached [`SupervisorDb`] connection for the experiment it writes to.
//! Reactor processes only read here (their own rows are written through
//! [`ReactorDb`](super::db::ReactorDb)); a device joins the list by its first
//! commit.
//!
//! # Decisions
//! * `create_experiment` does not set the current pointer; the supervisor
//!   calls [`ExperimentStore::set_current`] right after (it may first have to
//!   apply a time confirmation, docs/design.md, "Clock trust").
//! * A pointer that names an *ended* experiment means `end_experiment` was
//!   interrupted between marking and deleting the pointer: the pointer is
//!   deleted and there is no current experiment (no fallback scan, which would
//!   revive an older run).
//! * Folders without `experiment.sqlite` (an interrupted `create_experiment`)
//!   are skipped (logged at debug level), never deleted.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chibio_api::control::{RunConfig, ScriptInfo};
use chibio_api::data::{CurrentExperimentFile, ExperimentFile, SCHEMA_VERSION, experiment_folder_name};
use chibio_api::ids::DeviceId;
use chibio_api::time::ClockTrust;
use chibio_clock::{Clock, EpochMs};

use super::db::{DbError, DbReader, ExperimentMeta, ScriptFile, SupervisorDb, TickReport, db_path};
use chibio_script::library::walk_roots;
use super::io::{list_names, read_json, to_json_pretty};
use super::{Io, Layout, Result, StorageError, io_err, sha256_hex};

/// The current experiment as found by [`ExperimentStore::current_experiment`].
#[derive(Clone, Debug, PartialEq)]
pub struct CurrentExperiment {
    pub folder: String,
    pub experiment: ExperimentFile,
    /// The pointer was missing or unreadable and was rebuilt by scanning.
    pub recovered: bool,
}

#[derive(Clone)]
pub struct ExperimentStore {
    layout: Layout,
    io: Io,
    clock: Arc<dyn Clock>,
    /// The supervisor's connection to the experiment it last wrote to.
    sup: Arc<Mutex<Option<(String, SupervisorDb)>>>,
}

fn check_folder(folder: &str) -> Result<()> {
    if folder.is_empty() || folder == "." || folder == ".." || folder.contains(['/', '\\', '\0']) {
        return Err(StorageError::Invalid(format!("invalid experiment folder {folder:?}")));
    }
    Ok(())
}

fn check_schema(schema: u32, what: &str) -> Result<()> {
    if schema == SCHEMA_VERSION {
        Ok(())
    } else {
        Err(StorageError::Invalid(format!("{what}: unsupported schema {schema}")))
    }
}

/// The metadata of an experiment database as the `ExperimentFile` contract
/// type: `devices` are the joined ones in join order.
fn experiment_file(r: &DbReader) -> Result<ExperimentFile> {
    let m = r.experiment()?;
    let devs = r.devices()?;
    Ok(ExperimentFile {
        name: m.name,
        folder: m.folder,
        created: m.created,
        created_clock: m.created_clock,
        devices: devs.iter().filter(|d| d.joined_at.is_some()).map(|d| d.device_id.clone()).collect(),
        reactor_names: devs.into_iter().filter_map(|d| d.name.map(|n| (d.device_id, n))).collect(),
        ended: m.ended,
        notes: m.notes,
        default_config: m.default_config,
    })
}

impl ExperimentStore {
    pub fn new(layout: Layout, io: Io, clock: Arc<dyn Clock>) -> Self {
        ExperimentStore { layout, io, clock, sup: Arc::new(Mutex::new(None)) }
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn io(&self) -> &Io {
        &self.io
    }

    /// `experiments/<folder>/experiment.sqlite`.
    pub fn db_path(&self, folder: &str) -> PathBuf {
        db_path(&self.layout.experiment_dir(folder))
    }

    /// [`Self::db_path`] for a folder that came from a caller: refuses names
    /// that are not a plain folder name (`..`, separators).
    pub fn checked_db_path(&self, folder: &str) -> Result<PathBuf> {
        check_folder(folder)?;
        Ok(self.db_path(folder))
    }

    /// Deletes an experiment with all its data. The caller makes sure that it
    /// is not the current one.
    pub fn delete_experiment(&self, folder: &str) -> Result<()> {
        let db = self.checked_db_path(folder)?;
        if !db.exists() {
            return Err(StorageError::NotFound(db));
        }
        let mut sup = self.sup.lock().unwrap_or_else(|e| e.into_inner());
        if sup.as_ref().is_some_and(|(f, _)| f == folder) {
            *sup = None;
        }
        // The database first: without it the folder is no experiment, also
        // if the rest is interrupted.
        self.io.remove_file(&db)?;
        self.io.remove_tree(&self.layout.experiment_dir(folder))
    }

    /// Supervisor start-up: deletes leftover `*.tmp` in `state/` and in every
    /// experiment folder (an interrupted `create_experiment`).
    pub fn cleanup_stale_tmp(&self) -> Result<()> {
        let mut dirs = vec![self.layout.root_state_dir()];
        dirs.extend(list_names(&self.layout.experiments_dir()).into_iter().map(|f| self.layout.experiment_dir(&f)));
        for d in dirs {
            for n in list_names(&d) {
                if n.ends_with(".tmp") || n.ends_with(".tmp-journal") {
                    self.io.remove_tree(&d.join(n))?;
                }
            }
        }
        Ok(())
    }

    /// Runs `f` on the supervisor's connection to `folder` (opened and checked
    /// on first use).
    fn with_sup<T>(&self, folder: &str, f: impl FnOnce(&SupervisorDb) -> std::result::Result<T, DbError>) -> Result<T> {
        check_folder(folder)?;
        let mut g = self.sup.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref().is_none_or(|(f, _)| f != folder) {
            *g = None;
            let db = SupervisorDb::open(&self.db_path(folder))?;
            *g = Some((folder.to_string(), db));
        }
        let (_, db) = g.as_ref().expect("opened above");
        Ok(f(db)?)
    }

    // ----- experiments -----

    /// Creates `experiments/<created>_<name>[-n]/` with a copy of the script
    /// library under the roots `library` (`scripts/`, every script
    /// [`walk_roots`] finds, the earlier root winning, paths kept) and its database with the experiment row, the copied files'
    /// paths, SHA-256 and declarations (table `scripts`) and the given
    /// readable names. `describe(root, path)` loads the declarations of the
    /// copied script `path` under `root` (the supervisor's
    /// [`ScriptLibrary::describe`](chibio_script::library::ScriptLibrary::describe)).
    /// `created` must be a trusted time (the caller applies `confirm_time`
    /// first if needed).
    ///
    /// The scripts are copied and synced before the database is created:
    /// the database appears last (renamed into place), so a folder with a
    /// database always has its complete copy, and an interrupted creation
    /// leaves a folder without one, which is skipped. Reactors run only from
    /// this copy (user, 2026-12-15): later changes to the library do not
    /// reach the experiment.
    pub fn create_experiment(
        &self,
        name: &str,
        created: EpochMs,
        created_clock: ClockTrust,
        reactor_names: BTreeMap<DeviceId, String>,
        library: &[impl AsRef<Path>],
        describe: &dyn Fn(&Path, &str) -> ScriptInfo,
    ) -> Result<ExperimentFile> {
        let base = experiment_folder_name(created, name);
        self.io.create_dir_all(&self.layout.experiments_dir())?;
        let mut n = 1u32;
        let folder = loop {
            let candidate = if n == 1 { base.clone() } else { format!("{base}-{n}") };
            match self.io.create_dir(&self.layout.experiment_dir(&candidate)) {
                Ok(()) => break candidate,
                Err(StorageError::AlreadyExists(_)) => n += 1,
                Err(e) => return Err(e),
            }
        };
        self.io.sync(&self.layout.experiments_dir())?;
        let mut scripts = self.copy_library(library, &folder)?;
        // Loaded from the copy, once all of it is there: a script may refer
        // to the others.
        let copy = self.layout.scripts_dir(&folder);
        for s in &mut scripts {
            let mut info = describe(&copy, &s.path);
            s.info = match info.error.take() {
                Some(e) => Err(e),
                None => Ok(info),
            };
        }
        let meta = ExperimentMeta { folder: folder.clone(), name: name.to_string(), created, created_clock, ended: None, notes: String::new(), default_config: None };
        let db = SupervisorDb::create(&self.db_path(&folder), &meta, &scripts)?;
        for (d, n) in &reactor_names {
            db.set_name(d, Some(n))?;
        }
        db.tick()?;
        *self.sup.lock().unwrap_or_else(|e| e.into_inner()) = Some((folder.clone(), db));
        self.read_experiment(&folder)
    }

    /// Copies the scripts of the `library` roots into the experiment's `scripts/`,
    /// each file and then each directory (deepest first, the experiment
    /// folder last) synced, and returns what the database records of them
    /// (without the declarations: loaded by the caller).
    /// The whole library (about 70 KB) rather than the scripts reactors will
    /// use: a reactor that joins later picks any of them.
    fn copy_library(&self, library: &[impl AsRef<Path>], folder: &str) -> Result<Vec<ScriptFile>> {
        let dest = self.layout.scripts_dir(folder);
        self.io.create_dir_all(&dest)?;
        let mut dirs = BTreeSet::new();
        let mut out = Vec::new();
        for (full, rel) in walk_roots(library) {
            let bytes = std::fs::read(&full).map_err(io_err(&full))?;
            let to = dest.join(&rel);
            if let Some(parent) = to.parent()
                && parent != dest
            {
                self.io.create_dir_all(parent)?;
                dirs.extend(parent.ancestors().take_while(|d| *d != dest).map(Path::to_path_buf));
            }
            self.io.write_synced(&to, &bytes)?;
            out.push(ScriptFile {
                path: rel.to_string_lossy().replace('\\', "/"),
                sha256: sha256_hex(&bytes),
                info: Err(String::new()),
            });
        }
        // Children before their parents: longer paths first.
        let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
        dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        for d in dirs.iter().chain([&dest, &self.layout.experiment_dir(folder)]) {
            self.io.sync(d)?;
        }
        Ok(out)
    }

    /// The experiment's metadata (read-only; any process).
    pub fn read_experiment(&self, folder: &str) -> Result<ExperimentFile> {
        check_folder(folder)?;
        let r = DbReader::open(&self.db_path(folder))?;
        experiment_file(&r)
    }

    /// The experiment's copy of the script library as recorded in its
    /// database at the creation (read-only; any process): path → SHA-256.
    pub fn script_hashes(&self, folder: &str) -> Result<BTreeMap<String, String>> {
        check_folder(folder)?;
        let r = DbReader::open(&self.db_path(folder))?;
        Ok(r.experiment_script_hashes()?)
    }

    /// All readable experiments, oldest first (by `created`, then folder).
    /// Folders without a readable database are skipped (logged).
    pub fn list_experiments(&self) -> Vec<ExperimentFile> {
        let mut v: Vec<ExperimentFile> = list_names(&self.layout.experiments_dir())
            .iter()
            .filter(|f| self.layout.experiment_dir(f).is_dir())
            .filter_map(|f| match self.read_experiment(f) {
                Ok(e) => Some(e),
                Err(StorageError::NotFound(_)) => {
                    tracing::debug!("experiment folder {f}: no experiment.sqlite, skipped");
                    None
                }
                Err(e) => {
                    tracing::warn!("skipping experiment folder {f}: {e}");
                    None
                }
            })
            .collect();
        v.sort_by(|a, b| (a.created, &a.folder).cmp(&(b.created, &b.folder)));
        v
    }

    /// Sets (or with `None` removes) the readable name of a reactor.
    pub fn set_reactor_name(&self, folder: &str, device: &DeviceId, name: Option<&str>) -> Result<ExperimentFile> {
        self.with_sup(folder, |db| db.set_name(device, name))?;
        self.read_experiment(folder)
    }

    /// Sets the scripts offered first when a reactor is added.
    pub fn set_default_config(&self, folder: &str, config: &RunConfig) -> Result<ExperimentFile> {
        self.with_sup(folder, |db| db.set_default_config(config))?;
        self.read_experiment(folder)
    }

    /// Replaces the experiment's free-text notes (at most
    /// [`MAX_NOTES_BYTES`](super::db::schema::MAX_NOTES_BYTES); `Invalid`
    /// beyond). Works for the current experiment (the supervisor's cached
    /// connection) and for ended ones: their database is opened by a
    /// temporary supervisor handle and closed again with a truncating checkpoint.
    pub fn set_notes(&self, folder: &str, notes: &str) -> Result<ExperimentFile> {
        check_folder(folder)?;
        let cached = self.sup.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|(f, _)| f == folder);
        if cached {
            self.with_sup(folder, |db| db.set_notes(notes))?;
        } else {
            let db = SupervisorDb::open(&self.db_path(folder))?;
            db.set_notes(notes)?;
            if let Err(e) = db.shutdown_tick() {
                tracing::warn!("checkpoint of {folder} after setting the notes: {e}");
            }
        }
        self.read_experiment(folder)
    }

    /// Marks the experiment ended at `ended` (idempotent: an earlier `ended`
    /// is kept), makes the database durable and closes the supervisor's
    /// connection (truncating the WAL). The caller then calls
    /// [`clear_current`](Self::clear_current).
    pub fn end_experiment(&self, folder: &str, ended: EpochMs) -> Result<ExperimentFile> {
        self.with_sup(folder, |db| db.end(ended).map(|_| ()))?;
        let e = self.read_experiment(folder)?;
        self.close();
        Ok(e)
    }

    /// The durability tick (every `wal_checkpoint_interval`, by the supervisor): commits of
    /// every process become durable (`wal_checkpoint(PASSIVE)`).
    pub fn tick(&self, folder: &str) -> Result<TickReport> {
        self.with_sup(folder, |db| db.tick())
    }

    /// Clean shutdown of the supervisor: a final truncating checkpoint, then
    /// the connection is closed.
    pub fn close(&self) {
        let taken = self.sup.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some((folder, db)) = taken {
            match db.shutdown_tick() {
                Ok(r) if r.busy => tracing::warn!("final checkpoint of {folder}: the WAL was not truncated (busy)"),
                Ok(_) => {}
                Err(e) => tracing::warn!("final checkpoint of {folder}: {e}"),
            }
        }
    }

    /// Newest `last_commit_wall` of any checkpoint in `folder`.
    pub fn newest_commit_wall(&self, folder: &str) -> Option<EpochMs> {
        DbReader::open(&self.db_path(folder)).ok()?.newest_commit_wall().ok()?
    }

    // ----- current pointer -----

    /// Writes `state/current_experiment.json` atomically.
    pub fn set_current(&self, folder: &str, set_at: EpochMs) -> Result<()> {
        check_folder(folder)?;
        let dir = self.layout.root_state_dir();
        self.io.create_dir_all(&dir)?;
        let path = self.layout.current_pointer();
        let p = CurrentExperimentFile { schema: SCHEMA_VERSION, folder: folder.to_string(), set_at };
        self.io.write_atomic(&path, &to_json_pretty(&path, &p)?)
    }

    /// Deletes the pointer and `fsync`s the directory (end of an experiment).
    pub fn clear_current(&self) -> Result<()> {
        let path = self.layout.current_pointer();
        if path.exists() {
            self.io.remove_file(&path)?;
            self.io.sync(&self.layout.root_state_dir())?;
        }
        Ok(())
    }

    /// The current experiment. If the pointer is missing, unreadable or names
    /// a missing experiment, the newest experiment without `ended` is used and
    /// the pointer rewritten (`recovered`); none left means no current
    /// experiment. See the module docs for the pointer-to-ended case.
    ///
    /// The pointer belongs to the supervisor: only the supervisor calls this.
    /// Reactor processes use [`peek_current_experiment`](Self::peek_current_experiment).
    pub fn current_experiment(&self) -> Result<Option<CurrentExperiment>> {
        self.resolve_current(true)
    }

    /// Like [`current_experiment`](Self::current_experiment) but never writes
    /// or deletes anything (no repair of the pointer): for the reactor
    /// processes, which must not race the supervisor on `state/` and share no
    /// `.tmp` name with it.
    pub fn peek_current_experiment(&self) -> Result<Option<CurrentExperiment>> {
        self.resolve_current(false)
    }

    fn resolve_current(&self, repair: bool) -> Result<Option<CurrentExperiment>> {
        let pointer = read_json::<CurrentExperimentFile>(&self.layout.current_pointer())
            .and_then(|p| check_schema(p.schema, "current_experiment.json").map(|()| p));
        match pointer {
            Ok(p) => match self.read_experiment(&p.folder) {
                Ok(e) if e.ended.is_none() => {
                    return Ok(Some(CurrentExperiment { folder: p.folder, experiment: e, recovered: false }));
                }
                Ok(_) => {
                    if repair {
                        self.clear_current()?;
                    }
                    return Ok(None);
                }
                Err(e) => tracing::warn!("current experiment pointer is unusable ({e}); scanning"),
            },
            Err(StorageError::NotFound(_)) => {}
            Err(e) => tracing::warn!("current experiment pointer is unreadable ({e}); scanning"),
        }
        let newest = self.list_experiments().into_iter().rfind(|e| e.ended.is_none());
        match newest {
            Some(e) => {
                tracing::warn!("current experiment restored by scan: {}", e.folder);
                if repair {
                    self.set_current(&e.folder, self.clock.wall())?;
                }
                Ok(Some(CurrentExperiment { folder: e.folder.clone(), experiment: e, recovered: true }))
            }
            None => Ok(None),
        }
    }
}
