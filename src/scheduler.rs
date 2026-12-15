//! Cron schedule due-check logic, extracted from the background evaluator in
//! `main.rs` (review fix v5.5.9 P2: pure, unit-testable decision logic).
//!
//! The evaluator loop stays in `main.rs`; this module owns only the *decision*
//! of whether a stored schedule row is due, plus next-run computation, so the
//! subtle window arithmetic is covered by deterministic unit tests.

use chrono::{DateTime, Utc};
use cron::Schedule;
use serde_json::Value;

/// Minimum seconds between two firings of the same schedule. Guards against
/// double-fire when the stored `next_run_at` is stale or the clock jumps.
pub const MIN_FIRE_INTERVAL_SECS: f64 = 55.0;

/// Outcome of evaluating one schedule row against the current time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleDecision {
    /// The schedule is due now: fire it and persist `next` (when computable).
    Fire { next: Option<DateTime<Utc>> },
    /// Not due, but `next_run_at` was never seeded: persist `next` as a hint
    /// so later ticks take the cheap stored path instead of re-parsing.
    Backfill { next: Option<DateTime<Utc>> },
    /// Skip entirely (disabled, unparseable, or not due).
    Skip,
}

/// Evaluate one schedule row and decide whether it should fire now.
///
/// The in-flight guard stays in the caller (it needs the process-wide
/// registry); everything else — enabled flag, expression parsing, cooldown,
/// stored-`next_run_at` vs. computed-window logic — lives here so it is
/// deterministically unit-testable.
pub fn schedule_due(sched: &Value, now_utc: DateTime<Utc>, now_secs: f64) -> ScheduleDecision {
    let enabled = sched["enabled"]
        .as_bool()
        .or_else(|| sched["enabled"].as_i64().map(|n| n != 0))
        .unwrap_or(true);
    if !enabled {
        return ScheduleDecision::Skip;
    }
    let expr = sched["cron_expr"]
        .as_str()
        .or_else(|| sched["cron"].as_str())
        .unwrap_or("")
        .trim();
    if expr.is_empty() {
        return ScheduleDecision::Skip;
    }
    // The `cron` crate expects 6 fields (sec min hour dom mon dow); tolerate
    // the common 5-field form by prepending second 0.
    let fields: Vec<&str> = expr.split_whitespace().collect();
    let full_expr = if fields.len() == 5 {
        format!("0 {expr}")
    } else {
        expr.to_string()
    };
    let Ok(parsed) = full_expr.parse::<Schedule>() else {
        return ScheduleDecision::Skip;
    };
    let last_run = sched["last_run_at"]
        .as_f64()
        .or_else(|| sched["last_run"].as_f64())
        .unwrap_or(0.0);
    let stored_next = sched["next_run_at"].as_f64().filter(|&x| x > 0.0);

    let due = if let Some(nr) = stored_next {
        nr <= now_secs && now_secs - last_run >= MIN_FIRE_INTERVAL_SECS
    } else {
        let window_start =
            chrono::DateTime::from_timestamp(((now_secs - 60.0).max(last_run + 1.0)) as i64, 0)
                .unwrap_or(now_utc);
        parsed
            .after(&window_start)
            .next()
            .map(|next| next <= now_utc && now_secs - last_run >= MIN_FIRE_INTERVAL_SECS)
            .unwrap_or(false)
    };

    if due {
        ScheduleDecision::Fire {
            next: parsed.after(&now_utc).next(),
        }
    } else if stored_next.is_none() {
        // Not due but unseeded: backfill `next_run_at` so later ticks take the
        // cheap stored path instead of re-parsing.
        ScheduleDecision::Backfill {
            next: parsed.after(&now_utc).next(),
        }
    } else {
        ScheduleDecision::Skip
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ts(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, 0).unwrap()
    }

    #[test]
    fn five_field_expr_fires_every_minute() {
        // "* * * * *" — every minute. At HH:MM:30 with last_run 60s ago it is due.
        let now = ts(1_700_000_030);
        let sched = json!({"cron_expr": "* * * * *", "last_run_at": (now.timestamp() - 60) as f64});
        let out = schedule_due(&sched, now, now.timestamp() as f64);
        assert!(
            matches!(out, ScheduleDecision::Fire { .. }),
            "per-minute schedule must be due, got {out:?}"
        );
        // Persisted hint is the following minute boundary (now is :30 past the
        // minute, so the next firing is the :00 one minute later).
        assert_eq!(
            match out {
                ScheduleDecision::Fire { next } => next.map(|d| d.timestamp()),
                _ => None,
            },
            Some(1_700_000_040)
        );
    }

    #[test]
    fn hourly_expr_not_due_seconds_after_fire() {
        // "0 * * * *" — top of every hour. 10 min past the hour, fired 2 minutes
        // ago: not due, and (being seeded below via last_run only) it gets a
        // backfill hint on the first tick.
        let now = ts(1_700_000_720);
        let sched =
            json!({"cron_expr": "0 * * * *", "last_run_at": (now.timestamp() - 120) as f64});
        let out = schedule_due(&sched, now, now.timestamp() as f64);
        assert!(
            !matches!(out, ScheduleDecision::Fire { .. }),
            "hourly schedule must not fire mid-hour, got {out:?}"
        );
    }

    #[test]
    fn stored_next_run_controls_due_state() {
        let now_secs = 1_700_000_000.0;
        let now = ts(now_secs as i64);
        // Stored next in the future: skip, nothing to persist.
        let future = json!({"cron_expr": "* * * * *", "next_run_at": now_secs + 30.0, "last_run_at": now_secs});
        assert_eq!(schedule_due(&future, now, now_secs), ScheduleDecision::Skip);
        // Stored next in the past and cooldown satisfied: fire.
        let past = json!({"cron_expr": "* * * * *", "next_run_at": now_secs - 5.0, "last_run_at": now_secs - 60.0});
        assert!(matches!(
            schedule_due(&past, now, now_secs),
            ScheduleDecision::Fire { .. }
        ));
    }

    #[test]
    fn min_fire_interval_blocks_rapid_refire() {
        // Due by stored next_run, but last_run was only 10s ago: must not refire.
        let now_secs = 1_700_000_000.0;
        let now = ts(now_secs as i64);
        let sched = json!({"cron_expr": "* * * * *", "next_run_at": now_secs - 5.0, "last_run_at": now_secs - 10.0});
        assert_eq!(schedule_due(&sched, now, now_secs), ScheduleDecision::Skip);
    }

    #[test]
    fn unseeded_schedule_gets_backfill_hint() {
        // Yearly expression with no stored next_run_at: not due this tick, but
        // the caller must get a persist hint so the row becomes seeded.
        let now_secs = 1_700_000_000.0;
        let now = ts(now_secs as i64);
        let sched = json!({"cron_expr": "0 0 1 1 *", "last_run_at": now_secs});
        let out = schedule_due(&sched, now, now_secs);
        assert!(
            matches!(out, ScheduleDecision::Backfill { next: Some(_) }),
            "unseeded schedule must return a backfill hint, got {out:?}"
        );
    }

    #[test]
    fn disabled_and_invalid_schedules_are_skipped() {
        let now = ts(1_700_000_000);
        let now_secs = now.timestamp() as f64;
        let disabled =
            json!({"cron_expr": "* * * * *", "enabled": false, "last_run_at": now_secs - 120.0});
        assert_eq!(
            schedule_due(&disabled, now, now_secs),
            ScheduleDecision::Skip
        );
        let bad = json!({"cron_expr": "not a cron", "last_run_at": now_secs - 120.0});
        assert_eq!(schedule_due(&bad, now, now_secs), ScheduleDecision::Skip);
        let empty = json!({"cron_expr": "  ", "last_run_at": now_secs - 120.0});
        assert_eq!(schedule_due(&empty, now, now_secs), ScheduleDecision::Skip);
    }

    #[test]
    fn cron_field_alias_is_accepted() {
        // Older rows use the `cron` / `last_run` keys instead of the new ones.
        let now = ts(1_700_000_030);
        let sched = json!({"cron": "* * * * *", "last_run": (now.timestamp() - 60) as f64});
        assert!(matches!(
            schedule_due(&sched, now, now.timestamp() as f64),
            ScheduleDecision::Fire { .. }
        ));
    }
}
