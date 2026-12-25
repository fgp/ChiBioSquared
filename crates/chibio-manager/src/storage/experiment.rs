//! Experiment folders, metadata and the current-experiment pointer
//! (docs/design.md 7.1, 7.12).
//!
//! The metadata (name, creation, members with their scripts and joins,
//! readable names, the "ending" mark, `ended`) lives in the experiment database
//! `experiments/<folder>/experiment.sqlite`; the pointer
//! `state/current_experiment.json` stays a JSON file.
//!
//! Ownership: the manager calls everything that writes (create, members,
//! names, notes, the ending mark, the end, the pointer); it keeps one cached
//! [`ManagerDb`] connection for the experiment it last wrote to. Everybody
//! else only reads.
//!
//! # Decisions
//! * An experiment is built in a temporary folder
//!   (`experiments/<folder>.tmp`: its copy of the library, its database with
//!   the members), synced, and renamed into place
//!   ([`ExperimentStore::create_experiment`]). It does not set the pointer:
//!   the manager does that next ([`ExperimentStore::set_current`]).
//! * Nothing is repaired automatically (design.md 7.12): the pointer is read
//!   as it is ([`ExperimentStore::current_experiment`]); a temporary folder,
//!   an experiment without an end that isn't current, one with the ending
//!   mark and no end, or an ended one still named by the pointer are what
//!   the manager reports as half-created or half-ended, and the user
//!   decides (delete a half-created one, end a half-ended one again).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chibio_api::control::{MemberSpec, RunConfig, ScriptInfo, ScriptRow};
use chibio_api::data::{CurrentExperimentFile, ExperimentFile, SCHEMA_VERSION, experiment_folder_name};
use chibio_api::ids::DeviceId;
use chibio_api::time::ClockTrust;
use chibio_clock::{Clock, EpochMs};

use super::db::{DbError, DbReader, ExperimentMeta, ManagerDb, Member, ScriptFile, db_path};
use super::io::{list_names, read_json, to_json_pretty};
use super::{Io, Layout, Result, StorageError, io_err, sha256_hex};
use chibio_script::library::walk_roots;

/// The suffix of an experiment folder under construction.
pub const TMP_SUFFIX: &str = ".tmp";

/// The current experiment as the pointer names it.
#[derive(Clone, Debug, PartialEq)]
pub struct CurrentExperiment {
    pub folder: String,
    pub experiment: ExperimentFile,
}

/// What [`ExperimentStore::create_experiment`] makes.
#[derive(Clone, Debug, PartialEq)]
pub struct NewExperiment {
    pub name: String,
    /// A trusted time (the caller applies a confirmation first).
    pub created: EpochMs,
    pub created_clock: ClockTrust,
    pub reactor_names: BTreeMap<DeviceId, String>,
    pub default_config: Option<RunConfig>,
    /// The members with the scripts of their first start; the hashes are
    /// added from the copy.
    pub members: Vec<MemberSpec>,
}

impl NewExperiment {
    /// An experiment `name` without members.
    pub fn named(name: &str, created: EpochMs, created_clock: ClockTrust) -> NewExperiment {
        NewExperiment {
            name: name.to_string(),
            created,
            created_clock,
            reactor_names: BTreeMap::new(),
            default_config: None,
            members: Vec::new(),
        }
    }
}

/// One entry of `experiments/` ([`ExperimentStore::list_all`]).
#[derive(Clone, Debug, PartialEq)]
pub enum Listed {
    /// An experiment in place with a readable database.
    Experiment(ExperimentFile),
    /// A temporary folder (an interrupted creation), by its folder name
    /// (with the suffix) and the folder's modification time.
    Temporary { folder: String, modified: EpochMs },
}

#[derive(Clone)]
pub struct ExperimentStore {
    layout: Layout,
    io: Io,
    clock: Arc<dyn Clock>,
    /// The manager's connection to the experiment it last wrote to.
    conn: Arc<Mutex<Option<(String, ManagerDb)>>>,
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
/// type: `devices` are the members in the order added, then any other
/// device with data.
fn experiment_file(r: &DbReader) -> Result<ExperimentFile> {
    let m = r.experiment()?;
    let devs = r.devices()?;
    let mut devices: Vec<DeviceId> = r.members()?.into_iter().map(|m| m.device).collect();
    for d in devs.iter().filter(|d| d.joined_at.is_some()) {
        if !devices.contains(&d.device_id) {
            devices.push(d.device_id.clone());
        }
    }
    Ok(ExperimentFile {
        id: m.id,
        name: m.name,
        folder: m.folder,
        created: m.created,
        created_clock: m.created_clock,
        devices,
        reactor_names: devs.into_iter().filter_map(|d| d.name.map(|n| (d.device_id, n))).collect(),
        ending: m.ending,
        ended: m.ended,
        notes: m.notes,
        default_config: m.default_config,
    })
}

/// A member's scripts with the hashes of the copy (`hashes`: path →
/// SHA-256).
pub fn resolve_member(spec: &MemberSpec, hashes: &BTreeMap<String, String>, added_at: EpochMs) -> Result<Member> {
    let scripts = spec
        .scripts
        .iter()
        .map(|s| {
            let sha256 = hashes.get(&s.path).cloned().ok_or_else(|| {
                StorageError::Invalid(format!(
                    "{}: {} is not a script of the experiment's copy of the library",
                    spec.device, s.path
                ))
            })?;
            Ok(ScriptRow { name: s.name.clone(), path: s.path.clone(), sha256 })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Member { device: spec.device.clone(), scripts, added_at, joined_at: None })
}

/// What the database records of the script file `rel` with content
/// `bytes`, without the declarations (see [`describe_files`]).
fn script_file(rel: &Path, bytes: &[u8]) -> ScriptFile {
    ScriptFile {
        path: rel.to_string_lossy().replace('\\', "/"),
        sha256: sha256_hex(bytes),
        info: Err(String::new()),
    }
}

/// Loads the declarations of `scripts`, files under the library root
/// `root`, with `describe(root, path)`: a file that does not load gets the
/// reason as its `Err`.
fn describe_files(root: &Path, scripts: &mut [ScriptFile], describe: &dyn Fn(&Path, &str) -> ScriptInfo) {
    for s in scripts {
        let mut info = describe(root, &s.path);
        s.info = match info.error.take() {
            Some(e) => Err(e),
            None => Ok(info),
        };
    }
}

/// The script files under the library root `root` (every file
/// [`walk`](chibio_script::library::walk) finds), recorded as an
/// experiment's creation records its copy of the library (table `scripts`:
/// path, SHA-256, declarations loaded with `describe(root, path)`).
/// `chibio-manager --offline describe_scripts`.
pub fn describe_library(root: &Path, describe: &dyn Fn(&Path, &str) -> ScriptInfo) -> Result<Vec<ScriptFile>> {
    let mut out = Vec::new();
    for (full, rel) in chibio_script::library::walk(root) {
        let bytes = std::fs::read(&full).map_err(io_err(&full))?;
        out.push(script_file(&rel, &bytes));
    }
    describe_files(root, &mut out, describe);
    Ok(out)
}

impl ExperimentStore {
    pub fn new(layout: Layout, io: Io, clock: Arc<dyn Clock>) -> Self {
        ExperimentStore { layout, io, clock, conn: Arc::new(Mutex::new(None)) }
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

    /// Deletes an experiment (or a temporary folder) with all its data. The
    /// caller makes sure that it is not the current one.
    pub fn delete_experiment(&self, folder: &str) -> Result<()> {
        check_folder(folder)?;
        let dir = self.layout.experiment_dir(folder);
        if !dir.is_dir() {
            return Err(StorageError::NotFound(dir));
        }
        self.drop_connection(folder);
        // The database first: without it the folder is no experiment, also
        // if the rest is interrupted.
        self.io.remove_file(&self.db_path(folder))?;
        self.io.remove_tree(&dir)
    }

    /// Closes the cached connection if it is to `folder`.
    fn drop_connection(&self, folder: &str) {
        let mut c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if c.as_ref().is_some_and(|(f, _)| f == folder) {
            *c = None;
        }
    }

    /// Runs `f` on the manager's connection to `folder` (opened and checked
    /// on first use).
    fn with_db<T>(&self, folder: &str, f: impl FnOnce(&ManagerDb) -> std::result::Result<T, DbError>) -> Result<T> {
        check_folder(folder)?;
        let mut g = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref().is_none_or(|(f, _)| f != folder) {
            *g = None;
            let db = ManagerDb::open(&self.db_path(folder))?;
            *g = Some((folder.to_string(), db));
        }
        let (_, db) = g.as_ref().expect("opened above");
        Ok(f(db)?)
    }

    // ----- experiments -----

    /// Creates `experiments/<created>_<name>[-n]/` (create, step 1 of
    /// design.md 7.12): in `<folder>.tmp`, a copy of the script library under
    /// the roots `library` (`scripts/`, every script [`walk_roots`] finds,
    /// the earlier root winning, paths kept) and the database with the
    /// experiment row, the copied files' paths, SHA-256 and declarations
    /// (table `scripts`), the members (their scripts with the copy's
    /// hashes) and the readable names; every file and directory synced,
    /// then renamed into place. `describe(root, path)` loads the
    /// declarations of the copied script `path` under `root`. Doesn't set
    /// the pointer.
    ///
    /// A member naming a script that isn't in the copy is refused
    /// (`Invalid`) and the temporary folder removed. An interrupted
    /// creation leaves the temporary folder (half-created), never an
    /// experiment in place with a partial copy.
    pub fn create_experiment(
        &self,
        new: &NewExperiment,
        library: &[impl AsRef<Path>],
        describe: &dyn Fn(&Path, &str) -> ScriptInfo,
    ) -> Result<ExperimentFile> {
        let base = experiment_folder_name(new.created, &new.name);
        let exps = self.layout.experiments_dir();
        self.io.create_dir_all(&exps)?;
        let mut n = 1u32;
        let folder = loop {
            let candidate = if n == 1 { base.clone() } else { format!("{base}-{n}") };
            if self.layout.experiment_dir(&candidate).exists() {
                n += 1;
                continue;
            }
            match self.io.create_dir(&self.layout.experiment_dir(&format!("{candidate}{TMP_SUFFIX}"))) {
                Ok(()) => break candidate,
                Err(StorageError::AlreadyExists(_)) => n += 1,
                Err(e) => return Err(e),
            }
        };
        let tmp_dir = self.layout.experiment_dir(&format!("{folder}{TMP_SUFFIX}"));
        let mut scripts = self.copy_library(library, &tmp_dir)?;
        // Loaded from the copy, once all of it is there: a script may refer
        // to the others.
        describe_files(&chibio_store_read::scripts_dir(&tmp_dir), &mut scripts, describe);
        let hashes: BTreeMap<String, String> = scripts.iter().map(|s| (s.path.clone(), s.sha256.clone())).collect();
        let members =
            match new.members.iter().map(|m| resolve_member(m, &hashes, new.created)).collect::<Result<Vec<_>>>() {
                Ok(m) => m,
                Err(e) => {
                    let _ = self.io.remove_tree(&tmp_dir);
                    return Err(e);
                }
            };
        let meta = ExperimentMeta {
            id: crate::random_experiment_id(),
            folder: folder.clone(),
            name: new.name.clone(),
            created: new.created,
            created_clock: new.created_clock,
            ending: None,
            ended: None,
            notes: String::new(),
            default_config: new.default_config.clone(),
        };
        {
            // No time base: the datalogger writes its first row, at the
            // creation (trusted: the caller checked), when it first opens
            // the experiment (design.md 8.1).
            let db = ManagerDb::create(&db_path(&tmp_dir), &meta, &scripts, &members)?;
            for (d, n) in &new.reactor_names {
                db.set_name(d, Some(n))?;
            }
            // Everything in the database file before the rename.
            db.shutdown_tick()?;
        }
        self.io.sync(&tmp_dir)?;
        self.io.rename(&tmp_dir, &self.layout.experiment_dir(&folder))?;
        self.io.sync(&exps)?;
        self.read_experiment(&folder)
    }

    /// Copies the scripts of the `library` roots into `<dir>/scripts/`,
    /// each file and then each directory (deepest first) synced, and
    /// returns what the database records of them (without the
    /// declarations: loaded by the caller). The whole library (about 70 KB)
    /// rather than the scripts reactors will use: a device added later
    /// picks any of them.
    fn copy_library(&self, library: &[impl AsRef<Path>], dir: &Path) -> Result<Vec<ScriptFile>> {
        let dest = chibio_store_read::scripts_dir(dir);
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
            out.push(script_file(&rel, &bytes));
        }
        // Children before their parents: longer paths first.
        let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
        dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        for d in dirs.iter().chain([&dest]) {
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

    /// The members, in the order added (read-only).
    pub fn members(&self, folder: &str) -> Result<Vec<Member>> {
        check_folder(folder)?;
        Ok(DbReader::open(&self.db_path(folder))?.members()?)
    }

    /// The experiment's copy of the script library as recorded in its
    /// database at the creation (read-only; any process): path → SHA-256.
    pub fn script_hashes(&self, folder: &str) -> Result<BTreeMap<String, String>> {
        check_folder(folder)?;
        let r = DbReader::open(&self.db_path(folder))?;
        Ok(r.experiment_script_hashes()?)
    }

    /// Every entry of `experiments/`, oldest first (by `created`, then
    /// folder; temporary folders by their modification time): experiments
    /// with a readable database, and temporary folders. Other folders are
    /// skipped (logged).
    pub fn list_all(&self) -> Vec<Listed> {
        let mut v: Vec<(EpochMs, String, Listed)> = list_names(&self.layout.experiments_dir())
            .into_iter()
            .filter(|f| self.layout.experiment_dir(f).is_dir())
            .filter_map(|f| {
                if f.ends_with(TMP_SUFFIX) {
                    let modified = std::fs::metadata(self.layout.experiment_dir(&f))
                        .and_then(|m| m.modified())
                        .map(EpochMs::from_system_time)
                        .unwrap_or(EpochMs(0));
                    return Some((modified, f.clone(), Listed::Temporary { folder: f, modified }));
                }
                match self.read_experiment(&f) {
                    Ok(e) => Some((e.created, f, Listed::Experiment(e))),
                    Err(StorageError::NotFound(_)) => {
                        tracing::debug!("experiment folder {f}: no experiment.sqlite, skipped");
                        None
                    }
                    Err(e) => {
                        tracing::warn!("skipping experiment folder {f}: {e}");
                        None
                    }
                }
            })
            .collect();
        v.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        v.into_iter().map(|(_, _, l)| l).collect()
    }

    /// The experiments in place with a readable database, oldest first.
    pub fn list_experiments(&self) -> Vec<ExperimentFile> {
        self.list_all()
            .into_iter()
            .filter_map(|l| match l {
                Listed::Experiment(e) => Some(e),
                Listed::Temporary { .. } => None,
            })
            .collect()
    }

    /// Sets (or with `None` removes) the readable name of a reactor.
    pub fn set_reactor_name(&self, folder: &str, device: &DeviceId, name: Option<&str>) -> Result<ExperimentFile> {
        self.with_db(folder, |db| db.set_name(device, name))?;
        self.read_experiment(folder)
    }

    /// Adds a member (its scripts resolved against the copy's hashes);
    /// `Invalid` for a device that is a member already.
    pub fn add_member(&self, folder: &str, spec: &MemberSpec, at: EpochMs) -> Result<ExperimentFile> {
        let hashes = self.script_hashes(folder)?;
        let m = resolve_member(spec, &hashes, at)?;
        self.with_db(folder, |db| db.add_member(&m))?;
        self.read_experiment(folder)
    }

    /// Replaces the scripts of member `device` (`add_script`: the run
    /// configuration a resume joins with, docs/datasink.md 2).
    pub fn set_member_scripts(&self, folder: &str, device: &DeviceId, scripts: &[ScriptRow]) -> Result<()> {
        self.with_db(folder, |db| db.set_member_scripts(device, scripts))
    }

    /// Records, durably, that member `device` joined (its first start,
    /// confirmed: docs/datasink.md 5.3); an earlier time is kept.
    pub fn set_joined(&self, folder: &str, device: &DeviceId, at: EpochMs) -> Result<()> {
        self.with_db(folder, |db| db.set_joined(device, at))
    }

    /// Replaces the experiment's free-text notes. Works for the current
    /// experiment and for ended ones.
    pub fn set_notes(&self, folder: &str, notes: &str) -> Result<ExperimentFile> {
        self.with_db(folder, |db| db.set_notes(notes))?;
        self.read_experiment(folder)
    }

    /// Writes the "ending" mark (end, step 1; idempotent) durably.
    pub fn set_ending(&self, folder: &str, at: EpochMs) -> Result<ExperimentFile> {
        self.with_db(folder, |db| db.set_ending(at).map(|_| ()))?;
        self.read_experiment(folder)
    }

    /// Writes the end (end, step 4; idempotent: an earlier end time is
    /// kept) durably, then closes the manager's connection, so the
    /// datalogger's truncating checkpoint at `close_experiment` finds no
    /// other connection.
    pub fn end_experiment(&self, folder: &str, ended: EpochMs) -> Result<ExperimentFile> {
        self.with_db(folder, |db| db.end(ended).map(|_| ()))?;
        self.drop_connection(folder);
        self.read_experiment(folder)
    }

    /// Closes the manager's connection.
    pub fn close(&self) {
        *self.conn.lock().unwrap_or_else(|e| e.into_inner()) = None;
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

    /// Deletes the pointer and `fsync`s the directory (end, step 6).
    pub fn clear_current(&self) -> Result<()> {
        let path = self.layout.current_pointer();
        if path.exists() {
            self.io.remove_file(&path)?;
            self.io.sync(&self.layout.root_state_dir())?;
        }
        Ok(())
    }

    /// The folder the pointer names, as it is (no repair, no scan). An
    /// unreadable pointer is an error.
    pub fn current_folder(&self) -> Result<Option<String>> {
        match read_json::<CurrentExperimentFile>(&self.layout.current_pointer()) {
            Ok(p) => {
                check_schema(p.schema, "current_experiment.json")?;
                check_folder(&p.folder)?;
                Ok(Some(p.folder))
            }
            Err(StorageError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The experiment the pointer names, whatever its state (it may carry
    /// the ending mark or have ended: half-ended). `None` without a
    /// pointer.
    pub fn current_experiment(&self) -> Result<Option<CurrentExperiment>> {
        let Some(folder) = self.current_folder()? else { return Ok(None) };
        let experiment = self.read_experiment(&folder)?;
        Ok(Some(CurrentExperiment { folder, experiment }))
    }

    /// The store's wall clock.
    pub fn now(&self) -> EpochMs {
        self.clock.wall()
    }
}
