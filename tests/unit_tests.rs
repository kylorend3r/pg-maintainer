//! Unit tests for types, credential parsing, and SQL query constants.
//! These tests run without a PostgreSQL connection.

use pg_maintainer::config::{
    GENTLE_VACUUM_COST_DELAY_MS, GENTLE_VACUUM_COST_LIMIT, MAX_VACUUM_COST_DELAY_MS,
    MAX_VACUUM_COST_LIMIT, MIN_VACUUM_COST_LIMIT,
};
use pg_maintainer::credentials::get_password_from_pgpass;
use pg_maintainer::dsn::{self, ParsedDsn};
use pg_maintainer::logging::rotated_log_path;
use pg_maintainer::queries;
use pg_maintainer::types::{
    BloatTableInfo, ExplicitTable, FreezeTableInfo, HorizonObservation, LagObservation, LogFormat,
    LogRotation, Mode, OperationSummary, OrderBy, ReplicaLagGate, SslMode, StandbyLag, TableInfo,
    ThrottleSettings, XminHorizonBlocker,
};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::str::FromStr;
use tempfile::Builder;

// ── SslMode ────────────────────────────────────────────────────────────────────

#[test]
fn test_sslmode_from_str_all_variants() {
    assert_eq!("disable".parse::<SslMode>().unwrap(), SslMode::Disable);
    assert_eq!("require".parse::<SslMode>().unwrap(), SslMode::Require);
    assert_eq!("verify-ca".parse::<SslMode>().unwrap(), SslMode::VerifyCa);
    assert_eq!(
        "verify-full".parse::<SslMode>().unwrap(),
        SslMode::VerifyFull
    );
}

#[test]
fn test_sslmode_from_str_case_insensitive() {
    assert_eq!("DISABLE".parse::<SslMode>().unwrap(), SslMode::Disable);
    assert_eq!("REQUIRE".parse::<SslMode>().unwrap(), SslMode::Require);
    assert_eq!("Verify-CA".parse::<SslMode>().unwrap(), SslMode::VerifyCa);
    assert_eq!(
        "VERIFY-FULL".parse::<SslMode>().unwrap(),
        SslMode::VerifyFull
    );
}

#[test]
fn test_sslmode_from_str_invalid() {
    assert!("bogus".parse::<SslMode>().is_err());
    assert!("".parse::<SslMode>().is_err());
    assert!("tls".parse::<SslMode>().is_err());
}

#[test]
fn test_sslmode_display() {
    assert_eq!(SslMode::Disable.to_string(), "disable");
    assert_eq!(SslMode::Require.to_string(), "require");
    assert_eq!(SslMode::VerifyCa.to_string(), "verify-ca");
    assert_eq!(SslMode::VerifyFull.to_string(), "verify-full");
}

#[test]
fn test_sslmode_default_is_disable() {
    assert_eq!(SslMode::default(), SslMode::Disable);
}

// ── LogFormat ──────────────────────────────────────────────────────────────────

#[test]
fn test_log_format_from_str() {
    assert_eq!("text".parse::<LogFormat>().unwrap(), LogFormat::Text);
    assert_eq!("json".parse::<LogFormat>().unwrap(), LogFormat::Json);
}

#[test]
fn test_log_format_from_str_case_insensitive() {
    assert_eq!("TEXT".parse::<LogFormat>().unwrap(), LogFormat::Text);
    assert_eq!("JSON".parse::<LogFormat>().unwrap(), LogFormat::Json);
    assert_eq!("Text".parse::<LogFormat>().unwrap(), LogFormat::Text);
    assert_eq!("Json".parse::<LogFormat>().unwrap(), LogFormat::Json);
}

#[test]
fn test_log_format_from_str_invalid() {
    assert!("xml".parse::<LogFormat>().is_err());
    assert!("".parse::<LogFormat>().is_err());
    assert!("csv".parse::<LogFormat>().is_err());
}

#[test]
fn test_log_format_display() {
    assert_eq!(LogFormat::Text.to_string(), "text");
    assert_eq!(LogFormat::Json.to_string(), "json");
}

#[test]
fn test_log_format_default_is_text() {
    assert_eq!(LogFormat::default(), LogFormat::Text);
}

// ── LogRotation ────────────────────────────────────────────────────────────────

#[test]
fn test_log_rotation_from_str() {
    assert_eq!("none".parse::<LogRotation>().unwrap(), LogRotation::None);
    assert_eq!("daily".parse::<LogRotation>().unwrap(), LogRotation::Daily);
}

#[test]
fn test_log_rotation_from_str_case_insensitive() {
    assert_eq!("NONE".parse::<LogRotation>().unwrap(), LogRotation::None);
    assert_eq!("Daily".parse::<LogRotation>().unwrap(), LogRotation::Daily);
}

#[test]
fn test_log_rotation_from_str_invalid() {
    assert!("weekly".parse::<LogRotation>().is_err());
    assert!("".parse::<LogRotation>().is_err());
    assert!("hourly".parse::<LogRotation>().is_err());
}

#[test]
fn test_log_rotation_display() {
    assert_eq!(LogRotation::None.to_string(), "none");
    assert_eq!(LogRotation::Daily.to_string(), "daily");
}

#[test]
fn test_log_rotation_default_is_none() {
    assert_eq!(LogRotation::default(), LogRotation::None);
}

// ── rotated_log_path ───────────────────────────────────────────────────────────

#[test]
fn test_rotated_log_path_none_passthrough() {
    let date = jiff::civil::date(2026, 9, 13);
    assert_eq!(
        rotated_log_path("maintainer.log", LogRotation::None, date),
        "maintainer.log"
    );
    assert_eq!(
        rotated_log_path("/var/log/pg/custom.log", LogRotation::None, date),
        "/var/log/pg/custom.log"
    );
}

#[test]
fn test_rotated_log_path_daily_filename_with_extension() {
    let date = jiff::civil::date(2026, 9, 13);
    assert_eq!(
        rotated_log_path("maintainer.log", LogRotation::Daily, date),
        "maintainer-2026-09-13.log"
    );
}

#[test]
fn test_rotated_log_path_daily_filename_without_extension() {
    let date = jiff::civil::date(2026, 9, 13);
    assert_eq!(
        rotated_log_path("maintainer", LogRotation::Daily, date),
        "maintainer-2026-09-13"
    );
}

#[test]
fn test_rotated_log_path_daily_absolute_path_with_directory() {
    let date = jiff::civil::date(2026, 9, 13);
    assert_eq!(
        rotated_log_path("/var/log/pg/custom.log", LogRotation::Daily, date),
        "/var/log/pg/custom-2026-09-13.log"
    );
}

#[test]
fn test_rotated_log_path_daily_absolute_path_without_extension() {
    let date = jiff::civil::date(2026, 9, 13);
    assert_eq!(
        rotated_log_path("/var/log/pg/custom", LogRotation::Daily, date),
        "/var/log/pg/custom-2026-09-13"
    );
}

#[test]
fn test_rotated_log_path_daily_relative_directory() {
    let date = jiff::civil::date(2026, 9, 13);
    assert_eq!(
        rotated_log_path("logs/app.log", LogRotation::Daily, date),
        "logs/app-2026-09-13.log"
    );
}

// ── FreezeTableInfo ────────────────────────────────────────────────────────────

#[test]
fn test_pct_toward_wraparound_normal() {
    let info = FreezeTableInfo {
        schema_name: "public".into(),
        table_name: "orders".into(),
        xid_age: 100_000_000,
        freeze_max_age: 200_000_000,
        size_bytes: 0,
        last_maintained: None,
    };
    assert!((info.pct_toward_wraparound() - 50.0).abs() < 0.001);
}

#[test]
fn test_pct_toward_wraparound_at_threshold() {
    let info = FreezeTableInfo {
        schema_name: "public".into(),
        table_name: "t".into(),
        xid_age: 200_000_000,
        freeze_max_age: 200_000_000,
        size_bytes: 0,
        last_maintained: None,
    };
    assert!((info.pct_toward_wraparound() - 100.0).abs() < 0.001);
}

#[test]
fn test_pct_toward_wraparound_exceeds_threshold() {
    let info = FreezeTableInfo {
        schema_name: "public".into(),
        table_name: "t".into(),
        xid_age: 300_000_000,
        freeze_max_age: 200_000_000,
        size_bytes: 0,
        last_maintained: None,
    };
    assert!(info.pct_toward_wraparound() > 100.0);
}

#[test]
fn test_pct_toward_wraparound_zero_max_age() {
    let info = FreezeTableInfo {
        schema_name: "public".into(),
        table_name: "t".into(),
        xid_age: 1,
        freeze_max_age: 0,
        size_bytes: 0,
        last_maintained: None,
    };
    // Division by zero guard: returns 100.0
    assert!((info.pct_toward_wraparound() - 100.0).abs() < 0.001);
}

// ── TableInfo ──────────────────────────────────────────────────────────────────

#[test]
fn test_table_info_construction() {
    let t = TableInfo {
        schema_name: "public".into(),
        table_name: "users".into(),
        n_live_tup: 50_000,
        n_dead_tup: 200,
        size_bytes: 1_048_576,
        last_maintained: None,
    };
    assert_eq!(t.schema_name, "public");
    assert_eq!(t.table_name, "users");
    assert_eq!(t.n_live_tup, 50_000);
    assert_eq!(t.n_dead_tup, 200);
    assert_eq!(t.size_bytes, 1_048_576);
    assert_eq!(t.last_maintained, None);
}

// ── OperationSummary ───────────────────────────────────────────────────────────

#[test]
fn test_operation_summary_default_is_zero() {
    let s = OperationSummary::default();
    assert_eq!(s.total, 0);
    assert_eq!(s.succeeded, 0);
    assert_eq!(s.failed, 0);
    assert_eq!(s.skipped, 0);
}

// ── SQL query constants ────────────────────────────────────────────────────────

#[test]
fn test_find_never_vacuumed_uses_any_cast() {
    assert!(
        queries::FIND_NEVER_VACUUMED.contains("= ANY($1::text[])"),
        "FIND_NEVER_VACUUMED must use explicit ::text[] cast"
    );
}

#[test]
fn test_find_never_vacuumed_table_uses_any_cast() {
    assert!(
        queries::FIND_NEVER_VACUUMED_TABLE.contains("= ANY($1::text[])"),
        "FIND_NEVER_VACUUMED_TABLE must use explicit ::text[] cast"
    );
    assert!(
        queries::FIND_NEVER_VACUUMED_TABLE.contains("$2"),
        "FIND_NEVER_VACUUMED_TABLE must bind table name as $2"
    );
}

#[test]
fn test_find_never_analyzed_uses_any_cast() {
    assert!(
        queries::FIND_NEVER_ANALYZED.contains("= ANY($1::text[])"),
        "FIND_NEVER_ANALYZED must use explicit ::text[] cast"
    );
}

#[test]
fn test_find_never_analyzed_table_uses_any_cast() {
    assert!(
        queries::FIND_NEVER_ANALYZED_TABLE.contains("= ANY($1::text[])"),
        "FIND_NEVER_ANALYZED_TABLE must use explicit ::text[] cast"
    );
    assert!(
        queries::FIND_NEVER_ANALYZED_TABLE.contains("$2"),
        "FIND_NEVER_ANALYZED_TABLE must bind table name as $2"
    );
}

#[test]
fn test_find_wraparound_candidates_uses_any_cast() {
    assert!(
        queries::FIND_WRAPAROUND_CANDIDATES.contains("= ANY($1::text[])"),
        "FIND_WRAPAROUND_CANDIDATES must use explicit ::text[] cast"
    );
}

#[test]
fn test_find_wraparound_candidates_table_uses_any_cast() {
    assert!(
        queries::FIND_WRAPAROUND_CANDIDATES_TABLE.contains("= ANY($1::text[])"),
        "FIND_WRAPAROUND_CANDIDATES_TABLE must use explicit ::text[] cast"
    );
    assert!(
        queries::FIND_WRAPAROUND_CANDIDATES_TABLE.contains("$3"),
        "FIND_WRAPAROUND_CANDIDATES_TABLE must bind table name as $3"
    );
}

#[test]
fn test_partition_excluding_queries_all_filter_relkind_p() {
    let queries_to_check = [
        ("FIND_NEVER_VACUUMED", queries::FIND_NEVER_VACUUMED),
        (
            "FIND_NEVER_VACUUMED_TABLE",
            queries::FIND_NEVER_VACUUMED_TABLE,
        ),
        ("FIND_NEVER_ANALYZED", queries::FIND_NEVER_ANALYZED),
        (
            "FIND_NEVER_ANALYZED_TABLE",
            queries::FIND_NEVER_ANALYZED_TABLE,
        ),
        ("FIND_BLOAT_CANDIDATES", queries::FIND_BLOAT_CANDIDATES),
        (
            "FIND_BLOAT_CANDIDATES_TABLE",
            queries::FIND_BLOAT_CANDIDATES_TABLE,
        ),
        ("FIND_NEEDS_VACUUM", queries::FIND_NEEDS_VACUUM),
        ("FIND_NEEDS_VACUUM_TABLE", queries::FIND_NEEDS_VACUUM_TABLE),
    ];
    for (name, sql) in &queries_to_check {
        assert!(
            sql.contains("relkind != 'p'"),
            "{name} must exclude partitioned parent tables (relkind != 'p')"
        );
    }
}

// ── Mode ───────────────────────────────────────────────────────────────────────

#[test]
fn test_mode_from_str_all_variants() {
    assert_eq!(
        "never-vacuumed".parse::<Mode>().unwrap(),
        Mode::NeverVacuumed
    );
    assert_eq!(
        "never-analyzed".parse::<Mode>().unwrap(),
        Mode::NeverAnalyzed
    );
    assert_eq!(
        "prevent-wraparound".parse::<Mode>().unwrap(),
        Mode::PreventWraparound
    );
    assert_eq!("prevent-bloat".parse::<Mode>().unwrap(), Mode::PreventBloat);
    assert_eq!("needs-vacuum".parse::<Mode>().unwrap(), Mode::NeedsVacuum);
    assert_eq!(
        "vacuum-overdue".parse::<Mode>().unwrap(),
        Mode::VacuumOverdue
    );
    assert_eq!(
        "analyze-overdue".parse::<Mode>().unwrap(),
        Mode::AnalyzeOverdue
    );
}

#[test]
fn test_mode_from_str_case_insensitive() {
    assert_eq!(
        "NEVER-VACUUMED".parse::<Mode>().unwrap(),
        Mode::NeverVacuumed
    );
    assert_eq!(
        "Never-Analyzed".parse::<Mode>().unwrap(),
        Mode::NeverAnalyzed
    );
    assert_eq!(
        "PREVENT-WRAPAROUND".parse::<Mode>().unwrap(),
        Mode::PreventWraparound
    );
    assert_eq!("Prevent-Bloat".parse::<Mode>().unwrap(), Mode::PreventBloat);
}

#[test]
fn test_mode_from_str_invalid() {
    assert!("invalid".parse::<Mode>().is_err());
    assert!("".parse::<Mode>().is_err());
    assert!("vac".parse::<Mode>().is_err());
    assert!("vacuum".parse::<Mode>().is_err()); // old names no longer accepted
    assert!("wraparound".parse::<Mode>().is_err());
    assert!("bloated".parse::<Mode>().is_err());
    assert!("stale-stats".parse::<Mode>().is_err());
}

#[test]
fn test_mode_display() {
    assert_eq!(Mode::NeverVacuumed.to_string(), "never-vacuumed");
    assert_eq!(Mode::NeverAnalyzed.to_string(), "never-analyzed");
    assert_eq!(Mode::PreventWraparound.to_string(), "prevent-wraparound");
    assert_eq!(Mode::PreventBloat.to_string(), "prevent-bloat");
    assert_eq!(Mode::NeedsVacuum.to_string(), "needs-vacuum");
    assert_eq!(Mode::VacuumOverdue.to_string(), "vacuum-overdue");
    assert_eq!(Mode::AnalyzeOverdue.to_string(), "analyze-overdue");
}

// ── OrderBy ────────────────────────────────────────────────────────────────────

#[test]
fn test_order_by_from_str_all_variants() {
    assert_eq!("size".parse::<OrderBy>().unwrap(), OrderBy::Size);
    assert_eq!(
        "last-maintained".parse::<OrderBy>().unwrap(),
        OrderBy::LastMaintained
    );
}

#[test]
fn test_order_by_from_str_case_insensitive() {
    assert_eq!("SIZE".parse::<OrderBy>().unwrap(), OrderBy::Size);
    assert_eq!(
        "Last-Maintained".parse::<OrderBy>().unwrap(),
        OrderBy::LastMaintained
    );
}

#[test]
fn test_order_by_from_str_invalid() {
    assert!("invalid".parse::<OrderBy>().is_err());
    assert!("".parse::<OrderBy>().is_err());
    assert!("bloat".parse::<OrderBy>().is_err());
}

#[test]
fn test_order_by_display() {
    assert_eq!(OrderBy::Size.to_string(), "size");
    assert_eq!(OrderBy::LastMaintained.to_string(), "last-maintained");
}

// ── BloatTableInfo ────────────────────────────────────────────────────────────

#[test]
fn test_bloat_table_info_pct_bloat_full_bloat() {
    let info = BloatTableInfo {
        schema_name: "public".to_string(),
        table_name: "test".to_string(),
        n_live_tup: 100,
        n_dead_tup: 400, // 80% bloat
        size_bytes: 0,
        last_maintained: None,
    };
    assert_eq!(info.pct_bloat(), 80.0);
}

#[test]
fn test_bloat_table_info_pct_bloat_zero() {
    let info = BloatTableInfo {
        schema_name: "public".to_string(),
        table_name: "test".to_string(),
        n_live_tup: 100,
        n_dead_tup: 0,
        size_bytes: 0,
        last_maintained: None,
    };
    assert_eq!(info.pct_bloat(), 0.0);
}

#[test]
fn test_bloat_table_info_pct_bloat_100() {
    let info = BloatTableInfo {
        schema_name: "public".to_string(),
        table_name: "test".to_string(),
        n_live_tup: 0,
        n_dead_tup: 100,
        size_bytes: 0,
        last_maintained: None,
    };
    assert_eq!(info.pct_bloat(), 100.0);
}

#[test]
fn test_bloat_table_info_pct_bloat_empty_table() {
    let info = BloatTableInfo {
        schema_name: "public".to_string(),
        table_name: "test".to_string(),
        n_live_tup: 0,
        n_dead_tup: 0, // Empty table
        size_bytes: 0,
        last_maintained: None,
    };
    assert_eq!(info.pct_bloat(), 0.0);
}

#[test]
fn test_wraparound_query_includes_toast_tables() {
    assert!(
        queries::FIND_WRAPAROUND_CANDIDATES.contains("'t'"),
        "wraparound query must include TOAST tables (relkind 't')"
    );
}

#[test]
fn test_wraparound_query_includes_materialized_views() {
    assert!(
        queries::FIND_WRAPAROUND_CANDIDATES.contains("'m'"),
        "wraparound query must include materialized views (relkind 'm')"
    );
}

#[test]
fn test_wraparound_query_excludes_system_schemas() {
    assert!(
        queries::FIND_WRAPAROUND_CANDIDATES.contains("'pg_catalog'"),
        "wraparound query must exclude pg_catalog"
    );
    assert!(
        queries::FIND_WRAPAROUND_CANDIDATES.contains("'information_schema'"),
        "wraparound query must exclude information_schema"
    );
}

// ── --order-by query variants ─────────────────────────────────────────────────

#[test]
fn test_order_by_size_variants_order_by_size_bytes_desc() {
    let queries_to_check = [
        queries::FIND_NEVER_VACUUMED_BY_SIZE,
        queries::FIND_NEVER_ANALYZED_BY_SIZE,
        queries::FIND_WRAPAROUND_CANDIDATES_BY_SIZE,
        queries::FIND_BLOAT_CANDIDATES_BY_SIZE,
        queries::FIND_NEEDS_VACUUM_BY_SIZE,
    ];
    for q in queries_to_check {
        assert!(
            q.contains("ORDER BY size_bytes DESC"),
            "BY_SIZE variant must order by size_bytes DESC: {q}"
        );
        assert!(
            q.contains("AS size_bytes"),
            "BY_SIZE variant must select size_bytes: {q}"
        );
        assert!(
            q.contains("AS last_maintained"),
            "BY_SIZE variant must also select last_maintained: {q}"
        );
    }
}

#[test]
fn test_order_by_last_maintained_variants_order_by_nulls_first() {
    let queries_to_check = [
        queries::FIND_NEVER_VACUUMED_BY_LAST_MAINTAINED,
        queries::FIND_NEVER_ANALYZED_BY_LAST_MAINTAINED,
        queries::FIND_WRAPAROUND_CANDIDATES_BY_LAST_MAINTAINED,
        queries::FIND_BLOAT_CANDIDATES_BY_LAST_MAINTAINED,
        queries::FIND_NEEDS_VACUUM_BY_LAST_MAINTAINED,
    ];
    for q in queries_to_check {
        assert!(
            q.contains("ORDER BY last_maintained ASC NULLS FIRST"),
            "BY_LAST_MAINTAINED variant must order by last_maintained ASC NULLS FIRST: {q}"
        );
        assert!(
            q.contains("AS size_bytes"),
            "BY_LAST_MAINTAINED variant must also select size_bytes: {q}"
        );
    }
}

#[test]
fn test_default_severity_queries_also_return_size_and_last_maintained() {
    // The default (no --order-by) consts keep their severity ordering, but must
    // still return size_bytes/last_maintained so the shared row-mapping code in
    // operations.rs works unchanged regardless of which --order-by was requested.
    let queries_to_check = [
        queries::FIND_NEVER_VACUUMED,
        queries::FIND_NEVER_ANALYZED,
        queries::FIND_WRAPAROUND_CANDIDATES,
        queries::FIND_BLOAT_CANDIDATES,
        queries::FIND_NEEDS_VACUUM,
        queries::FIND_NEVER_VACUUMED_TABLE,
        queries::FIND_NEVER_ANALYZED_TABLE,
        queries::FIND_WRAPAROUND_CANDIDATES_TABLE,
        queries::FIND_BLOAT_CANDIDATES_TABLE,
        queries::FIND_NEEDS_VACUUM_TABLE,
    ];
    for q in queries_to_check {
        assert!(q.contains("AS size_bytes"), "must select size_bytes: {q}");
        assert!(
            q.contains("AS last_maintained"),
            "must select last_maintained: {q}"
        );
    }
}

#[test]
fn test_wraparound_last_maintained_uses_pg_stat_all_tables() {
    // Wraparound candidates include TOAST tables, which live outside
    // pg_stat_user_tables's schema filter — must use pg_stat_all_tables instead.
    for q in [
        queries::FIND_WRAPAROUND_CANDIDATES,
        queries::FIND_WRAPAROUND_CANDIDATES_BY_SIZE,
        queries::FIND_WRAPAROUND_CANDIDATES_BY_LAST_MAINTAINED,
        queries::FIND_WRAPAROUND_CANDIDATES_TABLE,
    ] {
        assert!(
            q.contains("pg_stat_all_tables"),
            "wraparound queries must join pg_stat_all_tables for last_maintained: {q}"
        );
    }
}

// ── ThrottleSettings ──────────────────────────────────────────────────────────

#[test]
fn test_throttle_unset_by_default() {
    let t = ThrottleSettings::resolve(None, None, false);
    assert_eq!(t.cost_delay_ms, None);
    assert_eq!(t.cost_limit, None);
    assert!(!t.is_enabled());
    assert!(!t.is_active());
}

#[test]
fn test_throttle_gentle_fills_both_values() {
    let t = ThrottleSettings::resolve(None, None, true);
    assert_eq!(t.cost_delay_ms, Some(GENTLE_VACUUM_COST_DELAY_MS));
    assert_eq!(t.cost_limit, Some(GENTLE_VACUUM_COST_LIMIT));
    assert!(t.is_enabled());
    assert!(t.is_active());
}

#[test]
fn test_throttle_explicit_delay_wins_over_gentle() {
    let t = ThrottleSettings::resolve(Some(25.0), None, true);
    assert_eq!(t.cost_delay_ms, Some(25.0));
    // the limit still comes from the preset
    assert_eq!(t.cost_limit, Some(GENTLE_VACUUM_COST_LIMIT));
}

#[test]
fn test_throttle_explicit_limit_wins_over_gentle() {
    let t = ThrottleSettings::resolve(None, Some(400), true);
    assert_eq!(t.cost_delay_ms, Some(GENTLE_VACUUM_COST_DELAY_MS));
    assert_eq!(t.cost_limit, Some(400));
}

#[test]
fn test_throttle_both_explicit_ignore_gentle() {
    let t = ThrottleSettings::resolve(Some(5.0), Some(1000), true);
    assert_eq!(t.cost_delay_ms, Some(5.0));
    assert_eq!(t.cost_limit, Some(1000));
}

#[test]
fn test_throttle_explicit_without_gentle() {
    let t = ThrottleSettings::resolve(Some(20.0), Some(300), false);
    assert_eq!(t.cost_delay_ms, Some(20.0));
    assert_eq!(t.cost_limit, Some(300));
}

#[test]
fn test_throttle_limit_alone_is_enabled_but_not_active() {
    // A cost limit without a delay changes nothing about the I/O rate,
    // but the SET is still issued.
    let t = ThrottleSettings::resolve(None, Some(500), false);
    assert!(t.is_enabled());
    assert!(!t.is_active());
}

#[test]
fn test_throttle_zero_delay_is_explicit_disable() {
    // 0 is a valid, meaningful value: it overrides a server-configured delay.
    let t = ThrottleSettings::resolve(Some(0.0), None, false);
    assert!(t.validate().is_ok());
    assert!(t.is_enabled(), "an explicit 0 must still issue the SET");
    assert!(!t.is_active(), "a 0 delay does not throttle anything");
}

#[test]
fn test_throttle_validate_delay_boundaries() {
    assert!(
        ThrottleSettings::resolve(Some(0.0), None, false)
            .validate()
            .is_ok()
    );
    assert!(
        ThrottleSettings::resolve(Some(MAX_VACUUM_COST_DELAY_MS), None, false)
            .validate()
            .is_ok()
    );
    assert!(
        ThrottleSettings::resolve(Some(-1.0), None, false)
            .validate()
            .is_err()
    );
    assert!(
        ThrottleSettings::resolve(Some(MAX_VACUUM_COST_DELAY_MS + 0.1), None, false)
            .validate()
            .is_err()
    );
}

#[test]
fn test_throttle_validate_limit_boundaries() {
    assert!(
        ThrottleSettings::resolve(None, Some(MIN_VACUUM_COST_LIMIT), false)
            .validate()
            .is_ok()
    );
    assert!(
        ThrottleSettings::resolve(None, Some(MAX_VACUUM_COST_LIMIT), false)
            .validate()
            .is_ok()
    );
    // PostgreSQL's vacuum_cost_limit floor is 1, not 0
    assert!(
        ThrottleSettings::resolve(None, Some(0), false)
            .validate()
            .is_err()
    );
    assert!(
        ThrottleSettings::resolve(None, Some(MAX_VACUUM_COST_LIMIT + 1), false)
            .validate()
            .is_err()
    );
    assert!(
        ThrottleSettings::resolve(None, Some(-5), false)
            .validate()
            .is_err()
    );
}

#[test]
fn test_throttle_validate_error_names_the_flag() {
    let delay_err = ThrottleSettings::resolve(Some(500.0), None, false)
        .validate()
        .unwrap_err();
    assert!(delay_err.contains("--vacuum-cost-delay-ms"), "{delay_err}");

    let limit_err = ThrottleSettings::resolve(None, Some(99_999), false)
        .validate()
        .unwrap_err();
    assert!(limit_err.contains("--vacuum-cost-limit"), "{limit_err}");
}

#[test]
fn test_throttle_gentle_preset_is_within_postgres_ranges() {
    assert!(
        ThrottleSettings::resolve(None, None, true)
            .validate()
            .is_ok()
    );
}

// ── Pgpass credential lookup ───────────────────────────────────────────────────
//
// env::set_var / remove_var are unsafe in Rust 2024 (mutating global env state in
// a multi-threaded context is unsound). A process-wide mutex serializes all pgpass
// tests so they cannot race on the PGPASSFILE environment variable.

static PGPASS_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn with_pgpass_file<F: FnOnce() -> R, R>(path: &std::path::Path, f: F) -> R {
    let _guard = PGPASS_MUTEX.lock().unwrap();
    // Safety: PGPASS_MUTEX ensures exclusive access to PGPASSFILE in this process.
    unsafe { std::env::set_var("PGPASSFILE", path.to_str().unwrap()) };
    let result = f();
    unsafe { std::env::remove_var("PGPASSFILE") };
    result
}

#[test]
fn test_pgpass_no_file_returns_none() {
    let nonexistent = std::path::Path::new("/nonexistent/.pgpass");
    let result = with_pgpass_file(nonexistent, || {
        get_password_from_pgpass("localhost", 5432, "mydb", "myuser")
    });
    assert!(result.unwrap().is_none());
}

#[test]
fn test_pgpass_exact_match() {
    let mut f = Builder::new().suffix(".pgpass").tempfile().unwrap();
    writeln!(f.as_file_mut(), "myhost:5432:mydb:myuser:s3cr3t").unwrap();
    std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o600)).unwrap();

    let password = with_pgpass_file(f.path(), || {
        get_password_from_pgpass("myhost", 5432, "mydb", "myuser").unwrap()
    });
    assert_eq!(password, Some("s3cr3t".to_string()));
}

#[test]
fn test_pgpass_wildcard_host_matches() {
    let mut f = Builder::new().suffix(".pgpass").tempfile().unwrap();
    writeln!(f.as_file_mut(), "*:5432:mydb:myuser:wildpass").unwrap();
    std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o600)).unwrap();

    let password = with_pgpass_file(f.path(), || {
        get_password_from_pgpass("anyhost", 5432, "mydb", "myuser").unwrap()
    });
    assert_eq!(password, Some("wildpass".to_string()));
}

#[test]
fn test_pgpass_wildcard_all_fields() {
    let mut f = Builder::new().suffix(".pgpass").tempfile().unwrap();
    writeln!(f.as_file_mut(), "*:*:*:*:globalpass").unwrap();
    std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o600)).unwrap();

    let password = with_pgpass_file(f.path(), || {
        get_password_from_pgpass("host", 9999, "db", "user").unwrap()
    });
    assert_eq!(password, Some("globalpass".to_string()));
}

#[test]
fn test_pgpass_no_matching_entry() {
    let mut f = Builder::new().suffix(".pgpass").tempfile().unwrap();
    writeln!(f.as_file_mut(), "otherhost:5432:otherdb:otheruser:pass").unwrap();
    std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o600)).unwrap();

    let password = with_pgpass_file(f.path(), || {
        get_password_from_pgpass("myhost", 5432, "mydb", "myuser").unwrap()
    });
    assert!(password.is_none());
}

#[test]
fn test_pgpass_comments_and_blank_lines_ignored() {
    let mut f = Builder::new().suffix(".pgpass").tempfile().unwrap();
    writeln!(
        f.as_file_mut(),
        "# this is a comment\n\nmyhost:5432:mydb:myuser:commentpass"
    )
    .unwrap();
    std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o600)).unwrap();

    let password = with_pgpass_file(f.path(), || {
        get_password_from_pgpass("myhost", 5432, "mydb", "myuser").unwrap()
    });
    assert_eq!(password, Some("commentpass".to_string()));
}

#[test]
fn test_pgpass_wrong_permissions_returns_none() {
    let mut f = Builder::new().suffix(".pgpass").tempfile().unwrap();
    writeln!(f.as_file_mut(), "myhost:5432:mydb:myuser:s3cr3t").unwrap();
    std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o644)).unwrap();

    let password = with_pgpass_file(f.path(), || {
        get_password_from_pgpass("myhost", 5432, "mydb", "myuser").unwrap()
    });
    // Wrong permissions → ignored, returns None
    assert!(password.is_none());
}

#[test]
fn test_pgpass_first_match_wins() {
    let mut f = Builder::new().suffix(".pgpass").tempfile().unwrap();
    writeln!(
        f.as_file_mut(),
        "myhost:5432:mydb:myuser:first\nmyhost:5432:mydb:myuser:second"
    )
    .unwrap();
    std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o600)).unwrap();

    let password = with_pgpass_file(f.path(), || {
        get_password_from_pgpass("myhost", 5432, "mydb", "myuser").unwrap()
    });
    assert_eq!(password, Some("first".to_string()));
}

#[test]
fn test_pgpass_escaped_colon_in_password() {
    let mut f = Builder::new().suffix(".pgpass").tempfile().unwrap();
    // Password contains a colon escaped with backslash
    writeln!(f.as_file_mut(), r"myhost:5432:mydb:myuser:pass\:word").unwrap();
    std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o600)).unwrap();

    let password = with_pgpass_file(f.path(), || {
        get_password_from_pgpass("myhost", 5432, "mydb", "myuser").unwrap()
    });
    assert_eq!(password, Some("pass:word".to_string()));
}

// ── DSN parsing ───────────────────────────────────────────────────────────────

fn parse_ok(s: &str) -> ParsedDsn {
    dsn::parse(s).unwrap_or_else(|e| panic!("expected {s:?} to parse, got: {e}"))
}

#[test]
fn test_dsn_full_uri_all_fields() {
    let d = parse_ok("postgres://alice:s3cr3t@db.host:5433/mydb");
    assert_eq!(d.host.as_deref(), Some("db.host"));
    assert_eq!(d.port, Some(5433));
    assert_eq!(d.database.as_deref(), Some("mydb"));
    assert_eq!(d.username.as_deref(), Some("alice"));
    assert_eq!(d.password.as_deref(), Some("s3cr3t"));
}

#[test]
fn test_dsn_postgresql_scheme_also_accepted() {
    let d = parse_ok("postgresql://alice@db.host/mydb");
    assert_eq!(d.host.as_deref(), Some("db.host"));
    assert_eq!(d.database.as_deref(), Some("mydb"));
    assert_eq!(d.password, None);
}

#[test]
fn test_dsn_keyword_string_all_fields() {
    let d = parse_ok("host=db.host port=5433 dbname=mydb user=alice password=s3cr3t");
    assert_eq!(d.host.as_deref(), Some("db.host"));
    assert_eq!(d.port, Some(5433));
    assert_eq!(d.database.as_deref(), Some("mydb"));
    assert_eq!(d.username.as_deref(), Some("alice"));
    assert_eq!(d.password.as_deref(), Some("s3cr3t"));
}

#[test]
fn test_dsn_partial_uri_leaves_rest_unset() {
    // Only a host: everything else must stay None so other sources can fill in.
    let d = parse_ok("postgres://db.host");
    assert_eq!(d.host.as_deref(), Some("db.host"));
    assert_eq!(d.database, None);
    assert_eq!(d.username, None);
    assert_eq!(d.password, None);
    assert_eq!(d.sslmode, None);
}

// ── Port presence ─────────────────────────────────────────────────────────────

#[test]
fn test_dsn_uri_without_port_reports_none() {
    // The URI parser substitutes 5432; we must not mistake that for an explicit
    // port, or a DSN would silently override PG_PORT.
    assert_eq!(parse_ok("postgres://db.host/mydb").port, None);
}

#[test]
fn test_dsn_uri_with_explicit_default_port_reports_it() {
    assert_eq!(parse_ok("postgres://db.host:5432/mydb").port, Some(5432));
}

#[test]
fn test_dsn_keyword_without_port_reports_none() {
    assert_eq!(parse_ok("host=db.host dbname=mydb").port, None);
}

#[test]
fn test_dsn_port_with_userinfo_containing_no_port() {
    assert_eq!(parse_ok("postgres://alice:pw@db.host/mydb").port, None);
    assert_eq!(
        parse_ok("postgres://alice:pw@db.host:6000/mydb").port,
        Some(6000)
    );
}

#[test]
fn test_dsn_ipv6_host_port_detection() {
    let with_port = parse_ok("postgres://u@[::1]:5433/mydb");
    assert_eq!(with_port.host.as_deref(), Some("::1"));
    assert_eq!(with_port.port, Some(5433));

    let without = parse_ok("postgres://u@[::1]/mydb");
    assert_eq!(without.host.as_deref(), Some("::1"));
    assert_eq!(without.port, None, "IPv6 colons must not read as a port");
}

// ── Passwords ─────────────────────────────────────────────────────────────────

#[test]
fn test_dsn_percent_encoded_password() {
    let d = parse_ok("postgres://alice:p%40ss%2Fword@db.host/mydb");
    assert_eq!(d.password.as_deref(), Some("p@ss/word"));
    assert_eq!(d.host.as_deref(), Some("db.host"));
}

#[test]
fn test_dsn_keyword_quoted_password_with_space() {
    let d = parse_ok("host=h dbname=d password='pass word'");
    assert_eq!(d.password.as_deref(), Some("pass word"));
}

#[test]
fn test_dsn_keyword_escaped_quote_in_password() {
    let d = parse_ok(r"host=h password='pa\'ss'");
    assert_eq!(d.password.as_deref(), Some("pa'ss"));
}

#[test]
fn test_dsn_keyword_escaped_backslash_in_password() {
    let d = parse_ok(r"host=h password='pa\\ss'");
    assert_eq!(d.password.as_deref(), Some(r"pa\ss"));
}

// ── SSL parameters ────────────────────────────────────────────────────────────

#[test]
fn test_dsn_sslmode_all_supported_values() {
    for (text, expected) in [
        ("disable", SslMode::Disable),
        ("require", SslMode::Require),
        ("verify-ca", SslMode::VerifyCa),
        ("verify-full", SslMode::VerifyFull),
    ] {
        let d = parse_ok(&format!("postgres://h/db?sslmode={text}"));
        assert_eq!(d.sslmode, Some(expected), "sslmode={text}");
    }
}

#[test]
fn test_dsn_sslmode_verify_full_would_break_tokio_postgres_alone() {
    // The whole reason SSL params are extracted before tokio-postgres sees them.
    assert!(
        tokio_postgres::Config::from_str("postgres://h/db?sslmode=verify-full").is_err(),
        "if tokio-postgres ever accepts this, the pre-processing can be simplified"
    );
    assert_eq!(
        parse_ok("postgres://h/db?sslmode=verify-full").sslmode,
        Some(SslMode::VerifyFull)
    );
}

#[test]
fn test_dsn_sslmode_in_keyword_form() {
    let d = parse_ok("host=h dbname=d sslmode=verify-ca");
    assert_eq!(d.sslmode, Some(SslMode::VerifyCa));
    assert_eq!(d.host.as_deref(), Some("h"));
}

#[test]
fn test_dsn_sslmode_prefer_and_allow_rejected_by_name() {
    for mode in ["prefer", "allow"] {
        let err = dsn::parse(&format!("postgres://h/db?sslmode={mode}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains(mode), "{err}");
        assert!(
            err.contains("verify-full"),
            "must name what is supported: {err}"
        );
    }
}

#[test]
fn test_dsn_sslmode_unknown_rejected() {
    assert!(dsn::parse("postgres://h/db?sslmode=banana").is_err());
}

#[test]
fn test_dsn_certificate_paths_extracted() {
    let d = parse_ok(
        "postgres://h/db?sslmode=verify-full&sslrootcert=/etc/ca.pem\
         &sslcert=/etc/client.pem&sslkey=/etc/client.key",
    );
    assert_eq!(d.sslmode, Some(SslMode::VerifyFull));
    assert_eq!(d.ssl_ca_cert.as_deref(), Some("/etc/ca.pem"));
    assert_eq!(d.ssl_client_cert.as_deref(), Some("/etc/client.pem"));
    assert_eq!(d.ssl_client_key.as_deref(), Some("/etc/client.key"));
    assert_eq!(d.host.as_deref(), Some("h"));
    assert_eq!(d.database.as_deref(), Some("db"));
}

#[test]
fn test_dsn_certificate_paths_in_keyword_form() {
    let d = parse_ok("host=h dbname=db sslrootcert=/etc/ca.pem user=alice");
    assert_eq!(d.ssl_ca_cert.as_deref(), Some("/etc/ca.pem"));
    assert_eq!(d.username.as_deref(), Some("alice"));
}

#[test]
fn test_dsn_percent_encoded_cert_path() {
    let d = parse_ok("postgres://h/db?sslrootcert=%2Fetc%2Fmy%20certs%2Fca.pem");
    assert_eq!(d.ssl_ca_cert.as_deref(), Some("/etc/my certs/ca.pem"));
}

#[test]
fn test_dsn_non_ssl_params_survive_extraction() {
    // Stripping the SSL params must not disturb the rest of the query string.
    let d = parse_ok("postgres://h/db?sslmode=require&connect_timeout=7");
    assert_eq!(d.sslmode, Some(SslMode::Require));
    assert_eq!(d.connect_timeout_seconds, Some(7));
}

#[test]
fn test_dsn_connect_timeout_extracted() {
    assert_eq!(
        parse_ok("postgres://h/db?connect_timeout=25").connect_timeout_seconds,
        Some(25)
    );
    assert_eq!(parse_ok("postgres://h/db").connect_timeout_seconds, None);
}

// ── Ignored parameters ────────────────────────────────────────────────────────

#[test]
fn test_dsn_reports_ignored_params() {
    let d = parse_ok("postgres://h/db?application_name=zzz&target_session_attrs=read-write");
    assert!(d.ignored_params.contains(&"application_name".to_string()));
    assert!(
        d.ignored_params
            .contains(&"target_session_attrs".to_string())
    );
}

#[test]
fn test_dsn_used_params_are_not_reported_as_ignored() {
    let d = parse_ok("postgres://h/db?connect_timeout=7&sslmode=require");
    assert!(d.ignored_params.is_empty(), "{:?}", d.ignored_params);
}

// ── Rejections ────────────────────────────────────────────────────────────────

#[test]
fn test_dsn_multi_host_rejected() {
    let err = dsn::parse("postgres://u@h1:5432,h2:5433/db")
        .unwrap_err()
        .to_string();
    assert!(err.contains("single host"), "{err}");
}

#[test]
fn test_dsn_multi_host_rejected_keyword_form() {
    assert!(dsn::parse("host=h1,h2 dbname=db").is_err());
}

#[test]
fn test_dsn_garbage_rejected() {
    assert!(dsn::parse("not-a-dsn").is_err());
    assert!(dsn::parse("http://h/db").is_err());
}

#[test]
fn test_dsn_empty_rejected() {
    assert!(dsn::parse("").is_err());
    assert!(dsn::parse("   ").is_err());
}

#[test]
fn test_dsn_unterminated_quote_rejected() {
    let err = dsn::parse("host=h password='unclosed")
        .unwrap_err()
        .to_string();
    assert!(err.contains("unterminated"), "{err}");
}

#[test]
fn test_dsn_keyword_missing_value_rejected() {
    assert!(dsn::parse("host=h dbname").is_err());
}

#[test]
fn test_dsn_unknown_param_rejected() {
    // tokio-postgres rejects these, and the error should reach the operator.
    assert!(dsn::parse("postgres://h/db?bogus_param=1").is_err());
}

// ── Unix sockets ──────────────────────────────────────────────────────────────

#[test]
fn test_dsn_unix_socket_host() {
    let d = parse_ok("postgres:///mydb?host=/var/run/postgresql");
    assert_eq!(d.host.as_deref(), Some("/var/run/postgresql"));
    assert_eq!(d.database.as_deref(), Some("mydb"));
}

// ── Redaction ─────────────────────────────────────────────────────────────────

#[test]
fn test_redact_uri_password() {
    let out = dsn::redact("postgres://alice:s3cr3t@db.host:5433/mydb");
    assert!(!out.contains("s3cr3t"), "{out}");
    assert!(out.contains("alice"), "{out}");
    assert!(out.contains("db.host"), "{out}");
    assert!(out.contains("mydb"), "{out}");
}

#[test]
fn test_redact_uri_without_password_is_unchanged() {
    let raw = "postgres://alice@db.host/mydb";
    assert_eq!(dsn::redact(raw), raw);
}

#[test]
fn test_redact_uri_without_userinfo_is_unchanged() {
    let raw = "postgres://db.host:5433/mydb";
    assert_eq!(dsn::redact(raw), raw);
}

#[test]
fn test_redact_keyword_password() {
    let out = dsn::redact("host=h dbname=d password=s3cr3t user=alice");
    assert!(!out.contains("s3cr3t"), "{out}");
    assert!(out.contains("host=h"), "{out}");
    assert!(out.contains("user=alice"), "{out}");
}

#[test]
fn test_redact_keyword_quoted_password() {
    let out = dsn::redact("host=h password='se cret'");
    assert!(!out.contains("se cret"), "{out}");
}

#[test]
fn test_redact_percent_encoded_password_leaves_nothing_behind() {
    let out = dsn::redact("postgres://alice:p%40ss@db.host/mydb");
    assert!(!out.contains("p%40ss"), "{out}");
    assert!(!out.contains("p@ss"), "{out}");
}

#[test]
fn test_redact_unparseable_falls_back_to_full_redaction() {
    assert_eq!(dsn::redact("host=h password='unclosed"), "[REDACTED]");
}

// ── ExplicitTable (--also-tables parsing) ─────────────────────────────────────

fn entries(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn test_explicit_table_parses_qualified_name() {
    let out = ExplicitTable::parse_list(&entries(&["public.orders"])).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].schema_name, "public");
    assert_eq!(out[0].table_name, "orders");
}

#[test]
fn test_explicit_table_bare_name_rejected_and_named() {
    let err = ExplicitTable::parse_list(&entries(&["orders"])).unwrap_err();
    assert!(err.contains("orders"), "{err}");
    assert!(err.contains("schema-qualified"), "{err}");
}

#[test]
fn test_explicit_table_empty_halves_rejected() {
    assert!(ExplicitTable::parse_list(&entries(&[".orders"])).is_err());
    assert!(ExplicitTable::parse_list(&entries(&["public."])).is_err());
}

#[test]
fn test_explicit_table_too_many_dots_rejected() {
    let err = ExplicitTable::parse_list(&entries(&["a.b.c"])).unwrap_err();
    assert!(err.contains("more than one"), "{err}");
}

#[test]
fn test_explicit_table_preserves_order_and_dedupes() {
    let out = ExplicitTable::parse_list(&entries(&["public.b", "public.a", "public.b", "other.a"]))
        .unwrap();
    let got: Vec<String> = out
        .iter()
        .map(|t| format!("{}.{}", t.schema_name, t.table_name))
        .collect();
    assert_eq!(got, vec!["public.b", "public.a", "other.a"]);
}

#[test]
fn test_explicit_table_trims_and_skips_blanks() {
    let out = ExplicitTable::parse_list(&entries(&["  public.orders  ", "", "   "])).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].table_name, "orders");
}

#[test]
fn test_explicit_table_empty_list_is_ok() {
    assert!(ExplicitTable::parse_list(&[]).unwrap().is_empty());
}

// ── LagObservation ────────────────────────────────────────────────────────────

fn standby(name: &str, lag: Option<f64>) -> StandbyLag {
    StandbyLag {
        application_name: name.to_string(),
        state: "streaming".to_string(),
        sync_state: "async".to_string(),
        replay_lag_seconds: lag,
    }
}

#[test]
fn test_lag_no_replicas_is_zero_not_unknown() {
    let obs = LagObservation::NoReplicas;
    assert_eq!(obs.max_lag_seconds(), Some(0.0));
    assert!(!obs.exceeds(0.0));
}

#[test]
fn test_lag_unobservable_is_unknown_and_never_gates() {
    let obs = LagObservation::Unobservable;
    assert_eq!(obs.max_lag_seconds(), None);
    // Must not block maintenance just because the role cannot read the view.
    assert!(!obs.exceeds(0.0));
    assert!(!obs.exceeds(1000.0));
}

#[test]
fn test_lag_null_replay_counts_as_caught_up() {
    let obs = LagObservation::Observed(vec![standby("r1", None)]);
    assert_eq!(obs.max_lag_seconds(), Some(0.0));
    assert!(!obs.exceeds(1.0));
}

#[test]
fn test_lag_takes_worst_standby() {
    let obs = LagObservation::Observed(vec![
        standby("r1", Some(2.0)),
        standby("r2", Some(45.5)),
        standby("r3", None),
    ]);
    assert_eq!(obs.max_lag_seconds(), Some(45.5));
    assert_eq!(obs.worst_standby().unwrap().application_name, "r2");
    assert_eq!(obs.standby_count(), 3);
}

#[test]
fn test_lag_exceeds_threshold_boundaries() {
    let obs = LagObservation::Observed(vec![standby("r1", Some(30.0))]);
    assert!(!obs.exceeds(30.0), "exactly at the threshold must not gate");
    assert!(!obs.exceeds(30.1));
    assert!(obs.exceeds(29.9));
}

#[test]
fn test_lag_mixed_nulls_and_values() {
    let obs = LagObservation::Observed(vec![standby("r1", None), standby("r2", Some(0.25))]);
    assert_eq!(obs.max_lag_seconds(), Some(0.25));
    assert!(!obs.exceeds(1.0));
    assert!(obs.exceeds(0.1));
}

// ── ReplicaLagGate ────────────────────────────────────────────────────────────

#[test]
fn test_gate_starts_enabled_and_disables_once() {
    let gate = ReplicaLagGate::new(30.0, 300);
    assert!(!gate.is_disabled());
    gate.disable();
    assert!(gate.is_disabled());
}

#[test]
fn test_gate_accumulates_waits_and_skips() {
    let gate = ReplicaLagGate::new(30.0, 300);
    assert_eq!(gate.total_waited().as_millis(), 0);
    assert_eq!(gate.tables_skipped(), 0);

    gate.add_waited(std::time::Duration::from_millis(1500));
    gate.add_waited(std::time::Duration::from_millis(500));
    gate.record_skip();
    gate.record_skip();

    assert_eq!(gate.total_waited().as_millis(), 2000);
    assert_eq!(gate.tables_skipped(), 2);
}

#[test]
fn test_gate_zero_wait_is_a_valid_skip_immediately_setting() {
    let gate = ReplicaLagGate::new(10.0, 0);
    assert_eq!(gate.max_wait_seconds, 0);
    assert_eq!(gate.threshold_seconds, 10.0);
}

// ── Replication SQL constants ─────────────────────────────────────────────────

#[test]
fn test_replication_lag_query_reads_replay_lag() {
    assert!(
        queries::GET_REPLICATION_LAG.contains("pg_stat_replication"),
        "GET_REPLICATION_LAG must read pg_stat_replication"
    );
    assert!(
        queries::GET_REPLICATION_LAG.contains("replay_lag"),
        "GET_REPLICATION_LAG must select replay_lag"
    );
}

#[test]
fn test_privilege_probe_checks_pg_read_all_stats() {
    assert!(
        queries::GET_CAN_READ_REPLICATION_STATS.contains("pg_read_all_stats"),
        "the probe must test pg_read_all_stats membership"
    );
}

#[test]
fn test_explicit_tables_query_pairs_arrays_and_allows_matviews() {
    assert!(
        queries::FIND_EXPLICIT_TABLES.contains("unnest($1::text[], $2::text[])"),
        "FIND_EXPLICIT_TABLES must pair the two request arrays"
    );
    assert!(
        queries::FIND_EXPLICIT_TABLES.contains("'r', 'm', 'p'"),
        "FIND_EXPLICIT_TABLES must accept tables, matviews and partitioned parents"
    );
}

// ── Xmin Horizon diagnostics ──────────────────────────────────────────────────

#[test]
fn test_xmin_horizon_blocker_construction() {
    let blocker = XminHorizonBlocker {
        holder_type: "backend".to_string(),
        identifier: "1234".to_string(),
        detail: Some("app_worker".to_string()),
        status: Some("running".to_string()),
        xid_age: 2_500_000,
        xact_duration: Some(std::time::Duration::from_secs(3600)),
        query_duration: Some(std::time::Duration::from_secs(1800)),
        query_snippet: Some("SELECT * FROM huge_table".to_string()),
    };

    assert_eq!(blocker.holder_type, "backend");
    assert_eq!(blocker.identifier, "1234");
    assert_eq!(blocker.xid_age, 2_500_000);
}

#[test]
fn test_horizon_observation_variants() {
    let blocker = XminHorizonBlocker {
        holder_type: "replication_slot".to_string(),
        identifier: "slot1".to_string(),
        detail: Some("logical".to_string()),
        status: Some("false".to_string()),
        xid_age: 1_000_000,
        xact_duration: None,
        query_duration: None,
        query_snippet: None,
    };

    let observed = HorizonObservation::Observed(vec![blocker]);
    match &observed {
        HorizonObservation::Observed(blockers) => {
            assert_eq!(blockers.len(), 1);
            assert_eq!(blockers[0].identifier, "slot1");
        }
        HorizonObservation::Unobservable => panic!("should be Observed"),
    }

    let unobservable = HorizonObservation::Unobservable;
    assert_eq!(unobservable, HorizonObservation::Unobservable);
}

#[test]
fn test_xmin_horizon_blockers_query_structure() {
    let q = queries::FIND_XMIN_HORIZON_BLOCKERS;
    assert!(
        q.contains("'backend'::text"),
        "query must include backend holder type"
    );
    assert!(
        q.contains("'replication_slot'"),
        "query must include replication_slot holder type"
    );
    assert!(
        q.contains("'prepared_xact'"),
        "query must include prepared_xact holder type"
    );
    assert!(
        q.contains("UNION ALL"),
        "query must use UNION ALL for three blocker types"
    );
    assert!(
        q.contains("ORDER BY xid_age DESC"),
        "query must order by xid_age descending"
    );
    assert!(
        q.contains("age(backend_xmin)"),
        "query must compute XID age from backend_xmin"
    );
}

#[test]
fn test_xmin_privilege_probe_checks_pg_read_all_stats() {
    assert!(
        queries::GET_CAN_READ_ACTIVITY_XMIN.contains("pg_read_all_stats"),
        "the xmin probe must test pg_read_all_stats membership"
    );
}

// ── needs-vacuum max-threshold pass ──────────────────────────────────────────

mod needs_vacuum_max_threshold {
    use pg_maintainer::operations::{derive_max_threshold, merge_needs_vacuum_candidates};
    use pg_maintainer::queries;
    use pg_maintainer::types::{NeedsVacuumTableInfo, OrderBy};
    use std::time::{Duration, SystemTime};

    fn tbl(
        schema: &str,
        name: &str,
        dead: i64,
        size: i64,
        last_secs: Option<u64>,
        via_max: bool,
    ) -> NeedsVacuumTableInfo {
        NeedsVacuumTableInfo {
            schema_name: schema.into(),
            table_name: name.into(),
            n_live_tup: 1000,
            n_dead_tup: dead,
            size_bytes: size,
            last_maintained: last_secs.map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s)),
            via_max_threshold: via_max,
        }
    }

    #[test]
    fn derive_pre18_uses_pg18_default() {
        assert_eq!(derive_max_threshold(None), 100_000_000.0);
    }

    #[test]
    fn derive_pg18_reduces_guc_by_20_percent() {
        assert_eq!(derive_max_threshold(Some(100_000_000)), 80_000_000.0);
        assert_eq!(derive_max_threshold(Some(1000)), 800.0);
    }

    #[test]
    fn derive_disabled_cap_is_negative() {
        assert!(derive_max_threshold(Some(-1)) < 0.0);
    }

    #[test]
    fn merge_dedupes_and_keeps_classic_entry() {
        let classic = vec![tbl("public", "a", 10, 1, None, false)];
        let extra = vec![
            tbl("public", "a", 10, 1, None, true),
            tbl("public", "b", 20, 1, None, true),
            tbl("other", "a", 5, 1, None, true),
        ];
        let merged = merge_needs_vacuum_candidates(classic, extra, None, i64::MAX);
        assert_eq!(merged.len(), 3);
        let a = merged
            .iter()
            .find(|t| t.schema_name == "public" && t.table_name == "a")
            .unwrap();
        assert!(!a.via_max_threshold);
        // default order: dead tuples descending
        let dead: Vec<i64> = merged.iter().map(|t| t.n_dead_tup).collect();
        assert_eq!(dead, vec![20, 10, 5]);
    }

    #[test]
    fn merge_orders_by_size_and_last_maintained() {
        let a = tbl("s", "a", 1, 10, Some(300), false);
        let b = tbl("s", "b", 1, 30, None, true);
        let c = tbl("s", "c", 1, 20, Some(100), true);

        let by_size = merge_needs_vacuum_candidates(
            vec![a.clone()],
            vec![b.clone(), c.clone()],
            Some(OrderBy::Size),
            i64::MAX,
        );
        let names: Vec<&str> = by_size.iter().map(|t| t.table_name.as_str()).collect();
        assert_eq!(names, vec!["b", "c", "a"]);

        let by_last = merge_needs_vacuum_candidates(
            vec![a],
            vec![b, c],
            Some(OrderBy::LastMaintained),
            i64::MAX,
        );
        let names: Vec<&str> = by_last.iter().map(|t| t.table_name.as_str()).collect();
        assert_eq!(names, vec!["b", "c", "a"]); // never-maintained first, then oldest
    }

    #[test]
    fn merge_applies_limit() {
        let classic = vec![
            tbl("s", "a", 3, 1, None, false),
            tbl("s", "b", 2, 1, None, false),
        ];
        let extra = vec![tbl("s", "c", 9, 1, None, true)];
        let merged = merge_needs_vacuum_candidates(classic, extra, None, 2);
        let names: Vec<&str> = merged.iter().map(|t| t.table_name.as_str()).collect();
        assert_eq!(names, vec!["c", "a"]);
    }

    #[test]
    fn max_threshold_queries_are_version_specific() {
        assert!(queries::FIND_NEEDS_VACUUM_MAX_THR.contains("relallfrozen"));
        assert!(!queries::FIND_NEEDS_VACUUM_MAX_THR_PRE18.contains("relallfrozen"));
        for q in [
            queries::FIND_NEEDS_VACUUM_MAX_THR,
            queries::FIND_NEEDS_VACUUM_MAX_THR_PRE18,
        ] {
            // the GUC only exists on PG18+, so neither query may read it directly
            assert!(!q.contains("current_setting('autovacuum_vacuum_max_threshold')"));
            assert!(!q.contains("LIMIT"));
            assert!(q.contains("$5::text IS NULL"));
        }
        assert!(queries::GET_VACUUM_MAX_THRESHOLD.contains("autovacuum_vacuum_max_threshold"));
    }
}

#[test]
fn test_autovacuum_disabled_query_casts_reloption_to_boolean() {
    let sql = pg_maintainer::queries::FIND_AUTOVACUUM_DISABLED_TABLES;
    assert_eq!(sql.matches("option_value::boolean IS FALSE").count(), 2);
    assert!(sql.contains("c.reltoastrelid"));
}
