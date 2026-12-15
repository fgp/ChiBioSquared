//! Script text for readers: the experiment's copy of the script library
//! (`<experiment>/scripts/`) as queries that show or export scripts hand it
//! out (the export archive, a script view).
//!
//! The copy never changes after the experiment was created, and its hashes
//! are in the database. Only a join or a resume refuses a file that differs
//! (the copy might be truncated, and a run must not start from it); a
//! reader never fails because of it (user, 2026-12-15): it hands out what
//! is there, with one warning comment line on top, and for a missing file a
//! placeholder that says so. `problem` tells the caller to log a warning.

use std::path::Path;

use crate::{Result, experiment_scripts, scripts_dir};

/// A script file as a reader hands it out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptText {
    /// Path under `<experiment>/scripts/`.
    pub path: String,
    /// The file's text, with a warning line on top if it is not what was
    /// copied, or a placeholder comment if it is missing.
    pub text: String,
    /// What is wrong with the file, if anything (for a log line).
    pub problem: Option<String>,
}

/// The warning line put on top of a script whose SHA-256 differs from the
/// recorded one.
pub fn hash_mismatch_header(actual: &str, expected: &str) -> String {
    format!(
        "// WARNING: SHA-256 of this file ({actual}) differs from the one recorded when the experiment was created ({expected}).\n"
    )
}

/// The script `path` of the copy under `scripts_dir`, checked against
/// `sha256` (see the module docs). A path that leaves the folder is
/// treated as missing.
pub fn script_text(scripts_dir: &Path, path: &str, sha256: &str) -> ScriptText {
    let rel = Path::new(path);
    let inside = !path.is_empty()
        && !rel.is_absolute()
        && rel.components().all(|c| matches!(c, std::path::Component::Normal(_)));
    let read = if inside {
        std::fs::read(scripts_dir.join(rel)).map_err(|e| e.to_string())
    } else {
        Err("the path leaves the scripts folder".into())
    };
    match read {
        Ok(bytes) => {
            let actual = crate::sha256_hex(&bytes);
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if actual == sha256 {
                ScriptText { path: path.into(), text, problem: None }
            } else {
                ScriptText {
                    path: path.into(),
                    text: hash_mismatch_header(&actual, sha256) + &text,
                    problem: Some(format!("SHA-256 {actual} differs from the recorded {sha256}")),
                }
            }
        }
        Err(e) => ScriptText {
            path: path.into(),
            text: format!(
                "// MISSING: {path} was copied when the experiment was created (SHA-256 {sha256}), but it cannot be read now: {e}\n"
            ),
            problem: Some(format!("missing ({e})")),
        },
    }
}

/// Every script of the experiment at `experiment_dir` for an export: the
/// files the database recorded at the creation, checked as
/// [`script_text`] does, and any other file in its `scripts/` folder (with a
/// warning line: it was not part of the copy). By path.
pub fn experiment_script_texts(experiment_dir: &Path, conn: &rusqlite::Connection) -> Result<Vec<ScriptText>> {
    let dir = scripts_dir(experiment_dir);
    let recorded = experiment_scripts(conn)?;
    let mut out: Vec<ScriptText> = recorded.iter().map(|s| script_text(&dir, &s.path, &s.sha256)).collect();
    let mut found = Vec::new();
    walk(&dir, "", &mut found);
    for path in found {
        if recorded.iter().any(|s| s.path == path) {
            continue;
        }
        let text = String::from_utf8_lossy(&std::fs::read(dir.join(&path)).unwrap_or_default()).into_owned();
        out.push(ScriptText {
            text: "// WARNING: this file was not part of the copy made when the experiment was created.\n".to_string()
                + &text,
            problem: Some("not part of the copy made at the creation".into()),
            path,
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// The files below `dir` as `/`-separated relative paths.
fn walk(dir: &Path, prefix: &str, out: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        match e.file_type() {
            Ok(t) if t.is_dir() => walk(&e.path(), &rel, out),
            Ok(t) if t.is_file() => out.push(rel),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reader_gets_the_text_with_a_warning_or_a_placeholder() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("std")).unwrap();
        std::fs::write(d.path().join("std/a.rhai"), "// a\n").unwrap();
        let sha = crate::sha256_hex(b"// a\n");
        let ok = script_text(d.path(), "std/a.rhai", &sha);
        assert_eq!((ok.text.as_str(), ok.problem), ("// a\n", None));

        let other = crate::sha256_hex(b"// other\n");
        let bad = script_text(d.path(), "std/a.rhai", &other);
        assert_eq!(bad.text, hash_mismatch_header(&sha, &other) + "// a\n");
        assert!(bad.text.starts_with("// WARNING: SHA-256 of this file ("));
        assert!(bad.problem.is_some());

        let gone = script_text(d.path(), "std/gone.rhai", &sha);
        assert!(gone.text.starts_with("// MISSING: std/gone.rhai was copied"), "{}", gone.text);
        assert_eq!(gone.text.lines().count(), 1);
        assert!(script_text(d.path(), "../x.rhai", &sha).text.starts_with("// MISSING"));
    }
}
