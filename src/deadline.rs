//! Run deadline (`--max-runtime-minutes`, `--stop-at`). No new table is started
//! once it passes. In soft mode the running statement finishes; in hard mode it
//! is stopped through the shutdown watcher.

use crate::logging::{LogContext, LogLevel, Logger};
use crate::shutdown;
use jiff::{SignedDuration, Timestamp, Zoned};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

pub const MAX_RUNTIME_MINUTES: u64 = 1440;

static REACHED: AtomicBool = AtomicBool::new(false);
static TABLES_LEFT: AtomicUsize = AtomicUsize::new(0);

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum DeadlineMode {
    #[default]
    Soft,
    Hard,
}

/// Whether the deadline (not a signal) is what is stopping the run.
pub fn interrupted() -> bool {
    shutdown::stop_reason() == Some(shutdown::StopReason::Deadline)
}

/// The binding deadline and the flag that set it.
#[derive(Debug, Clone)]
pub struct Deadline {
    pub at: Zoned,
    pub flag: &'static str,
}

/// `HH:MM` means the next occurrence in `now`'s time zone; otherwise the value
/// must be an RFC 3339 timestamp in the future.
fn parse_stop_at(value: &str, now: &Zoned) -> Result<Zoned, String> {
    let invalid = || format!("--stop-at '{value}' is not HH:MM or an RFC 3339 timestamp");

    if value.len() == 5 && value.as_bytes()[2] == b':' {
        let hour: i8 = value[..2].parse().map_err(|_| invalid())?;
        let minute: i8 = value[3..].parse().map_err(|_| invalid())?;
        let time = jiff::civil::Time::new(hour, minute, 0, 0).map_err(|_| invalid())?;
        let today = now.date().to_datetime(time);
        let at = today
            .to_zoned(now.time_zone().clone())
            .map_err(|_| invalid())?;
        if at.timestamp() > now.timestamp() {
            return Ok(at);
        }
        return now
            .date()
            .tomorrow()
            .and_then(|d| d.to_datetime(time).to_zoned(now.time_zone().clone()))
            .map_err(|_| invalid());
    }

    let at: Timestamp = value.parse().map_err(|_| invalid())?;
    if at <= now.timestamp() {
        return Err(format!("--stop-at '{value}' is in the past"));
    }
    Ok(at.to_zoned(now.time_zone().clone()))
}

/// Combine both flags; the earlier deadline wins.
pub fn resolve(
    max_runtime_minutes: Option<u64>,
    stop_at: Option<&str>,
    now: &Zoned,
) -> Result<Option<Deadline>, String> {
    let budget = match max_runtime_minutes {
        None => None,
        Some(minutes) if (1..=MAX_RUNTIME_MINUTES).contains(&minutes) => Some(Deadline {
            at: now
                .checked_add(SignedDuration::from_mins(minutes as i64))
                .map_err(|e| e.to_string())?,
            flag: "--max-runtime-minutes",
        }),
        Some(minutes) => {
            return Err(format!(
                "--max-runtime-minutes ({minutes}) must be between 1 and {MAX_RUNTIME_MINUTES}"
            ));
        }
    };
    let stop = stop_at
        .map(|v| parse_stop_at(v, now))
        .transpose()?
        .map(|at| Deadline {
            at,
            flag: "--stop-at",
        });

    Ok(match (budget, stop) {
        (Some(a), Some(b)) => Some(if b.at.timestamp() < a.at.timestamp() {
            b
        } else {
            a
        }),
        (a, b) => a.or(b),
    })
}

/// Has the deadline passed?
pub fn passed(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|d| Instant::now() >= d)
}

/// Completes at the deadline; never completes without one.
pub async fn wait(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d.into()).await,
        None => std::future::pending().await,
    }
}

/// Record that work was left undone because of the deadline.
pub fn reach(logger: &Logger, tables_left: usize) {
    TABLES_LEFT.fetch_add(tables_left, Ordering::SeqCst);
    shutdown::mark_deadline();
    if !REACHED.swap(true, Ordering::SeqCst) {
        logger.log_with_context(
            LogLevel::Warning,
            "Deadline reached — no more tables will be started.",
            LogContext {
                status: Some("deadline_reached"),
                ..Default::default()
            },
        );
    }
}

/// Whether the run stopped with work left.
pub fn reached() -> bool {
    REACHED.load(Ordering::SeqCst)
}

/// Tables left in lists that had already been discovered.
pub fn tables_left() -> usize {
    TABLES_LEFT.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> Zoned {
        "2026-12-07T22:00:00+00:00[UTC]".parse().unwrap()
    }

    fn at(max: Option<u64>, stop: Option<&str>) -> String {
        let d = resolve(max, stop, &now()).unwrap().unwrap();
        format!("{} {}", d.at.timestamp(), d.flag)
    }

    #[test]
    fn hh_mm_is_the_next_occurrence() {
        assert_eq!(at(None, Some("23:30")), "2026-12-07T23:30:00Z --stop-at");
        assert_eq!(at(None, Some("05:30")), "2026-12-08T05:30:00Z --stop-at");
        assert_eq!(at(None, Some("22:00")), "2026-12-08T22:00:00Z --stop-at");
    }

    #[test]
    fn earlier_deadline_wins() {
        assert_eq!(
            at(Some(30), Some("23:00")),
            "2026-12-07T22:30:00Z --max-runtime-minutes"
        );
        assert_eq!(
            at(Some(120), Some("2026-12-07T23:00:00Z")),
            "2026-12-07T23:00:00Z --stop-at"
        );
    }

    #[test]
    fn invalid_values_are_rejected() {
        for stop in ["24:00", "5:30", "ab:cd", "2026-12-07T21:00:00Z", "soon"] {
            assert!(resolve(None, Some(stop), &now()).is_err(), "{stop}");
        }
        assert!(resolve(Some(0), None, &now()).is_err());
        assert!(resolve(Some(1441), None, &now()).is_err());
        assert!(resolve(None, None, &now()).unwrap().is_none());
    }
}
