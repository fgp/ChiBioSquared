//! The experiment's time base (docs/design.md, "Experiment time and the
//! time base"): the `time_base` table, one row per boot of the experiment,
//! and the translation of experiment time into real time.
//!
//! Every stored time is experiment time (`t_exp`, seconds). A row names one
//! instant in three bases: `exp` (experiment time), `boot` (seconds of
//! `CLOCK_BOOTTIME` of that boot) and `real` (epoch ms; `None`: the boot's
//! real time is not known, the row is *floating*). The first row (segment
//! 0) is the experiment's start and always has `real`; a later row is a
//! boot's instant (`boot = 0`) at the highest experiment time stored before
//! it.
//!
//! Translation: the row of `t_exp` is the last one with `exp < t_exp` (the
//! first row for `t_exp` at or before its start): a time equal to a later
//! row's `exp` is the previous boot's last stored time. Within it
//! `real = row.real + (t_exp - row.exp)`; a floating row takes its `real`
//! from the previous row by continuity (`prev.real + (row.exp - prev.exp)`,
//! the reboot assumed instant), recursively.

use chibio_clock::EpochMs;
use rusqlite::{Connection, OptionalExtension, params};

use crate::Result;

/// One `time_base` row.
#[derive(Clone, Debug, PartialEq)]
pub struct TimeBaseRow {
    /// One per boot of the experiment, from 0.
    pub segment: u32,
    /// Experiment time of the row's instant (s).
    pub exp: f64,
    /// `CLOCK_BOOTTIME` of the row's instant (s) in its boot.
    pub boot: f64,
    /// Real time of the row's instant; `None`: floating.
    pub real: Option<EpochMs>,
    /// The kernel's boot ID of the boot (to find the current boot's row).
    pub boot_id: String,
}

impl TimeBaseRow {
    /// The offset that turns this boot's `CLOCK_BOOTTIME` (s) into
    /// experiment time: `exp - boot`.
    pub fn offset(&self) -> f64 {
        self.exp - self.boot
    }
}

/// All rows of an experiment, by segment.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TimeBase {
    pub rows: Vec<TimeBaseRow>,
}

impl TimeBase {
    /// The row of boot `boot_id`, if the experiment has one.
    pub fn of_boot(&self, boot_id: &str) -> Option<&TimeBaseRow> {
        self.rows.iter().find(|r| r.boot_id == boot_id)
    }

    /// The last row (the newest boot).
    pub fn last(&self) -> Option<&TimeBaseRow> {
        self.rows.last()
    }

    /// The index of the row that `t_exp` belongs to.
    fn row_index(&self, t_exp: f64) -> Option<usize> {
        if self.rows.is_empty() {
            return None;
        }
        Some(self.rows.iter().rposition(|r| r.exp < t_exp).unwrap_or(0))
    }

    /// The real time of the instant of row `i`, chained forward from the
    /// last anchored row at or before it.
    fn row_real(&self, i: usize) -> Option<(f64, i64)> {
        let anchor = self.rows[..=i].iter().rev().find(|r| r.real.is_some())?;
        Some((anchor.exp, anchor.real?.0))
    }

    /// Real time of experiment time `t_exp`; `None` without a row (or
    /// without an anchored row at or before it, which a valid table never
    /// has: its first row always has `real`).
    pub fn real_of(&self, t_exp: f64) -> Option<EpochMs> {
        let i = self.row_index(t_exp)?;
        let (exp, real) = self.row_real(i)?;
        Some(EpochMs(real + ((t_exp - exp) * 1000.0).round() as i64))
    }
}

/// The `time_base` table, by segment.
pub fn read_time_base(conn: &Connection) -> Result<TimeBase> {
    let mut st = conn.prepare_cached("SELECT segment, exp, boot, real, boot_id FROM time_base ORDER BY segment")?;
    let rows = st
        .query_map([], |r| {
            Ok(TimeBaseRow {
                segment: r.get::<_, i64>(0)? as u32,
                exp: r.get(1)?,
                boot: r.get(2)?,
                real: r.get::<_, Option<i64>>(3)?.map(EpochMs),
                boot_id: r.get(4)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(TimeBase { rows })
}

/// The highest experiment time stored in the experiment (records and the
/// stored states' checkpoints, of every device), `None` if nothing is.
pub fn max_stored_exp(conn: &Connection) -> Result<Option<f64>> {
    Ok(conn
        .query_row(
            "SELECT max(t) FROM (SELECT max(t_exp) AS t FROM records UNION ALL SELECT max(t_exp) FROM state_commits)",
            [],
            |r| r.get::<_, Option<f64>>(0),
        )
        .optional()?
        .flatten())
}

/// Inserts the row of a new boot. Fails if `boot_id` or `segment` has one.
pub fn insert_time_base(conn: &Connection, row: &TimeBaseRow) -> Result<()> {
    conn.execute(
        "INSERT INTO time_base (segment, exp, boot, real, boot_id) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![row.segment as i64, row.exp, row.boot, row.real.map(|r| r.0), row.boot_id],
    )?;
    Ok(())
}

/// Sets the `real` of a row (the datalogger's anchoring; the last wins).
pub fn anchor_time_base(conn: &Connection, segment: u32, real: EpochMs) -> Result<()> {
    conn.execute("UPDATE time_base SET real = ?2 WHERE segment = ?1", params![segment as i64, real.0])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(segment: u32, exp: f64, boot: f64, real: Option<i64>) -> TimeBaseRow {
        TimeBaseRow { segment, exp, boot, real: real.map(EpochMs), boot_id: format!("b{segment}") }
    }

    #[test]
    fn within_the_first_row() {
        let tb = TimeBase { rows: vec![row(0, 0.0, 100.0, Some(1_000_000))] };
        assert_eq!(tb.real_of(0.0), Some(EpochMs(1_000_000)));
        assert_eq!(tb.real_of(1.5), Some(EpochMs(1_001_500)));
        assert_eq!(tb.rows[0].offset(), -100.0);
        assert_eq!(TimeBase::default().real_of(3.0), None);
    }

    #[test]
    fn an_anchored_later_row_takes_over_after_its_instant() {
        // The first boot ran 0..500 s; the device was off for an hour, the
        // second boot's row is anchored.
        let tb = TimeBase { rows: vec![row(0, 0.0, 10.0, Some(1_000_000)), row(1, 500.0, 0.0, Some(5_100_000))] };
        assert_eq!(tb.real_of(499.0), Some(EpochMs(1_499_000)));
        // The last stored time of the first boot is its row's.
        assert_eq!(tb.real_of(500.0), Some(EpochMs(1_500_000)));
        assert_eq!(tb.real_of(500.5), Some(EpochMs(5_100_500)));
        assert_eq!(tb.rows[1].offset(), 500.0);
    }

    #[test]
    fn floating_rows_chain_forward() {
        let tb = TimeBase {
            rows: vec![
                row(0, 0.0, 10.0, Some(1_000_000)),
                row(1, 500.0, 0.0, None),
                row(2, 800.0, 0.0, None),
                row(3, 900.0, 0.0, Some(9_000_000)),
                row(4, 950.0, 0.0, None),
            ],
        };
        // Floating: as if each reboot was instant.
        assert_eq!(tb.real_of(600.0), Some(EpochMs(1_600_000)));
        assert_eq!(tb.real_of(850.0), Some(EpochMs(1_850_000)));
        // Anchored again.
        assert_eq!(tb.real_of(901.0), Some(EpochMs(9_001_000)));
        // And chained from that anchor.
        assert_eq!(tb.real_of(960.0), Some(EpochMs(9_060_000)));
    }

    #[test]
    fn rows_at_the_same_experiment_time_take_the_last() {
        // A boot that stored nothing: two rows at the same time.
        let tb = TimeBase {
            rows: vec![row(0, 0.0, 0.0, Some(0)), row(1, 100.0, 0.0, Some(500_000)), row(2, 100.0, 0.0, Some(900_000))],
        };
        assert_eq!(tb.real_of(100.0), Some(EpochMs(100_000)));
        assert_eq!(tb.real_of(101.0), Some(EpochMs(901_000)));
    }

    #[test]
    fn the_row_of_a_boot() {
        let tb = TimeBase { rows: vec![row(0, 0.0, 10.0, Some(0)), row(1, 5.0, 0.0, None)] };
        assert_eq!(tb.of_boot("b1").map(|r| r.segment), Some(1));
        assert!(tb.of_boot("b9").is_none());
        assert_eq!(tb.last().map(|r| r.segment), Some(1));
    }
}
