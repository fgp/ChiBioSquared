//! The stored checkpoint as the readers see it.

use chibio_clock::EpochMs;

use super::tests::{DEV_A, ckpt_after, dev, new_db, sample};
use super::*;

#[test]
fn readers_read_checkpoints() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, _s) = new_db(tmp.path());
    let mut a = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    assert_eq!(DbReader::open(&p).unwrap().checkpoint(&dev(DEV_A)).unwrap(), None);
    assert_eq!(DbReader::open(&p).unwrap().newest_commit_wall().unwrap(), None);
    a.commit(&Commit { records: &[sample(1, &[])], checkpoint: Some(&ckpt_after(1, 5_000, 1)), ..Commit::at(EpochMs(77)) })
        .unwrap();
    let r = DbReader::open(&p).unwrap();
    let c = r.checkpoint(&dev(DEV_A)).unwrap().unwrap();
    assert_eq!((c.last_record_seq, c.written_at, c.data), (1, EpochMs(77), ckpt_after(1, 5_000, 1)));
    assert_eq!(r.newest_commit_wall().unwrap(), Some(EpochMs(5_000)));
    // A blob that does not decode is skipped by the clock scan, reported by the reader.
    a.connection().execute("UPDATE checkpoints SET data = x'ff'", []).unwrap();
    let r = DbReader::open(&p).unwrap();
    assert_eq!(r.newest_commit_wall().unwrap(), None);
    assert!(matches!(r.checkpoint(&dev(DEV_A)), Err(DbError::BadCheckpoint(_))));
}
