//! Per-table policy stored in `maintainer_logbook.table_policy`: skip, priority
//! and tuning overrides.

use std::collections::HashSet;
use std::sync::Mutex;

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
pub enum PolicyMode {
    /// Ignore the policy table.
    #[default]
    Off,
    /// Log what policy would do without applying it.
    Read,
    Enforce,
}

/// Share of `autovacuum_freeze_max_age` above which `skip` no longer holds back
/// `prevent-wraparound`.
pub const WRAPAROUND_CEILING_PCT: i64 = 90;

#[derive(Debug, Clone, Default)]
pub struct PolicyRow {
    pub id: i64,
    pub schema_name: String,
    pub table_name: String,
    pub is_pattern: bool,
    /// Already false once `--policy-max-skip-days` has run out.
    pub skip: bool,
    /// When the skip ends, if it does.
    pub skip_ends: Option<String>,
    pub skip_modes: Option<Vec<String>>,
    pub priority: Option<i32>,
    pub bloat_threshold_pct: Option<i32>,
    pub vacuum_cost_delay_ms: Option<i32>,
    pub vacuum_cost_limit: Option<i32>,
    pub vacuum_parallel: Option<i32>,
    pub lock_timeout_ms: Option<i32>,
    pub owner_team: Option<String>,
    pub reason: String,
}

impl PolicyRow {
    pub fn skips(&self, mode: &str) -> bool {
        self.skip
            && self
                .skip_modes
                .as_ref()
                .is_none_or(|modes| modes.iter().any(|m| m == mode))
    }

    /// Where a decision came from, for logs and the logbook.
    pub fn source(&self) -> String {
        let mut text = format!("policy: db row #{}", self.id);
        if let Some(ref team) = self.owner_team {
            text.push_str(&format!(" ({team})"));
        }
        if let Some(ref ends) = self.skip_ends {
            text.push_str(&format!(", until {ends}"));
        }
        format!("{text}: {}", self.reason)
    }
}

/// The run's own session settings, which overrides are measured against.
#[derive(Debug, Clone, Copy, Default)]
pub struct Baseline {
    pub cost_delay_ms: f64,
    pub cost_limit: i64,
    pub parallel_workers: i64,
    pub lock_timeout_ms: i64,
}

/// A session setting to change for one table, and the value to restore.
#[derive(Debug, Clone, PartialEq)]
pub struct Setting {
    pub name: &'static str,
    pub value: String,
    pub restore: String,
}

/// The settings a row changes. Without `escalate`, a value more aggressive than
/// the run's own is clamped to it. Parallel workers never exceed the run's.
pub fn session_settings(row: &PolicyRow, base: Baseline, escalate: bool) -> Vec<Setting> {
    let mut settings = Vec::new();
    let mut push = |name, value: String, restore: String| {
        if value != restore {
            settings.push(Setting {
                name,
                value,
                restore,
            });
        }
    };

    if let Some(v) = row.vacuum_cost_delay_ms {
        // Gentler means a longer delay.
        let mut v = f64::from(v.clamp(0, 100));
        if !escalate {
            v = v.max(base.cost_delay_ms);
        }
        push(
            "vacuum_cost_delay",
            v.to_string(),
            base.cost_delay_ms.to_string(),
        );
    }
    if let Some(v) = row.vacuum_cost_limit {
        let mut v = i64::from(v.clamp(1, 10_000));
        if !escalate {
            v = v.min(base.cost_limit);
        }
        push(
            "vacuum_cost_limit",
            v.to_string(),
            base.cost_limit.to_string(),
        );
    }
    if let Some(v) = row.vacuum_parallel {
        let v = i64::from(v.max(0)).min(base.parallel_workers);
        push(
            "max_parallel_maintenance_workers",
            v.to_string(),
            base.parallel_workers.to_string(),
        );
    }
    if let Some(v) = row.lock_timeout_ms {
        // Gentler means giving up sooner. Never 0, which waits forever.
        let mut v = i64::from(v.clamp(1, 60_000));
        if !escalate {
            v = v.min(base.lock_timeout_ms);
        }
        push(
            "lock_timeout",
            v.to_string(),
            base.lock_timeout_ms.to_string(),
        );
    }
    settings
}

/// The bloat threshold for one table. A lower one selects more, so it needs `escalate`.
pub fn bloat_threshold(row: Option<&PolicyRow>, global: f64, escalate: bool) -> f64 {
    match row.and_then(|r| r.bloat_threshold_pct) {
        Some(v) => {
            let v = f64::from(v.clamp(0, 100));
            if escalate { v } else { v.max(global) }
        }
        None => global,
    }
}

/// Overrides applied around each table's statement in enforce mode.
#[derive(Debug)]
pub struct SessionTuning {
    pub rows: Vec<PolicyRow>,
    pub baseline: Baseline,
    pub escalate: bool,
    /// Tables at the wraparound ceiling: nothing may slow their freeze down.
    pub exempt: Mutex<HashSet<(String, String)>>,
}

impl SessionTuning {
    pub fn settings_for(&self, schema: &str, table: &str) -> Vec<Setting> {
        let exempt = self
            .exempt
            .lock()
            .is_ok_and(|e| e.contains(&(schema.to_string(), table.to_string())));
        match resolve(&self.rows, schema, table) {
            Some(row) if !exempt => session_settings(row, self.baseline, self.escalate),
            _ => Vec::new(),
        }
    }
}

/// SQL `LIKE` with `%`, `_` and backslash escapes.
fn like(pattern: &str, value: &str) -> bool {
    let mut chars = pattern.chars();
    match chars.next() {
        None => value.is_empty(),
        Some('%') => {
            let rest = chars.as_str();
            value
                .char_indices()
                .map(|(i, _)| i)
                .chain([value.len()])
                .any(|i| like(rest, &value[i..]))
        }
        Some(c) => {
            let (expected, literal) = match c {
                '\\' => (chars.next().unwrap_or('\\'), true),
                _ => (c, false),
            };
            let mut v = value.chars();
            v.next()
                .is_some_and(|got| got == expected || (!literal && c == '_'))
                && like(chars.as_str(), v.as_str())
        }
    }
}

/// The most specific row for a table: exact name, then a pattern, then `%`.
/// Among equals the newest row wins.
pub fn resolve<'a>(rows: &'a [PolicyRow], schema: &str, table: &str) -> Option<&'a PolicyRow> {
    rows.iter()
        .filter(|r| r.schema_name == schema)
        .filter_map(|r| {
            let rank = if !r.is_pattern {
                (r.table_name == table).then_some(2)
            } else if r.table_name == "%" {
                Some(0)
            } else {
                like(&r.table_name, table).then_some(1)
            };
            rank.map(|rank| ((rank, r.id), r))
        })
        .max_by_key(|(key, _)| *key)
        .map(|(_, r)| r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: i64, table: &str, is_pattern: bool) -> PolicyRow {
        PolicyRow {
            id,
            schema_name: "s".into(),
            table_name: table.into(),
            is_pattern,
            ..Default::default()
        }
    }

    #[test]
    fn most_specific_row_wins() {
        let rows = [
            row(1, "%", true),
            row(2, "outbox%", true),
            row(3, "outbox_a", false),
            row(4, "%", true),
        ];
        let id = |t| resolve(&rows, "s", t).map(|r| r.id);
        assert_eq!(id("outbox_a"), Some(3));
        assert_eq!(id("outbox_b"), Some(2));
        assert_eq!(id("users"), Some(4));
        assert!(resolve(&rows, "other", "users").is_none());
    }

    #[test]
    fn like_matches_wildcards_and_escapes() {
        assert!(like("a_c%", "abcdef"));
        assert!(like("%_log", "audit_log"));
        assert!(like("a\\_c", "a_c"));
        assert!(!like("a\\_c", "abc"));
        assert!(!like("abc", "abcd"));
    }

    #[test]
    fn overrides_are_clamped_unless_escalation_is_allowed() {
        let base = Baseline {
            cost_delay_ms: 10.0,
            cost_limit: 200,
            parallel_workers: 4,
            lock_timeout_ms: 100,
        };
        let values = |r: &PolicyRow, escalate| -> Vec<String> {
            session_settings(r, base, escalate)
                .into_iter()
                .map(|s| format!("{}={}", s.name, s.value))
                .collect()
        };
        let mut aggressive = row(1, "t", false);
        aggressive.vacuum_cost_delay_ms = Some(0);
        aggressive.vacuum_cost_limit = Some(5000);
        aggressive.vacuum_parallel = Some(16);
        aggressive.lock_timeout_ms = Some(5000);
        assert!(values(&aggressive, false).is_empty());
        assert_eq!(
            values(&aggressive, true),
            [
                "vacuum_cost_delay=0",
                "vacuum_cost_limit=5000",
                "lock_timeout=5000"
            ]
        );

        let mut gentle = row(2, "t", false);
        gentle.vacuum_cost_delay_ms = Some(20);
        gentle.vacuum_cost_limit = Some(100);
        gentle.vacuum_parallel = Some(0);
        gentle.lock_timeout_ms = Some(0);
        assert_eq!(
            values(&gentle, false),
            [
                "vacuum_cost_delay=20",
                "vacuum_cost_limit=100",
                "max_parallel_maintenance_workers=0",
                "lock_timeout=1"
            ]
        );
    }

    #[test]
    fn lower_bloat_threshold_needs_escalation() {
        let mut r = row(1, "t", false);
        r.bloat_threshold_pct = Some(30);
        assert_eq!(bloat_threshold(Some(&r), 80.0, false), 80.0);
        assert_eq!(bloat_threshold(Some(&r), 80.0, true), 30.0);
        r.bloat_threshold_pct = Some(95);
        assert_eq!(bloat_threshold(Some(&r), 80.0, false), 95.0);
        assert_eq!(bloat_threshold(None, 80.0, true), 80.0);
    }

    #[test]
    fn skip_modes_limit_the_skip() {
        let mut r = row(1, "t", false);
        assert!(!r.skips("needs-vacuum"));
        r.skip = true;
        assert!(r.skips("needs-vacuum"));
        r.skip_modes = Some(vec!["prevent-bloat".into()]);
        assert!(!r.skips("needs-vacuum"));
        assert!(r.skips("prevent-bloat"));
    }
}
