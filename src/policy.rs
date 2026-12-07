//! Per-table policy stored in `maintainer_logbook.table_policy` (skip and priority).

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
