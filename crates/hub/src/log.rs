//! `hub.log`: what the hub did and when, for finding faults. Never conversation text, tokens or account details.
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// The last log is kept beside the new one when it has grown to this.
const FULL: u64 = 1 << 20;

pub struct Log(Option<File>);

impl Log {
    /// The hub works on without a log if it can't be opened.
    pub fn open(folder: &Path) -> Self {
        let path = folder.join("hub.log");
        if path.metadata().is_ok_and(|m| m.len() > FULL) {
            let _ = std::fs::rename(&path, folder.join("hub.old.log"));
        }
        Log(OpenOptions::new().create(true).append(true).open(path).ok())
    }

    pub fn note(&mut self, what: &str) {
        if let Some(f) = &mut self.0 {
            let now = SystemTime::now().duration_since(UNIX_EPOCH);
            let now = utc(now.map_or(0, |d| d.as_secs()));
            let _ = writeln!(f, "{now} {what}");
        }
    }
}

/// Seconds since 1970 as `2026-12-30 17:05:09Z`.
fn utc(seconds: u64) -> String {
    let (mut day, s) = (seconds / 86_400, seconds % 86_400);
    let leap = |y: u64| y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
    let mut year = 1970;
    while day >= 365 + u64::from(leap(year)) {
        day -= 365 + u64::from(leap(year));
        year += 1;
    }
    let mut month = 1;
    for days in [
        31,
        28 + u64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
    ] {
        if day < days {
            break;
        }
        day -= days;
        month += 1;
    }
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    format!("{year}-{month:02}-{:02} {h:02}:{m:02}:{s:02}Z", day + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        for (seconds, text) in [
            (0, "1970-01-01 00:00:00Z"),
            (951_782_400, "2000-02-29 00:00:00Z"),
            (1_798_649_999, "2026-12-30 16:59:59Z"),
            (1_830_297_600, "2028-01-01 00:00:00Z"),
        ] {
            assert_eq!(utc(seconds), text);
        }
    }
}
