//! CLI-level integration tests using assert_cmd.
//! Validates argument parsing, schema requirements, and pre-connection error paths.

use assert_cmd::Command;
use predicates::prelude::*;
use std::io::Write;
use tempfile::Builder;

fn cmd() -> Command {
    Command::cargo_bin("pg-maintainer").unwrap()
}

// ── Help / version ─────────────────────────────────────────────────────────────

#[test]
fn test_help_flag() {
    cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("pg-maintainer"))
        .stdout(predicate::str::contains("--schema"))
        .stdout(predicate::str::contains("--dry-run"));
}

#[test]
fn test_version_flag() {
    cmd()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("pg-maintainer"))
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));
}

// ── Required-schema validation ─────────────────────────────────────────────────

#[test]
fn test_missing_schema_and_discover_all() {
    // Neither --schema nor --discover-all-schemas → runtime validation error
    cmd()
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Either --schema or --discover-all-schemas",
        ));
}

#[test]
fn test_schema_flag_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .env_clear()
        .assert()
        // Fails at DB connection, not at argument parsing (code 2) or schema validation (code 1 with schema message)
        .code(predicate::ne(2));
}

#[test]
fn test_discover_all_schemas_accepted() {
    cmd()
        .arg("--discover-all-schemas")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_discover_all_schemas_without_schema() {
    // --discover-all-schemas alone satisfies schema requirement
    cmd()
        .arg("--discover-all-schemas")
        .arg("--dry-run")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_help_contains_discover_all_schemas() {
    cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--discover-all-schemas"));
}

// ── Maintenance work mem validation ────────────────────────────────────────────

#[test]
fn test_maintenance_work_mem_too_high() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--maintenance-work-mem-gb")
        .arg("50")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("exceeds maximum"));
}

#[test]
fn test_maintenance_work_mem_at_max_boundary() {
    // 32 GB is the max — should pass argument parsing, fail only at DB connection
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--maintenance-work-mem-gb")
        .arg("32")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_maintenance_work_mem_default() {
    cmd()
        .arg("--schema")
        .arg("public")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

// ── Mode selection ────────────────────────────────────────────────────────────

#[test]
fn test_mode_single_never_vacuumed() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .env_clear()
        .assert()
        .stderr(predicate::str::contains("Invalid mode").not());
}

#[test]
fn test_mode_multiple_comma_separated() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed,never-analyzed,prevent-wraparound")
        .env_clear()
        .assert()
        .stderr(predicate::str::contains("Invalid mode").not());
}

#[test]
fn test_mode_all_four() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed,never-analyzed,prevent-wraparound,prevent-bloat")
        .env_clear()
        .assert()
        .stderr(predicate::str::contains("Invalid mode").not());
}

#[test]
fn test_mode_invalid_name() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("invalid")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("Invalid mode"));
}

#[test]
fn test_mode_case_insensitive() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("NEVER-VACUUMED,Never-Analyzed,PREVENT-WRAPAROUND,prevent-bloat")
        .env_clear()
        .assert()
        .stderr(predicate::str::contains("Invalid mode").not());
}

#[test]
fn test_mode_old_name_wraparound_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("wraparound")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("Invalid mode"));
}

#[test]
fn test_mode_old_name_bloated_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("bloated")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("Invalid mode"));
}

#[test]
fn test_mode_old_name_stale_stats_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("stale-stats")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("Invalid mode"));
}

#[test]
fn test_mode_needs_vacuum() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("needs-vacuum")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_mode_required_when_omitted() {
    // Every mode is opt-in: omitting --mode (and having no `mode` in a TOML
    // config file) is a pre-connection validation error, not a default set.
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--dry-run")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("--mode is required"));
}

// ── Table filter ───────────────────────────────────────────────────────────────

#[test]
fn test_table_flag() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--table")
        .arg("orders")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

// ── Dry run ────────────────────────────────────────────────────────────────────

#[test]
fn test_dry_run_flag_parsing() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--dry-run")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

// ── Wraparound min age ─────────────────────────────────────────────────────────

#[test]
fn test_wraparound_min_age_custom() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--wraparound-min-age")
        .arg("100000000")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_wraparound_min_age_invalid() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--wraparound-min-age")
        .arg("not_a_number")
        .assert()
        .failure()
        .code(2);
}

// ── SSL mode ───────────────────────────────────────────────────────────────────

#[test]
fn test_sslmode_disable() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--sslmode")
        .arg("disable")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_sslmode_require() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--sslmode")
        .arg("require")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_sslmode_verify_ca() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--sslmode")
        .arg("verify-ca")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_sslmode_verify_full() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--sslmode")
        .arg("verify-full")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_sslmode_invalid() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--sslmode")
        .arg("bogus")
        .assert()
        .failure()
        .code(2);
}

// ── Log format ─────────────────────────────────────────────────────────────────

#[test]
fn test_log_format_text() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--log-format")
        .arg("text")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_log_format_json() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--log-format")
        .arg("json")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_log_format_case_insensitive() {
    for fmt in &["TEXT", "text", "Text", "JSON", "json", "Json"] {
        cmd()
            .arg("--schema")
            .arg("public")
            .arg("--log-format")
            .arg(fmt)
            .env_clear()
            .assert()
            .code(predicate::ne(2));
    }
}

#[test]
fn test_log_format_invalid() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--log-format")
        .arg("xml")
        .assert()
        .failure()
        .code(2);
}

#[test]
fn test_help_contains_log_format() {
    cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--log-format"));
}

// ── Silence mode ───────────────────────────────────────────────────────────────

#[test]
fn test_silence_mode_flag() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--silence-mode")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

// ── Connection flags ───────────────────────────────────────────────────────────

#[test]
fn test_connection_flags() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--host")
        .arg("localhost")
        .arg("--port")
        .arg("5432")
        .arg("--database")
        .arg("testdb")
        .arg("--username")
        .arg("testuser")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_port_invalid() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--port")
        .arg("not_a_port")
        .assert()
        .failure()
        .code(2);
}

// ── Password security ──────────────────────────────────────────────────────────

#[test]
fn test_password_cli_flag_emits_warning() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--password")
        .arg("secret")
        .env_clear()
        .assert()
        .stderr(predicate::str::contains("Warning").and(predicate::str::contains("insecure")));
}

#[test]
fn test_no_insecure_warning_without_password_flag() {
    cmd()
        .arg("--schema")
        .arg("public")
        .env_clear()
        .assert()
        .stderr(predicate::str::contains("insecure").not());
}

// ── Config file ────────────────────────────────────────────────────────────────

#[test]
fn test_config_file_not_found() {
    cmd()
        .arg("--config")
        .arg("/nonexistent/config.toml")
        .env_clear()
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("Configuration file not found")
                .or(predicate::str::contains("not found")),
        );
}

#[test]
fn test_config_file_invalid_toml() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(f.as_file_mut(), "invalid = toml = syntax").unwrap();

    cmd()
        .arg("--config")
        .arg(f.path().to_str().unwrap())
        .env_clear()
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("Failed to parse TOML").or(predicate::str::contains("TOML")),
        );
}

#[test]
fn test_config_file_valid_with_schema() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f.as_file_mut(),
        r#"
host = "localhost"
port = 5432
database = "postgres"
username = "postgres"
schema = "public"
dry-run = false
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path().to_str().unwrap())
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_config_file_cli_overrides_schema() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f.as_file_mut(),
        r#"
host = "config-host"
schema = "analytics"
maintenance-work-mem-gb = 4
"#
    )
    .unwrap();

    // CLI --schema overrides config file schema
    cmd()
        .arg("--config")
        .arg(f.path().to_str().unwrap())
        .arg("--schema")
        .arg("public")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_config_file_with_env_interpolation() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f.as_file_mut(),
        r#"
schema = "public"
password = "${{PG_TEST_SECRET}}"
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path().to_str().unwrap())
        .env("PG_TEST_SECRET", "hunter2")
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_help_contains_config_option() {
    cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--config").and(predicate::str::contains("TOML")));
}

// ── pgpass permission warning ──────────────────────────────────────────────────

#[cfg(unix)]
#[test]
fn test_pgpass_wrong_permissions_emits_warning() {
    use std::os::unix::fs::PermissionsExt;

    let mut f = Builder::new().suffix(".pgpass").tempfile().unwrap();
    writeln!(f.as_file_mut(), "localhost:5432:mydb:user:secret").unwrap();
    std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o644)).unwrap();

    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .env("PGPASSFILE", f.path().to_str().unwrap())
        .env_remove("PG_PASSWORD")
        .assert()
        .stderr(predicate::str::contains("WARNING"));
}

#[cfg(unix)]
#[test]
fn test_pgpass_correct_permissions_no_warning() {
    use std::os::unix::fs::PermissionsExt;

    let mut f = Builder::new().suffix(".pgpass").tempfile().unwrap();
    writeln!(f.as_file_mut(), "localhost:5432:mydb:user:secret").unwrap();
    std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o600)).unwrap();

    cmd()
        .arg("--schema")
        .arg("public")
        .env("PGPASSFILE", f.path().to_str().unwrap())
        .env_remove("PG_PASSWORD")
        .assert()
        .stderr(predicate::str::contains("WARNING").not());
}

// ── Multi-flag combinations ────────────────────────────────────────────────────

#[test]
fn test_discover_all_schemas_with_dry_run() {
    cmd()
        .arg("--discover-all-schemas")
        .arg("--dry-run")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_all_valid_flags_together() {
    cmd()
        .arg("--schema")
        .arg("public,analytics")
        .arg("--dry-run")
        .arg("--mode")
        .arg("vacuum,analyze,freeze")
        .arg("--wraparound-min-age")
        .arg("150000000")
        .arg("--maintenance-work-mem-gb")
        .arg("2")
        .arg("--log-format")
        .arg("json")
        .arg("--sslmode")
        .arg("disable")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_table_with_dry_run() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--table")
        .arg("users")
        .arg("--dry-run")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

// ── --wraparound-pct ───────────────────────────────────────────────────────────

#[test]
fn test_wraparound_pct_valid() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--wraparound-pct")
        .arg("75")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_wraparound_pct_zero() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--wraparound-pct")
        .arg("0")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_wraparound_pct_hundred() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--wraparound-pct")
        .arg("100")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_wraparound_pct_above_hundred_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--wraparound-pct")
        .arg("101")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("wraparound-pct"));
}

#[test]
fn test_wraparound_pct_negative_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--wraparound-pct")
        .arg("-1")
        .env_clear()
        .assert()
        .failure();
}

#[test]
fn test_wraparound_pct_not_a_number_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--wraparound-pct")
        .arg("high")
        .assert()
        .failure()
        .code(2);
}

#[test]
fn test_wraparound_pct_overrides_min_age() {
    // Both flags together — pct takes precedence; no validation error
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--wraparound-pct")
        .arg("80")
        .arg("--wraparound-min-age")
        .arg("150000000")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_help_contains_wraparound_pct() {
    cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--wraparound-pct"));
}

// ── --force flag ───────────────────────────────────────────────────────────────

#[test]
fn test_force_flag_parsing() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--force")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_force_with_dry_run() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--force")
        .arg("--dry-run")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_force_with_table_filter() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--force")
        .arg("--table")
        .arg("orders")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_help_contains_force() {
    cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--force"));
}

// ── --bloat-threshold-pct ─────────────────────────────────────────────────────

#[test]
fn test_bloat_threshold_pct_default() {
    cmd()
        .arg("--schema")
        .arg("public")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_bloat_threshold_pct_custom() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--bloat-threshold-pct")
        .arg("60.5")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_bloat_threshold_pct_zero() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--bloat-threshold-pct")
        .arg("0")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_bloat_threshold_pct_hundred() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--bloat-threshold-pct")
        .arg("100")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_bloat_threshold_pct_above_hundred_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--bloat-threshold-pct")
        .arg("101")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("bloat-threshold-pct"));
}

#[test]
fn test_bloat_threshold_pct_negative_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--bloat-threshold-pct")
        .arg("-1")
        .env_clear()
        .assert()
        .failure();
}

// ── Size filtering (min/max table size) ──────────────────────────────────────

#[test]
fn test_min_table_size_gb() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--min-table-size-gb")
        .arg("0.5")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_max_table_size_gb() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--max-table-size-gb")
        .arg("10")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_min_and_max_table_size_gb() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--min-table-size-gb")
        .arg("0.5")
        .arg("--max-table-size-gb")
        .arg("10")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_min_greater_than_max_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--min-table-size-gb")
        .arg("10")
        .arg("--max-table-size-gb")
        .arg("5")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("must be <="));
}

#[test]
fn test_negative_min_table_size_rejected() {
    // Negative numbers are rejected by clap as they look like flags
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--min-table-size-gb")
        .arg("-1")
        .env_clear()
        .assert()
        .failure()
        .code(2);
}

#[test]
fn test_negative_max_table_size_rejected() {
    // Negative numbers are rejected by clap as they look like flags
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--max-table-size-gb")
        .arg("-1")
        .env_clear()
        .assert()
        .failure()
        .code(2);
}

#[test]
fn test_fractional_gb_values() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--min-table-size-gb")
        .arg("0.001")
        .arg("--max-table-size-gb")
        .arg("1.5")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

// ── I/O throttling (--gentle / --vacuum-cost-delay-ms / --vacuum-cost-limit) ────

#[test]
fn test_gentle_flag_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--gentle")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_vacuum_cost_flags_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--vacuum-cost-delay-ms")
        .arg("20")
        .arg("--vacuum-cost-limit")
        .arg("400")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_gentle_with_explicit_overrides_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--gentle")
        .arg("--vacuum-cost-limit")
        .arg("400")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_vacuum_cost_delay_zero_accepted() {
    // 0 is an explicit "disable throttling", not an invalid value
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--vacuum-cost-delay-ms")
        .arg("0")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_vacuum_cost_delay_at_max_boundary() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--vacuum-cost-delay-ms")
        .arg("100")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_vacuum_cost_delay_above_max_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--vacuum-cost-delay-ms")
        .arg("101")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("--vacuum-cost-delay-ms"))
        .stderr(predicate::str::contains("must be between 0 and 100"));
}

#[test]
fn test_vacuum_cost_delay_not_a_number_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--vacuum-cost-delay-ms")
        .arg("slow")
        .env_clear()
        .assert()
        .failure()
        .code(2);
}

#[test]
fn test_vacuum_cost_limit_boundaries_accepted() {
    for limit in ["1", "10000"] {
        cmd()
            .arg("--schema")
            .arg("public")
            .arg("--vacuum-cost-limit")
            .arg(limit)
            .env_clear()
            .assert()
            .code(predicate::ne(2));
    }
}

#[test]
fn test_vacuum_cost_limit_zero_rejected() {
    // PostgreSQL's vacuum_cost_limit floor is 1
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--vacuum-cost-limit")
        .arg("0")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("--vacuum-cost-limit"))
        .stderr(predicate::str::contains("must be between 1 and 10000"));
}

#[test]
fn test_vacuum_cost_limit_above_max_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--vacuum-cost-limit")
        .arg("10001")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("--vacuum-cost-limit"));
}

#[test]
fn test_help_contains_throttling_flags() {
    cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--gentle"))
        .stdout(predicate::str::contains("--vacuum-cost-delay-ms"))
        .stdout(predicate::str::contains("--vacuum-cost-limit"));
}

#[test]
fn test_vacuum_index_cleanup_flags_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--vacuum-index-cleanup")
        .arg("true")
        .arg("--dry-run")
        .env_clear()
        .assert()
        .code(predicate::ne(2));

    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--vacuum-index-cleanup")
        .arg("false")
        .arg("--dry-run")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_vacuum_index_cleanup_omitted_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--dry-run")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

// ── Parallel VACUUM (--vacuum-parallel) ──────────────────────────────────────

#[test]
fn test_vacuum_parallel_omitted_and_values_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--dry-run")
        .env_clear()
        .assert()
        .code(predicate::ne(2));

    for n in ["0", "4", "1024"] {
        cmd()
            .arg("--schema")
            .arg("public")
            .arg("--vacuum-parallel")
            .arg(n)
            .arg("--dry-run")
            .env_clear()
            .assert()
            .code(predicate::ne(2));
    }
}

#[test]
fn test_vacuum_parallel_above_max_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--vacuum-parallel")
        .arg("1025")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("--vacuum-parallel"))
        .stderr(predicate::str::contains("between 0 and 1024"));
}

#[test]
fn test_vacuum_parallel_not_a_number_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--vacuum-parallel")
        .arg("many")
        .env_clear()
        .assert()
        .failure()
        .code(2);
}

#[test]
fn test_config_file_with_vacuum_parallel_key() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f,
        r#"
schema = "public"
mode = ["never-vacuumed"]
vacuum-parallel = 4
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path())
        .env_clear()
        .assert()
        .code(predicate::ne(2))
        .stderr(predicate::str::contains("--vacuum-parallel").not());
}

#[test]
fn test_config_file_with_throttling_keys() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f,
        r#"
schema = "public"
gentle = true
vacuum-cost-delay-ms = 15.0
vacuum-cost-limit = 300
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path())
        .env_clear()
        .assert()
        // Parses and validates; only the DB connection fails
        .code(predicate::ne(2))
        .stderr(predicate::str::contains("vacuum-cost").not());
}

#[test]
fn test_config_file_with_invalid_throttling_value_rejected() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f,
        r#"
schema = "public"
mode = ["never-vacuumed"]
vacuum-cost-limit = 50000
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path())
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("--vacuum-cost-limit"));
}

// ── Lock-timeout retry (--lock-timeout-retries / --lock-timeout-retry-delay-ms) ─

#[test]
fn test_lock_timeout_retries_default_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_lock_timeout_retries_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--lock-timeout-retries")
        .arg("5")
        .arg("--lock-timeout-retry-delay-ms")
        .arg("100")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_lock_timeout_retries_above_max_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--lock-timeout-retries")
        .arg("21")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("--lock-timeout-retries"))
        .stderr(predicate::str::contains("must be <= 20"));
}

#[test]
fn test_lock_timeout_retry_delay_ms_zero_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--lock-timeout-retry-delay-ms")
        .arg("0")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("--lock-timeout-retry-delay-ms"))
        .stderr(predicate::str::contains("must be between 1 and"));
}

#[test]
fn test_lock_timeout_retry_delay_ms_above_max_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--lock-timeout-retry-delay-ms")
        .arg("60001")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("--lock-timeout-retry-delay-ms"))
        .stderr(predicate::str::contains("must be between 1 and 60000"));
}

#[test]
fn test_lock_timeout_retries_not_a_number_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--lock-timeout-retries")
        .arg("many")
        .env_clear()
        .assert()
        .failure()
        .code(2);
}

#[test]
fn test_config_file_with_lock_timeout_retry_keys() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f,
        r#"
schema = "public"
mode = ["never-vacuumed"]
lock-timeout-retries = 3
lock-timeout-retry-delay-ms = 100
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path())
        .env_clear()
        .assert()
        .code(predicate::ne(2))
        .stderr(predicate::str::contains("--lock-timeout").not());
}

#[test]
fn test_config_file_with_invalid_lock_timeout_retries_rejected() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f,
        r#"
schema = "public"
mode = ["never-vacuumed"]
lock-timeout-retries = 50
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path())
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("--lock-timeout-retries"));
}

// ── Lock timeout (--lock-timeout-ms) ────────────────────────────────────────

#[test]
fn test_lock_timeout_ms_default_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_lock_timeout_ms_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--lock-timeout-ms")
        .arg("250")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_lock_timeout_ms_zero_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--lock-timeout-ms")
        .arg("0")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("--lock-timeout-ms"))
        .stderr(predicate::str::contains("must be between 1 and 60000"));
}

#[test]
fn test_lock_timeout_ms_above_max_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--lock-timeout-ms")
        .arg("60001")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("--lock-timeout-ms"))
        .stderr(predicate::str::contains("must be between 1 and 60000"));
}

#[test]
fn test_lock_timeout_ms_not_a_number_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--lock-timeout-ms")
        .arg("soon")
        .env_clear()
        .assert()
        .failure()
        .code(2);
}

#[test]
fn test_config_file_with_lock_timeout_ms_key() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f,
        r#"
schema = "public"
mode = ["never-vacuumed"]
lock-timeout-ms = 250
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path())
        .env_clear()
        .assert()
        .code(predicate::ne(2))
        .stderr(predicate::str::contains("--lock-timeout-ms").not());
}

#[test]
fn test_config_file_with_invalid_lock_timeout_ms_rejected() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f,
        r#"
schema = "public"
mode = ["never-vacuumed"]
lock-timeout-ms = 0
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path())
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("--lock-timeout-ms"));
}

// ── Shutdown (--shutdown-mode / --shutdown-grace-seconds) ────────────────────

#[test]
fn test_shutdown_options_default_and_modes_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--dry-run")
        .env_clear()
        .assert()
        .code(predicate::ne(2));

    for mode in ["finish", "cancel", "terminate"] {
        cmd()
            .arg("--schema")
            .arg("public")
            .arg("--shutdown-mode")
            .arg(mode)
            .arg("--dry-run")
            .env_clear()
            .assert()
            .code(predicate::ne(2));
    }
}

#[test]
fn test_shutdown_mode_invalid_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--shutdown-mode")
        .arg("kill")
        .env_clear()
        .assert()
        .failure()
        .code(2);
}

#[test]
fn test_shutdown_grace_seconds_out_of_range_rejected() {
    for v in ["0", "301"] {
        cmd()
            .arg("--schema")
            .arg("public")
            .arg("--mode")
            .arg("never-vacuumed")
            .arg("--shutdown-grace-seconds")
            .arg(v)
            .env_clear()
            .assert()
            .failure()
            .stderr(predicate::str::contains("--shutdown-grace-seconds"))
            .stderr(predicate::str::contains("between 1 and 300"));
    }
}

#[test]
fn test_shutdown_grace_seconds_accepted() {
    for v in ["1", "10", "300"] {
        cmd()
            .arg("--schema")
            .arg("public")
            .arg("--shutdown-grace-seconds")
            .arg(v)
            .arg("--dry-run")
            .env_clear()
            .assert()
            .code(predicate::ne(2));
    }
}

#[test]
fn test_config_file_with_shutdown_keys() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f,
        r#"
schema = "public"
mode = ["never-vacuumed"]
shutdown-mode = "terminate"
shutdown-grace-seconds = 30
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path())
        .env_clear()
        .assert()
        .code(predicate::ne(2))
        .stderr(predicate::str::contains("--shutdown").not());
}

#[test]
fn test_config_file_with_invalid_shutdown_grace_rejected() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f,
        r#"
schema = "public"
mode = ["never-vacuumed"]
shutdown-grace-seconds = 0
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path())
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("--shutdown-grace-seconds"));
}

// ── Connection string (--dsn / PG_DSN) ─────────────────────────────────────────

#[test]
fn test_dsn_uri_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--dsn")
        .arg("postgres://alice@db.host:5433/mydb")
        .env_clear()
        .assert()
        // Parses and validates; only the DB connection fails
        .code(predicate::ne(2));
}

#[test]
fn test_dsn_keyword_string_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--dsn")
        .arg("host=db.host port=5433 dbname=mydb user=alice")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_dsn_env_var_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .env_clear()
        .env("PG_DSN", "postgres://alice@db.host/mydb")
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_dsn_invalid_fails_before_connecting() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--dsn")
        .arg("not-a-dsn")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("postgres:// URI"));
}

#[test]
fn test_dsn_unsupported_sslmode_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--dsn")
        .arg("postgres://h/db?sslmode=prefer")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("sslmode"))
        .stderr(predicate::str::contains("verify-full"));
}

#[test]
fn test_dsn_multi_host_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--dsn")
        .arg("postgres://h1:5432,h2:5433/db")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("single host"));
}

#[test]
fn test_dsn_password_emits_insecurity_warning() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--dsn")
        .arg("postgres://alice:s3cr3t@db.host/mydb")
        .env_clear()
        .assert()
        .stderr(predicate::str::contains(
            "connection string contains a password",
        ));
}

#[test]
fn test_dsn_without_password_no_warning() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--dsn")
        .arg("postgres://alice@db.host/mydb")
        .env_clear()
        .assert()
        .stderr(predicate::str::contains("contains a password").not());
}

#[test]
fn test_dsn_password_never_appears_in_output() {
    // The raw DSN must never reach stdout or the log; only a redacted form may.
    let out = cmd()
        .arg("--schema")
        .arg("public")
        .arg("--dsn")
        .arg("postgres://alice:hunter2@db.host/mydb")
        .env_clear()
        .output()
        .unwrap();

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !combined.contains("hunter2"),
        "password leaked into output:\n{combined}"
    );
}

#[test]
fn test_explicit_flags_override_dsn_components() {
    // --database must win over the DSN's dbname. The startup log names the database
    // actually used, which is how the precedence is observable without a server.
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--dsn")
        .arg("postgres://alice@127.0.0.1:1/from_dsn")
        .arg("--database")
        .arg("from_flag")
        .arg("--log-file")
        .arg("/dev/null")
        .env_clear()
        .assert()
        .failure()
        .stdout(predicate::str::contains(
            "Connecting to database 'from_flag'",
        ));
}

#[test]
fn test_dsn_fills_fields_not_given_as_flags() {
    // The complement of the test above: with no --database, the DSN's dbname is used.
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--dsn")
        .arg("postgres://alice@127.0.0.1:1/from_dsn")
        .arg("--log-file")
        .arg("/dev/null")
        .env_clear()
        .assert()
        .failure()
        .stdout(predicate::str::contains(
            "Connecting to database 'from_dsn'",
        ));
}

#[test]
fn test_dsn_outranks_env_vars() {
    // Documented precedence: DSN components beat PG_* env vars.
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--dsn")
        .arg("postgres://alice@127.0.0.1:1/from_dsn")
        .arg("--log-file")
        .arg("/dev/null")
        .env_clear()
        .env("PG_DATABASE", "from_env")
        .assert()
        .failure()
        .stdout(predicate::str::contains(
            "Connecting to database 'from_dsn'",
        ));
}

#[test]
fn test_env_var_fills_what_dsn_omits() {
    // A DSN with no dbname leaves the field open for PG_DATABASE.
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--dsn")
        .arg("postgres://alice@127.0.0.1:1")
        .arg("--log-file")
        .arg("/dev/null")
        .env_clear()
        .env("PG_DATABASE", "from_env")
        .assert()
        .failure()
        .stdout(predicate::str::contains(
            "Connecting to database 'from_env'",
        ));
}

#[test]
fn test_dsn_ignored_params_warned_about() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--dsn")
        .arg("postgres://alice@127.0.0.1:1/db?application_name=zzz")
        .arg("--log-file")
        .arg("/dev/null")
        .env_clear()
        .assert()
        .failure()
        .stdout(predicate::str::contains("application_name"))
        .stdout(predicate::str::contains("Ignoring connection string"));
}

#[test]
fn test_help_contains_dsn() {
    cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--dsn"));
}

#[test]
fn test_config_file_with_dsn_key() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f,
        r#"
schema = "public"
dsn = "postgres://alice@db.host:5433/mydb"
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path())
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_config_file_dsn_env_interpolation() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f,
        r#"
schema = "public"
dsn = "${{MY_TEST_DSN}}"
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path())
        .env_clear()
        .env("MY_TEST_DSN", "postgres://alice@db.host/mydb")
        .assert()
        .code(predicate::ne(2));
}

// ── Replication-lag gating (--max-replica-lag-seconds) ────────────────────────

#[test]
fn test_max_replica_lag_seconds_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--max-replica-lag-seconds")
        .arg("30")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_max_replica_lag_seconds_fractional_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--max-replica-lag-seconds")
        .arg("0.5")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_max_replica_lag_seconds_zero_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--max-replica-lag-seconds")
        .arg("0")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_max_replica_lag_seconds_not_a_number_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--max-replica-lag-seconds")
        .arg("soon")
        .env_clear()
        .assert()
        .failure()
        .code(2);
}

#[test]
fn test_max_replica_lag_wait_seconds_zero_accepted() {
    // 0 is a real setting: never maintain while lagging, never sleep.
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--max-replica-lag-seconds")
        .arg("30")
        .arg("--max-replica-lag-wait-seconds")
        .arg("0")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_replica_lag_flags_absent_by_default() {
    // No gating flags means no replication behavior at all.
    cmd()
        .arg("--schema")
        .arg("public")
        .env_clear()
        .assert()
        .stderr(predicate::str::contains("replica").not());
}

#[test]
fn test_help_contains_replica_lag_flags() {
    cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--max-replica-lag-seconds"))
        .stdout(predicate::str::contains("--max-replica-lag-wait-seconds"));
}

// ── Explicit table list (--also-tables) ───────────────────────────────────────

#[test]
fn test_also_tables_qualified_accepted() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--also-tables")
        .arg("public.orders,public.customers")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_also_tables_bare_name_rejected_by_name() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--also-tables")
        .arg("orders")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("orders"))
        .stderr(predicate::str::contains("schema-qualified"));
}

#[test]
fn test_also_tables_mixed_list_rejects_the_bare_entry() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--also-tables")
        .arg("public.orders,customers")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("customers"));
}

#[test]
fn test_also_tables_too_many_dots_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("never-vacuumed")
        .arg("--also-tables")
        .arg("a.b.c")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("more than one"));
}

#[test]
fn test_also_tables_validated_before_connecting() {
    // A typo must fail immediately, not after a connection attempt.
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--also-tables")
        .arg("orders")
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("Failed to connect").not());
}

#[test]
fn test_also_tables_composes_with_mode() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--mode")
        .arg("prevent-bloat")
        .arg("--also-tables")
        .arg("public.orders")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_help_contains_also_tables() {
    cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--also-tables"));
}

#[test]
fn test_config_file_with_new_feature_keys() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f,
        r#"
schema = "public"
max-replica-lag-seconds = 30.0
max-replica-lag-wait-seconds = 120
also-tables = ["public.orders", "public.customers"]
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path())
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_config_file_rejects_unqualified_also_table() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f,
        r#"
schema = "public"
mode = ["never-vacuumed"]
also-tables = ["orders"]
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path())
        .env_clear()
        .assert()
        .failure()
        .stderr(predicate::str::contains("schema-qualified"));
}

// ── Xmin horizon check ─────────────────────────────────────────────────────────

#[test]
fn test_skip_xmin_horizon_check_flag() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--skip-xmin-horizon-check")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_xmin_horizon_warn_age_valid() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--xmin-horizon-warn-age")
        .arg("500000")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_xmin_horizon_warn_age_zero() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--xmin-horizon-warn-age")
        .arg("0")
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

#[test]
fn test_xmin_horizon_warn_age_negative_rejected() {
    cmd()
        .arg("--schema")
        .arg("public")
        .arg("--xmin-horizon-warn-age")
        .arg("-1")
        .env_clear()
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("unexpected argument")
                .or(predicate::str::contains("must be >= 0")),
        );
}

#[test]
fn test_xmin_horizon_check_in_config_file() {
    let mut f = Builder::new().suffix(".toml").tempfile().unwrap();
    writeln!(
        f,
        r#"
schema = "public"
skip-xmin-horizon-check = false
xmin-horizon-warn-age = 1000000
"#
    )
    .unwrap();

    cmd()
        .arg("--config")
        .arg(f.path())
        .env_clear()
        .assert()
        .code(predicate::ne(2));
}

// ── Documentation drift guard ───────────────────────────────────────────────

#[test]
fn every_long_option_is_documented() {
    let output = Command::cargo_bin("pg-maintainer")
        .unwrap()
        .arg("--help")
        .output()
        .unwrap();
    let help = String::from_utf8(output.stdout).unwrap();
    let readme = include_str!("../README.md");
    let example = include_str!("../config.example.toml");

    let options: std::collections::BTreeSet<&str> = help
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .filter_map(|word| word.strip_prefix("--"))
        .filter(|name| !name.is_empty())
        .collect();
    assert!(options.contains("mode"), "could not parse --help output");

    let mut missing = Vec::new();
    for name in options {
        // Match the whole name, so `--ssl` is not satisfied by `--sslmode`.
        if !readme.contains(&format!("| `--{name}` |")) {
            missing.push(format!("README.md CLI reference: --{name}"));
        }
        let has_key = example.lines().any(|line| {
            line.trim_start_matches(['#', ' '])
                .strip_prefix(name)
                .is_some_and(|rest| rest.trim_start().starts_with('='))
        });
        if !["help", "version", "config"].contains(&name) && !has_key {
            missing.push(format!("config.example.toml: {name}"));
        }
    }
    assert!(missing.is_empty(), "undocumented options: {missing:#?}");
}

// ── Autovacuum-disabled report ──────────────────────────────────────────────

#[test]
fn test_skip_autovacuum_disabled_check_flag_is_accepted() {
    Command::cargo_bin("pg-maintainer")
        .unwrap()
        .args(["--skip-autovacuum-disabled-check", "--help"])
        .assert()
        .success();
}

// ── Run deadline ────────────────────────────────────────────────────────────

#[test]
fn test_invalid_deadline_values_are_usage_errors() {
    for args in [
        ["--max-runtime-minutes", "0"],
        ["--max-runtime-minutes", "1441"],
        ["--stop-at", "25:00"],
        ["--stop-at", "2000-01-01T00:00:00Z"],
    ] {
        Command::cargo_bin("pg-maintainer")
            .unwrap()
            .args(["--schema", "public", "--mode", "prevent-bloat"])
            .args(args)
            .assert()
            .code(2);
    }
}

#[test]
fn test_hard_deadline_rejects_shutdown_mode_finish() {
    Command::cargo_bin("pg-maintainer")
        .unwrap()
        .args(["--schema", "public", "--mode", "prevent-bloat"])
        .args(["--deadline-mode", "hard", "--shutdown-mode", "finish"])
        .assert()
        .code(2);
}
