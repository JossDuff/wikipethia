//! How a run reports itself.
//!
//! The rules, which the rest of the CLI is expected to hold to:
//!
//! 1. **stdout is results, stderr is narration.** A summary line goes to
//!    stdout; per-item progress, warnings, and heartbeats go to stderr. So
//!    `wikipethia update > log` keeps the shape of the run and leaves the chatter
//!    on the terminal, and `wikipethia mcp`'s protocol-only-stdout discipline has
//!    an analogue here.
//! 2. **Nothing is printed for a no-op.** A routine run once emitted one
//!    "already on disk" line per topic — thousands of them, none of them
//!    information. Unchanged items are counted and reported as a count.
//! 3. **One row per source, one summary per run.** Rows are column-aligned
//!    from the manifest's widest source id, so stdout stays a readable table
//!    even while stderr detail interleaves between the rows.

use std::time::Duration;

use wikipethia_fetch::SyncStats;

/// Which of the two pipeline commands is running. They share all three
/// stages; what differs is what the operator is owed up front.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Run {
    /// Clone day. Says what it is about to cost before it starts costing it.
    Build,
    /// Scheduled or routine. Assumes the reader knows the shape already.
    Update,
}

impl Run {
    pub fn verb(self) -> &'static str {
        match self {
            Run::Build => "build",
            Run::Update => "update",
        }
    }
}

/// `679.4 MB`, `1.2 GB`, `512 B`. Decimal units — the number a release
/// page or `ls -l` roughly agrees with, not `du`'s binary ones.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = n as f64;
    let mut unit = 0;
    // 999.95, not 1000: anything at or above it FORMATS as "1000.0", so it
    // must roll to the next unit before rounding, not after.
    while value >= 999.95 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// `3m12s`, `0m48s`, `1h07m`. Long enough runs stop caring about seconds.
pub fn hms(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs >= 3600 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

/// `2026-12-01 16:56 UTC` for a unix timestamp. UTC, like the release tags:
/// local time needs a timezone database, and a calendar dependency for one
/// line of `status` is not worth it.
pub fn utc_minute(unix_secs: u64) -> String {
    let (year, month, day) = crate::publish::civil_from_unix(unix_secs);
    let of_day = unix_secs % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        of_day / 3600,
        (of_day % 3600) / 60
    )
}

/// `2 hours ago`, `7 days ago`. The age is what a UTC timestamp makes the
/// reader work out, so it is said beside it.
pub fn ago(elapsed_secs: u64) -> String {
    let (n, unit) = match elapsed_secs {
        0..60 => return "just now".into(),
        60..3600 => (elapsed_secs / 60, "minute"),
        3600..86_400 => (elapsed_secs / 3600, "hour"),
        _ => (elapsed_secs / 86_400, "day"),
    };
    format!("{n} {unit}{} ago", plural(n as usize))
}

/// An aligned two-column table of per-source rows, sized once from the
/// manifest so every stage's rows line up with every other stage's.
pub struct Table {
    width: usize,
}

impl Table {
    pub fn new<'a>(source_ids: impl IntoIterator<Item = &'a str>) -> Self {
        Table {
            width: source_ids.into_iter().map(str::len).max().unwrap_or(0),
        }
    }

    /// `  ethresearch      4 pages walked, 3 updated`
    pub fn row(&self, source_id: &str, detail: &str) {
        println!("  {:<width$}  {detail}", source_id, width = self.width);
    }

    /// [`Table::row`] with the elapsed time right of the detail.
    pub fn timed_row(&self, source_id: &str, detail: &str, elapsed: Duration) {
        // The detail column is padded so the times align too, but never
        // truncated — a long detail pushes its own time right rather than
        // losing what it had to say.
        println!(
            "  {:<width$}  {:<44}  {}",
            source_id,
            detail,
            hms(elapsed),
            width = self.width
        );
    }
}

/// `[2/3] index` — the stage banner shared by `build` and `update`.
pub fn stage(n: usize, of: usize, name: &str) {
    println!("[{n}/{of}] {name}");
}

/// What a sync did, in a phrase.
///
/// The counts are ordered by how much the reader cares: how far the walk
/// reached, then what changed, then what didn't. "up to date" replaces the
/// changed counts entirely when there are none — the whole point of the row
/// in that case is that there is nothing to read.
pub fn describe_sync(stats: &SyncStats) -> String {
    let mut parts: Vec<String> = Vec::new();
    if stats.pages > 0 {
        parts.push(format!(
            "{} page{} walked",
            stats.pages,
            plural(stats.pages)
        ));
    }
    if stats.fetched > 0 {
        parts.push(format!("{} new", stats.fetched));
    }
    if stats.updated > 0 {
        parts.push(format!("{} updated", stats.updated));
    }
    if stats.pruned > 0 {
        parts.push(format!("{} pruned", stats.pruned));
    }
    if !stats.changed() && stats.pruned == 0 {
        parts.push("up to date".into());
    } else if stats.skipped > 0 {
        parts.push(format!("{} unchanged", stats.skipped));
    }
    if parts.is_empty() {
        parts.push("nothing to do".into());
    }
    parts.join(", ")
}

pub fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_picks_sensible_units() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(999), "999 B");
        assert_eq!(bytes(1_000), "1.0 KB");
        assert_eq!(bytes(679_400_000), "679.4 MB");
        assert_eq!(bytes(1_234_000_000), "1.2 GB");
    }

    #[test]
    fn bytes_rolls_over_at_the_rounding_boundary_not_after_it() {
        // 999_949 rounds to 999.9, still KB; 999_950 would format as
        // "1000.0 KB" unless the unit rolls first.
        assert_eq!(bytes(999_949), "999.9 KB");
        assert_eq!(bytes(999_950), "1.0 MB");
        assert_eq!(bytes(999_950_000), "1.0 GB");
    }

    fn stats(fetched: usize, updated: usize, skipped: usize, pages: usize) -> SyncStats {
        SyncStats {
            fetched,
            updated,
            skipped,
            pages,
            ..SyncStats::default()
        }
    }

    #[test]
    fn a_quiet_walk_says_so_without_reciting_counts() {
        // The case that used to be 3,053 lines of "already on disk".
        assert_eq!(
            describe_sync(&stats(0, 0, 118, 3)),
            "3 pages walked, up to date"
        );
    }

    #[test]
    fn a_productive_walk_leads_with_what_changed() {
        assert_eq!(
            describe_sync(&stats(1, 3, 118, 4)),
            "4 pages walked, 1 new, 3 updated, 118 unchanged"
        );
    }

    #[test]
    fn a_skipped_source_reports_nothing_rather_than_zeroes() {
        // A repo short-circuited on an unchanged head SHA never looks at a
        // file, so it has no counts at all to report.
        assert_eq!(describe_sync(&SyncStats::default()), "up to date");
    }

    #[test]
    fn pruning_alone_still_counts_as_a_change() {
        let stats = SyncStats {
            pruned: 2,
            skipped: 900,
            ..SyncStats::default()
        };
        assert_eq!(describe_sync(&stats), "2 pruned, 900 unchanged");
    }

    #[test]
    fn one_page_is_singular() {
        assert_eq!(describe_sync(&stats(0, 0, 4, 1)), "1 page walked, up to date");
    }

    #[test]
    fn timestamps_print_as_utc_to_the_minute() {
        assert_eq!(utc_minute(0), "1970-01-01 00:00 UTC");
        // Midnight, and the last minute of the same day.
        assert_eq!(utc_minute(1_787_616_000), "2026-08-25 00:00 UTC");
        assert_eq!(utc_minute(1_787_616_000 + 86_399), "2026-08-25 23:59 UTC");
        assert_eq!(utc_minute(1_709_164_800 + 16 * 3600 + 56 * 60), "2024-02-29 16:56 UTC");
    }

    #[test]
    fn ages_use_the_largest_whole_unit() {
        assert_eq!(ago(0), "just now");
        assert_eq!(ago(59), "just now");
        assert_eq!(ago(60), "1 minute ago");
        assert_eq!(ago(3599), "59 minutes ago");
        assert_eq!(ago(3600), "1 hour ago");
        assert_eq!(ago(2 * 3600 + 1800), "2 hours ago");
        assert_eq!(ago(86_400), "1 day ago");
        assert_eq!(ago(7 * 86_400 + 5), "7 days ago");
    }

    #[test]
    fn durations_switch_to_hours_when_they_earn_it() {
        assert_eq!(hms(Duration::from_secs(48)), "0m48s");
        assert_eq!(hms(Duration::from_secs(192)), "3m12s");
        assert_eq!(hms(Duration::from_secs(4020)), "1h07m");
    }
}
