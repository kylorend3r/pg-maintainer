use anyhow::{Context, Result};
use clap::{CommandFactory, Parser};
use pg_maintainer::config::{
    DEFAULT_BLOAT_THRESHOLD_PCT, DEFAULT_CONNECT_TIMEOUT_SECONDS, DEFAULT_MAINTENANCE_WORK_MEM_GB,
    DEFAULT_REPLICA_LAG_WAIT_SECONDS, DEFAULT_WRAPAROUND_MIN_AGE, LOGBOOK_SCHEMA_NAME,
};
use pg_maintainer::connection::{self, ConnectionConfig};
use pg_maintainer::deadline::{self, DeadlineMode};
use pg_maintainer::logging::{LogLevel, Logger};
use pg_maintainer::operations;
use pg_maintainer::policy::PolicyMode;
use pg_maintainer::types::{LogFormat, LogRotation, Mode, OrderBy, ShutdownMode, SslMode};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;

// ─── CLI args ─────────────────────────────────────────────────────────────────

#[derive(Parser, Debug)]
#[command(
    author,
    version,
    about = "pg-maintainer — PostgreSQL table maintenance: vacuum, analyze, and anti-wraparound freeze",
    long_about = None
)]
struct Args {
    /// Full connection string: a postgres:// URI or a libpq keyword string.
    /// Individual connection flags override the matching DSN component.
    #[arg(
        long,
        value_name = "URI",
        help = "Connection string (postgres:// URI or libpq keyword string), or PG_DSN env var"
    )]
    dsn: Option<String>,

    /// PostgreSQL host (or PG_HOST env var)
    #[arg(short = 'H', long)]
    host: Option<String>,

    /// PostgreSQL port (or PG_PORT env var)
    #[arg(short, long)]
    port: Option<u16>,

    /// Database name (or PG_DATABASE env var)
    #[arg(short, long)]
    database: Option<String>,

    /// PostgreSQL username (or PG_USER env var)
    #[arg(short = 'U', long)]
    username: Option<String>,

    /// Password (prefer PG_PASSWORD env var — CLI value is visible in process lists)
    #[arg(
        short = 'P',
        long,
        help = "Password. INSECURE: prefer PG_PASSWORD env var."
    )]
    password: Option<String>,

    /// Comma-separated schema names to maintain
    #[arg(
        short = 's',
        long,
        help = "Comma-separated schema names. Mutually exclusive with --discover-all-schemas."
    )]
    schema: Option<String>,

    /// Discover and maintain all user schemas (excludes system schemas)
    #[arg(long, default_value = "false")]
    discover_all_schemas: bool,

    /// Limit all phases to a single table name.
    /// The table must exist in at least one of the specified schemas.
    #[arg(short = 't', long, help = "Limit maintenance to a single table name")]
    table: Option<String>,

    /// Show what would be done without executing any maintenance commands
    #[arg(short = 'f', long, default_value = "false")]
    dry_run: bool,

    // ── Mode selection ───────────────────────────────────────────────────────
    /// Comma-separated modes to run: never-vacuumed, never-analyzed, prevent-wraparound, prevent-bloat,
    /// needs-vacuum, vacuum-overdue, analyze-overdue.
    /// Required (via this flag or the `mode` key in a TOML config file) — every mode is opt-in, none run by default.
    #[arg(
        long,
        value_delimiter = ',',
        help = "Modes to run (required): never-vacuumed, never-analyzed, prevent-wraparound, prevent-bloat, needs-vacuum, vacuum-overdue, analyze-overdue"
    )]
    mode: Option<Vec<String>>,

    /// Terminate a conflicting manual VACUUM before starting (autovacuum workers are always terminated automatically).
    #[arg(long, default_value = "false")]
    force: bool,

    /// Never terminate a conflicting VACUUM (autovacuum or manual); always skip the table instead.
    /// Overrides --force. Mutually exclusive with --force.
    #[arg(long, default_value = "false")]
    skip_active_vacuum: bool,

    /// Cap each mode to its top N candidate tables (default: no limit).
    #[arg(long, help = "Limit each mode to top N tables (default: unlimited)")]
    limit: Option<i64>,

    /// Candidate priority order within each phase's already-qualified rows.
    /// Omit to keep each phase's own severity-based ordering (default).
    #[arg(
        long,
        value_parser = clap::value_parser!(OrderBy),
        help = "Candidate order within each phase: size, last-maintained (default: severity-based)"
    )]
    order_by: Option<OrderBy>,

    // ── Overdue maintenance (opt-in) ──────────────────────────────────────────
    /// VACUUM tables not vacuumed (manual or auto) in this many days. Opt-in: requires --mode includes vacuum-overdue.
    #[arg(
        long,
        value_name = "DAYS",
        help = "vacuum-overdue mode: VACUUM tables not vacuumed in this many days"
    )]
    vacuum_older_than_days: Option<i64>,

    /// ANALYZE tables not analyzed (manual or auto) in this many days. Opt-in: requires --mode includes analyze-overdue.
    #[arg(
        long,
        value_name = "DAYS",
        help = "analyze-overdue mode: ANALYZE tables not analyzed in this many days"
    )]
    analyze_older_than_days: Option<i64>,

    // ── Bloat tuning ─────────────────────────────────────────────────────────
    /// Bloat threshold percentage (default: 80.0). Tables with dead tuple ratio
    /// exceeding this percentage are considered bloat candidates.
    #[arg(long, default_value_t = DEFAULT_BLOAT_THRESHOLD_PCT)]
    bloat_threshold_pct: f64,

    // ── Needs-vacuum tuning ──────────────────────────────────────────────────
    /// Flat dead-tuple floor before a table is considered for vacuuming.
    /// Defaults to the connected server's autovacuum_vacuum_threshold if omitted.
    #[arg(
        long,
        help = "Dead-tuple floor for needs-vacuum (default: read from server's autovacuum_vacuum_threshold)"
    )]
    vacuum_threshold: Option<i64>,

    /// Scale factor applied to live row count when computing the vacuum threshold.
    /// Defaults to the connected server's autovacuum_vacuum_scale_factor if omitted.
    #[arg(
        long,
        help = "Scale factor for needs-vacuum (default: read from server's autovacuum_vacuum_scale_factor)"
    )]
    vacuum_scale_factor: Option<f64>,

    // ── Size filtering ───────────────────────────────────────────────────────
    /// Minimum table size in GB. Tables smaller than this are excluded.
    #[arg(
        long,
        value_name = "GB",
        help = "Minimum table size in GB (default: 0, no floor)"
    )]
    min_table_size_gb: Option<f64>,

    /// Maximum table size in GB. Tables larger than this are excluded.
    #[arg(
        long,
        value_name = "GB",
        help = "Maximum table size in GB (default: none, no ceiling)"
    )]
    max_table_size_gb: Option<f64>,

    // ── Freeze tuning ────────────────────────────────────────────────────────
    /// Minimum XID age to flag a table as a wraparound candidate.
    /// Defaults to autovacuum_freeze_max_age (200 000 000).
    /// Ignored when --wraparound-pct is set.
    #[arg(
        long,
        default_value_t = DEFAULT_WRAPAROUND_MIN_AGE,
        help = "Minimum XID age threshold for wraparound candidates (default: 200000000)"
    )]
    wraparound_min_age: i64,

    /// Flag tables that have consumed this percentage of autovacuum_freeze_max_age.
    /// Overrides --wraparound-min-age when set. Example: 75 flags tables at 75% toward wraparound.
    #[arg(
        long,
        value_name = "PCT",
        help = "Wraparound threshold as % of autovacuum_freeze_max_age (0–100). Overrides --wraparound-min-age."
    )]
    wraparound_pct: Option<f64>,

    // ── Maintenance memory ───────────────────────────────────────────────────
    /// maintenance_work_mem in GB for this session (default: 1, max: 32)
    #[arg(short = 'w', long, default_value_t = DEFAULT_MAINTENANCE_WORK_MEM_GB)]
    maintenance_work_mem_gb: u64,

    // ── I/O throttling ───────────────────────────────────────────────────────
    /// vacuum_cost_delay in milliseconds (0–100) for this session.
    /// Throttles VACUUM and ANALYZE I/O so maintenance competes less with production
    /// traffic. 0 explicitly disables throttling. Default: leave the server's value alone.
    #[arg(
        long,
        value_name = "MS",
        help = "Session vacuum_cost_delay in ms (0-100). Throttles VACUUM/ANALYZE I/O."
    )]
    vacuum_cost_delay_ms: Option<f64>,

    /// vacuum_cost_limit (1–10000) for this session — the cost budget spent before
    /// each --vacuum-cost-delay-ms sleep. Default: leave the server's value alone.
    #[arg(
        long,
        value_name = "N",
        help = "Session vacuum_cost_limit (1-10000). Cost budget between delays."
    )]
    vacuum_cost_limit: Option<i32>,

    /// Preset for conservative background maintenance: vacuum_cost_delay 10ms,
    /// vacuum_cost_limit 200. Explicit --vacuum-cost-delay-ms/--vacuum-cost-limit values win.
    #[arg(
        long,
        default_value = "false",
        help = "Throttle preset: vacuum_cost_delay 10ms, vacuum_cost_limit 200"
    )]
    gentle: bool,

    // ── Lock timeout and retry ───────────────────────────────────────────────
    /// Session lock_timeout in milliseconds. A table whose lock can't be acquired
    /// within it is skipped (or retried, see --lock-timeout-retries). 0 is rejected
    /// because PostgreSQL treats it as "wait forever".
    #[arg(
        long,
        value_name = "MS",
        default_value_t = pg_maintainer::config::DEFAULT_LOCK_TIMEOUT_MS,
        help = "Session lock_timeout in milliseconds, 1-60000 (default: 10)"
    )]
    lock_timeout_ms: u64,

    /// Retry a table's VACUUM/ANALYZE up to N times if it can't acquire its lock
    /// within lock_timeout, instead of skipping it immediately. 0 (default)
    /// keeps the original fail-fast behavior.
    #[arg(
        long,
        value_name = "N",
        default_value_t = pg_maintainer::config::DEFAULT_LOCK_TIMEOUT_RETRIES,
        help = "Retry a table up to N times on lock_timeout before skipping it (default: 0)"
    )]
    lock_timeout_retries: u32,

    /// Delay before the first retry; doubles after each subsequent retry.
    #[arg(
        long,
        value_name = "MS",
        default_value_t = pg_maintainer::config::DEFAULT_LOCK_TIMEOUT_RETRY_DELAY_MS,
        help = "Delay before retrying after lock_timeout; doubles each retry (default: 50ms)"
    )]
    lock_timeout_retry_delay_ms: u64,

    // ── Shutdown ─────────────────────────────────────────────────────────────
    /// What to do with the running statement on SIGTERM/SIGINT: finish (let it
    /// complete), cancel (pg_cancel_backend, then pg_terminate_backend after the
    /// grace period) or terminate (pg_terminate_backend immediately).
    #[arg(
        long,
        value_name = "MODE",
        default_value = "cancel",
        value_parser = clap::value_parser!(ShutdownMode),
        help = "On SIGTERM/SIGINT: finish | cancel | terminate the running statement (default: cancel)"
    )]
    shutdown_mode: ShutdownMode,

    /// Seconds to wait after pg_cancel_backend before pg_terminate_backend.
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = pg_maintainer::config::DEFAULT_SHUTDOWN_GRACE_SECONDS,
        help = "Seconds between cancel and terminate on shutdown, 1-300 (default: 10)"
    )]
    shutdown_grace_seconds: u64,

    // ── Run deadline ─────────────────────────────────────────────────────────
    /// Stop starting new tables this many minutes after launch (1-1440).
    #[arg(
        long,
        value_name = "N",
        help = "Start no new table after N minutes, 1-1440 (default: no limit)"
    )]
    max_runtime_minutes: Option<u64>,

    /// Stop starting new tables at HH:MM (next occurrence, host local time) or
    /// at an RFC 3339 timestamp.
    #[arg(
        long,
        value_name = "TIME",
        help = "Start no new table after TIME: HH:MM (local) or RFC 3339"
    )]
    stop_at: Option<String>,

    /// soft: let the running statement finish. hard: stop it at the deadline the
    /// way --shutdown-mode stops it on a signal.
    #[arg(
        long,
        value_enum,
        help = "At the deadline: soft (finish the statement) | hard (stop it) (default: soft)"
    )]
    deadline_mode: Option<DeadlineMode>,

    /// Exit with code 4 if the deadline left work undone (default: exit 0).
    #[arg(
        long,
        help = "Exit 4 if the deadline left work undone (default: exit 0)"
    )]
    fail_on_deadline: bool,

    // ── Replication lag ──────────────────────────────────────────────────────
    /// Hold maintenance on each table while any standby's replay lag exceeds this
    /// many seconds. Omit to disable lag gating entirely.
    #[arg(
        long,
        value_name = "SECONDS",
        help = "Wait before each table while replica replay lag exceeds this (default: no gating)"
    )]
    max_replica_lag_seconds: Option<f64>,

    /// How long to wait for lag to recover before skipping a table. 0 skips immediately.
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = DEFAULT_REPLICA_LAG_WAIT_SECONDS,
        help = "Max wait per table for replica lag to recover; 0 = skip immediately"
    )]
    max_replica_lag_wait_seconds: u64,

    // ── Vacuum-horizon check ──────────────────────────────────────────────────
    /// Disable the pre-flight vacuum-horizon check (which diagnoses what's holding
    /// back the xmin frontier, if anything). Useful on roles without pg_read_all_stats.
    #[arg(
        long,
        help = "Skip the vacuum-horizon diagnostic (default: run the check)"
    )]
    skip_xmin_horizon_check: bool,

    /// XID age above which to emit a warning about horizon blockers. Below this
    /// threshold, the horizon status is logged at INFO level instead of WARNING.
    #[arg(
        long,
        value_name = "XIDS",
        default_value_t = pg_maintainer::config::DEFAULT_XMIN_HORIZON_WARN_AGE,
        help = "Warn if horizon blockers have exceeded this XID age (default: 1M XIDs)"
    )]
    xmin_horizon_warn_age: i64,

    // ── Autovacuum-disabled inventory ────────────────────────────────────────
    /// Disable the pre-flight list of tables with autovacuum disabled. It runs
    /// for needs-vacuum, prevent-bloat and prevent-wraparound.
    #[arg(long, help = "Skip the report of tables with autovacuum disabled")]
    skip_autovacuum_disabled_check: bool,

    // ── Table policy ─────────────────────────────────────────────────────────
    /// Per-table skip/priority from maintainer_logbook.table_policy: off, read
    /// (log decisions only) or enforce.
    #[arg(
        long,
        value_enum,
        help = "Per-table policy: off | read | enforce (default: off)"
    )]
    policy_mode: Option<PolicyMode>,

    /// A policy skip lapses this many days after its row was created.
    #[arg(
        long,
        value_name = "DAYS",
        help = "Longest a policy row can skip a table, in days (default: 14)"
    )]
    policy_max_skip_days: Option<i32>,

    /// Let policy rows be more aggressive than the run's own settings.
    #[arg(long, help = "Allow policy rows to be more aggressive than the run")]
    policy_allow_escalation: bool,

    // ── Explicit table list ──────────────────────────────────────────────────
    /// Schema-qualified tables to VACUUM (ANALYZE) after the selected modes finish,
    /// in addition to them. Unconditional: no discovery criteria apply.
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "SCHEMA.TABLE,...",
        help = "Also VACUUM (ANALYZE) these schema-qualified tables after the selected modes"
    )]
    also_tables: Option<Vec<String>>,

    // ── SSL ──────────────────────────────────────────────────────────────────
    #[arg(long, default_value = "disable", value_parser = clap::value_parser!(SslMode))]
    sslmode: SslMode,

    #[arg(long, help = "Path to CA certificate (.pem) for SSL")]
    ssl_ca_cert: Option<String>,

    #[arg(
        long,
        help = "Path to client certificate (.pem). Requires --ssl-client-key."
    )]
    ssl_client_cert: Option<String>,

    #[arg(
        long,
        help = "Path to client private key (.pem). Requires --ssl-client-cert."
    )]
    ssl_client_key: Option<String>,

    // ── Logging ──────────────────────────────────────────────────────────────
    #[arg(short = 'l', long, default_value = "maintainer.log")]
    log_file: String,

    #[arg(long, default_value = "text", value_parser = clap::value_parser!(LogFormat))]
    log_format: LogFormat,

    /// Rotate the log file daily by embedding the UTC date in its filename
    /// (e.g. maintainer.log -> maintainer-2026-09-13.log). pg-maintainer never
    /// deletes old dated files; use logrotate or a cleanup cron for retention.
    #[arg(long, default_value = "none", value_parser = clap::value_parser!(LogRotation))]
    log_rotation: LogRotation,

    /// Suppress terminal output; all logs still go to the log file
    #[arg(long, default_value = "false")]
    silence_mode: bool,

    // ── Timeouts ─────────────────────────────────────────────────────────────
    /// Statement timeout in seconds for each VACUUM/ANALYZE operation (default: 0 = unbounded).
    /// Set this for unattended runs to prevent VACUUM from running indefinitely if it gets stuck.
    #[arg(long, default_value = "0")]
    statement_timeout_seconds: u64,

    /// TCP connection timeout in seconds (default: 10).
    /// A network partition can hang startup for the OS default; this bounds that.
    #[arg(long, default_value_t = DEFAULT_CONNECT_TIMEOUT_SECONDS)]
    connect_timeout_seconds: u64,

    // ── VACUUM options ──────────────────────────────────────────────────────────
    /// Add TRUNCATE to VACUUM commands (default: true, matches PostgreSQL default).
    /// Pass --vacuum-truncate false to disable and avoid the ACCESS EXCLUSIVE lock
    /// truncation requires.
    #[arg(long, default_value = "true", action = clap::ArgAction::Set)]
    vacuum_truncate: bool,

    /// Add DISABLE_PAGE_SKIPPING to VACUUM commands (default: false).
    /// Forces a full scan even of all-visible pages.
    #[arg(long, default_value = "false")]
    vacuum_disable_page_skipping: bool,

    /// Add SKIP_LOCKED to VACUUM commands (default: false).
    /// Skip a table instead of waiting if a conflicting lock is held.
    #[arg(long, default_value = "false")]
    vacuum_skip_locked: bool,

    /// Add INDEX_CLEANUP to VACUUM commands: true forces index cleanup on, false
    /// forces it off (default: omitted — PostgreSQL decides via its own AUTO
    /// heuristic). When explicitly set, this also overrides wraparound/freeze
    /// mode's normal INDEX_CLEANUP FALSE.
    #[arg(long, action = clap::ArgAction::Set)]
    vacuum_index_cleanup: Option<bool>,

    /// Add PARALLEL n to every VACUUM (0 disables parallel index vacuuming).
    /// Default: omitted — PostgreSQL decides, up to the session's
    /// max_parallel_maintenance_workers. Only the index vacuum/cleanup phases
    /// are parallelized, and the helper count is bounded by the number of
    /// eligible indexes minus one.
    #[arg(
        long,
        value_name = "N",
        help = "Add PARALLEL N to VACUUM, 0-1024 (default: omitted)"
    )]
    vacuum_parallel: Option<u32>,

    // ── Config file ──────────────────────────────────────────────────────────
    /// Path to a TOML configuration file. CLI arguments take precedence.
    #[arg(short = 'C', long, value_name = "FILE")]
    config: Option<String>,
}

// ─── TOML config ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
struct Config {
    dsn: Option<String>,
    host: Option<String>,
    port: Option<u16>,
    database: Option<String>,
    username: Option<String>,
    password: Option<String>,
    schema: Option<String>,
    discover_all_schemas: Option<bool>,
    table: Option<String>,
    dry_run: Option<bool>,
    mode: Option<Vec<String>>,
    force: Option<bool>,
    skip_active_vacuum: Option<bool>,
    limit: Option<i64>,
    order_by: Option<String>,
    vacuum_older_than_days: Option<i64>,
    analyze_older_than_days: Option<i64>,
    bloat_threshold_pct: Option<f64>,
    vacuum_threshold: Option<i64>,
    vacuum_scale_factor: Option<f64>,
    min_table_size_gb: Option<f64>,
    max_table_size_gb: Option<f64>,
    wraparound_min_age: Option<i64>,
    wraparound_pct: Option<f64>,
    maintenance_work_mem_gb: Option<u64>,
    vacuum_cost_delay_ms: Option<f64>,
    vacuum_cost_limit: Option<i32>,
    gentle: Option<bool>,
    lock_timeout_ms: Option<u64>,
    lock_timeout_retries: Option<u32>,
    lock_timeout_retry_delay_ms: Option<u64>,
    shutdown_mode: Option<String>,
    shutdown_grace_seconds: Option<u64>,
    max_runtime_minutes: Option<u64>,
    stop_at: Option<String>,
    fail_on_deadline: Option<bool>,
    deadline_mode: Option<DeadlineMode>,
    max_replica_lag_seconds: Option<f64>,
    max_replica_lag_wait_seconds: Option<u64>,
    skip_xmin_horizon_check: Option<bool>,
    xmin_horizon_warn_age: Option<i64>,
    policy_mode: Option<PolicyMode>,
    policy_max_skip_days: Option<i32>,
    policy_allow_escalation: Option<bool>,
    skip_autovacuum_disabled_check: Option<bool>,
    also_tables: Option<Vec<String>>,
    sslmode: Option<String>,
    ssl_ca_cert: Option<String>,
    ssl_client_cert: Option<String>,
    ssl_client_key: Option<String>,
    log_file: Option<String>,
    log_format: Option<String>,
    log_rotation: Option<String>,
    silence_mode: Option<bool>,
    statement_timeout_seconds: Option<u64>,
    connect_timeout_seconds: Option<u64>,
    vacuum_truncate: Option<bool>,
    vacuum_disable_page_skipping: Option<bool>,
    vacuum_skip_locked: Option<bool>,
    vacuum_index_cleanup: Option<bool>,
    vacuum_parallel: Option<u32>,
}

fn resolve_env_interpolation(value: Option<String>) -> Option<String> {
    value.and_then(|v| {
        if let Some(var_name) = v.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
            std::env::var(var_name).ok()
        } else {
            Some(v)
        }
    })
}

fn load_config_file(path: &str) -> Result<Config> {
    let file_path = Path::new(path);
    if !file_path.exists() {
        return Err(anyhow::anyhow!("Configuration file not found: {path}"));
    }
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read configuration file: {path}"))?;
    let mut cfg = toml::from_str::<Config>(&content)
        .with_context(|| format!("Failed to parse TOML configuration file: {path}"))?;
    cfg.password = resolve_env_interpolation(cfg.password);
    cfg.dsn = resolve_env_interpolation(cfg.dsn);
    Ok(cfg)
}

/// Merge TOML config into args. CLI args always win (only fill in unset fields).
fn merge_config(file: Config, mut args: Args) -> Args {
    if args.dsn.is_none() {
        args.dsn = file.dsn;
    }
    if args.host.is_none() {
        args.host = file.host;
    }
    if args.port.is_none() {
        args.port = file.port;
    }
    if args.database.is_none() {
        args.database = file.database;
    }
    if args.username.is_none() {
        args.username = file.username;
    }
    if args.password.is_none() {
        args.password = file.password;
    }
    if args.schema.is_none() {
        args.schema = file.schema;
    }

    if !args.discover_all_schemas {
        args.discover_all_schemas = file.discover_all_schemas.unwrap_or(false);
    }
    if args.table.is_none() {
        args.table = file.table;
    }
    if !args.dry_run {
        args.dry_run = file.dry_run.unwrap_or(false);
    }
    if args.mode.is_none() {
        args.mode = file.mode;
    }
    if !args.force {
        args.force = file.force.unwrap_or(false);
    }
    if !args.skip_active_vacuum {
        args.skip_active_vacuum = file.skip_active_vacuum.unwrap_or(false);
    }
    if args.limit.is_none() {
        args.limit = file.limit;
    }
    if args.order_by.is_none()
        && let Some(ref ob) = file.order_by
        && let Ok(v) = ob.parse::<OrderBy>()
    {
        args.order_by = Some(v);
    }
    if args.vacuum_older_than_days.is_none() {
        args.vacuum_older_than_days = file.vacuum_older_than_days;
    }
    if args.analyze_older_than_days.is_none() {
        args.analyze_older_than_days = file.analyze_older_than_days;
    }

    if args.bloat_threshold_pct == DEFAULT_BLOAT_THRESHOLD_PCT
        && let Some(v) = file.bloat_threshold_pct
    {
        args.bloat_threshold_pct = v;
    }
    if args.vacuum_threshold.is_none() {
        args.vacuum_threshold = file.vacuum_threshold;
    }
    if args.vacuum_scale_factor.is_none() {
        args.vacuum_scale_factor = file.vacuum_scale_factor;
    }
    if args.min_table_size_gb.is_none() {
        args.min_table_size_gb = file.min_table_size_gb;
    }
    if args.max_table_size_gb.is_none() {
        args.max_table_size_gb = file.max_table_size_gb;
    }

    if args.wraparound_min_age == DEFAULT_WRAPAROUND_MIN_AGE
        && let Some(v) = file.wraparound_min_age
    {
        args.wraparound_min_age = v;
    }
    if args.wraparound_pct.is_none() {
        args.wraparound_pct = file.wraparound_pct;
    }
    if args.maintenance_work_mem_gb == DEFAULT_MAINTENANCE_WORK_MEM_GB
        && let Some(v) = file.maintenance_work_mem_gb
    {
        args.maintenance_work_mem_gb = v;
    }

    if args.vacuum_cost_delay_ms.is_none() {
        args.vacuum_cost_delay_ms = file.vacuum_cost_delay_ms;
    }
    if args.vacuum_cost_limit.is_none() {
        args.vacuum_cost_limit = file.vacuum_cost_limit;
    }
    if !args.gentle {
        args.gentle = file.gentle.unwrap_or(false);
    }

    if args.lock_timeout_ms == pg_maintainer::config::DEFAULT_LOCK_TIMEOUT_MS
        && let Some(v) = file.lock_timeout_ms
    {
        args.lock_timeout_ms = v;
    }
    if args.lock_timeout_retries == pg_maintainer::config::DEFAULT_LOCK_TIMEOUT_RETRIES
        && let Some(v) = file.lock_timeout_retries
    {
        args.lock_timeout_retries = v;
    }
    if args.lock_timeout_retry_delay_ms
        == pg_maintainer::config::DEFAULT_LOCK_TIMEOUT_RETRY_DELAY_MS
        && let Some(v) = file.lock_timeout_retry_delay_ms
    {
        args.lock_timeout_retry_delay_ms = v;
    }

    if args.shutdown_mode == ShutdownMode::default()
        && let Some(ref m) = file.shutdown_mode
        && let Ok(mode) = m.parse::<ShutdownMode>()
    {
        args.shutdown_mode = mode;
    }
    if args.shutdown_grace_seconds == pg_maintainer::config::DEFAULT_SHUTDOWN_GRACE_SECONDS
        && let Some(v) = file.shutdown_grace_seconds
    {
        args.shutdown_grace_seconds = v;
    }

    if args.max_runtime_minutes.is_none() {
        args.max_runtime_minutes = file.max_runtime_minutes;
    }
    if args.stop_at.is_none() {
        args.stop_at = file.stop_at;
    }
    if args.deadline_mode.is_none() {
        args.deadline_mode = file.deadline_mode;
    }
    if !args.fail_on_deadline {
        args.fail_on_deadline = file.fail_on_deadline.unwrap_or(false);
    }

    if args.max_replica_lag_seconds.is_none() {
        args.max_replica_lag_seconds = file.max_replica_lag_seconds;
    }
    if args.max_replica_lag_wait_seconds == DEFAULT_REPLICA_LAG_WAIT_SECONDS
        && let Some(v) = file.max_replica_lag_wait_seconds
    {
        args.max_replica_lag_wait_seconds = v;
    }
    if !args.skip_xmin_horizon_check {
        args.skip_xmin_horizon_check = file.skip_xmin_horizon_check.unwrap_or(false);
    }
    if args.xmin_horizon_warn_age == pg_maintainer::config::DEFAULT_XMIN_HORIZON_WARN_AGE
        && let Some(v) = file.xmin_horizon_warn_age
    {
        args.xmin_horizon_warn_age = v;
    }
    if !args.skip_autovacuum_disabled_check {
        args.skip_autovacuum_disabled_check = file.skip_autovacuum_disabled_check.unwrap_or(false);
    }
    if !args.policy_allow_escalation {
        args.policy_allow_escalation = file.policy_allow_escalation.unwrap_or(false);
    }
    if args.policy_mode.is_none() {
        args.policy_mode = file.policy_mode;
    }
    if args.policy_max_skip_days.is_none() {
        args.policy_max_skip_days = file.policy_max_skip_days;
    }
    if args.also_tables.is_none() {
        args.also_tables = file.also_tables;
    }

    if args.sslmode == SslMode::Disable
        && let Some(ref s) = file.sslmode
        && let Ok(m) = s.parse::<SslMode>()
    {
        args.sslmode = m;
    }
    if args.ssl_ca_cert.is_none() {
        args.ssl_ca_cert = file.ssl_ca_cert;
    }
    if args.ssl_client_cert.is_none() {
        args.ssl_client_cert = file.ssl_client_cert;
    }
    if args.ssl_client_key.is_none() {
        args.ssl_client_key = file.ssl_client_key;
    }

    if args.log_file == "maintainer.log"
        && let Some(lf) = file.log_file
    {
        args.log_file = lf;
    }
    if args.log_format == LogFormat::Text
        && let Some(ref lf) = file.log_format
        && let Ok(f) = lf.parse::<LogFormat>()
    {
        args.log_format = f;
    }
    if args.log_rotation == LogRotation::None
        && let Some(ref lr) = file.log_rotation
        && let Ok(r) = lr.parse::<LogRotation>()
    {
        args.log_rotation = r;
    }
    if !args.silence_mode {
        args.silence_mode = file.silence_mode.unwrap_or(false);
    }

    if args.statement_timeout_seconds == 0
        && let Some(v) = file.statement_timeout_seconds
    {
        args.statement_timeout_seconds = v;
    }
    if args.connect_timeout_seconds == DEFAULT_CONNECT_TIMEOUT_SECONDS
        && let Some(v) = file.connect_timeout_seconds
    {
        args.connect_timeout_seconds = v;
    }

    if args.vacuum_truncate
        && let Some(v) = file.vacuum_truncate
    {
        args.vacuum_truncate = v;
    }
    if !args.vacuum_disable_page_skipping {
        args.vacuum_disable_page_skipping = file.vacuum_disable_page_skipping.unwrap_or(false);
    }
    if !args.vacuum_skip_locked {
        args.vacuum_skip_locked = file.vacuum_skip_locked.unwrap_or(false);
    }
    if args.vacuum_index_cleanup.is_none() {
        args.vacuum_index_cleanup = file.vacuum_index_cleanup;
    }
    if args.vacuum_parallel.is_none() {
        args.vacuum_parallel = file.vacuum_parallel;
    }

    args
}

// ─── DSN ─────────────────────────────────────────────────────────────────────

/// What applying a DSN produced, for logging and warnings once the logger exists.
#[derive(Default)]
struct DsnOutcome {
    /// The DSN with its password masked. Never hold the raw value here.
    redacted: Option<String>,
    ignored_params: Vec<String>,
    password_from_dsn: bool,
}

/// Fill connection fields that are still unset from a DSN.
///
/// Runs after `merge_config()`, so an individually-named setting from either the
/// command line or the config file always beats the same setting bundled inside a
/// DSN. The DSN in turn outranks the `PG_*` env vars, which
/// `ConnectionConfig::from_args()` consults for whatever is still `None`.
fn apply_dsn(mut args: Args) -> Result<(Args, DsnOutcome)> {
    let Some(raw) = pg_maintainer::dsn::resolve_dsn_source(args.dsn.clone())? else {
        return Ok((args, DsnOutcome::default()));
    };

    let parsed = pg_maintainer::dsn::parse(&raw)?;
    let mut outcome = DsnOutcome {
        redacted: Some(pg_maintainer::dsn::redact(&raw)),
        ignored_params: parsed.ignored_params.clone(),
        password_from_dsn: false,
    };

    if args.host.is_none() {
        args.host = parsed.host;
    }
    if args.port.is_none() {
        args.port = parsed.port;
    }
    if args.database.is_none() {
        args.database = parsed.database;
    }
    if args.username.is_none() {
        args.username = parsed.username;
    }
    if args.password.is_none()
        && let Some(pw) = parsed.password
    {
        args.password = Some(pw);
        outcome.password_from_dsn = true;
    }

    // sslmode and connect_timeout_seconds are not Option, so "unset" can only be
    // detected as "still at the clap default" — the same compromise merge_config()
    // makes for the TOML file.
    if args.sslmode == SslMode::Disable
        && let Some(mode) = parsed.sslmode
    {
        args.sslmode = mode;
    }
    if args.ssl_ca_cert.is_none() {
        args.ssl_ca_cert = parsed.ssl_ca_cert;
    }
    if args.ssl_client_cert.is_none() {
        args.ssl_client_cert = parsed.ssl_client_cert;
    }
    if args.ssl_client_key.is_none() {
        args.ssl_client_key = parsed.ssl_client_key;
    }
    if args.connect_timeout_seconds == DEFAULT_CONNECT_TIMEOUT_SECONDS
        && let Some(secs) = parsed.connect_timeout_seconds
    {
        args.connect_timeout_seconds = secs;
    }

    Ok((args, outcome))
}

/// Whether a SIGTERM/SIGINT arrived (a hard deadline also stops the run).
fn signalled() -> bool {
    pg_maintainer::shutdown::stop_reason() == Some(pg_maintainer::shutdown::StopReason::Signal)
}

/// Why a phase is not running.
fn skip_reason(enabled: bool, signalled: bool) -> &'static str {
    match (enabled, signalled) {
        (false, _) => "not in --mode",
        (true, true) => "shutdown requested",
        (true, false) => "deadline reached",
    }
}

/// Whether a selected phase may start. A phase held back by the deadline is
/// recorded; its discovery never runs, so no table count is known for it.
fn may_start<'a>(
    selected: bool,
    name: &'a str,
    signalled: bool,
    deadline_instant: Option<std::time::Instant>,
    logger: &Logger,
    not_started: &mut Vec<&'a str>,
) -> bool {
    if !selected || signalled {
        return false;
    }
    if deadline::passed(deadline_instant) {
        deadline::reach(logger, 0);
        not_started.push(name);
        return false;
    }
    true
}

// ─── Entry point ─────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(code) => std::process::ExitCode::from(code),
        Err(e) => {
            // A lost connection has already been logged once with full context.
            if !e
                .chain()
                .any(|c| c.is::<pg_maintainer::db_error::ConnectionLost>())
            {
                eprintln!("Error: {e:?}");
            }
            std::process::ExitCode::from(pg_maintainer::shutdown::exit_code(
                &e,
                pg_maintainer::shutdown::stop_reason()
                    == Some(pg_maintainer::shutdown::StopReason::Signal),
            ))
        }
    }
}

async fn run() -> Result<u8> {
    // The runtime budget counts from here, so connect and pre-flight are included.
    let launched = std::time::Instant::now();
    let launched_at = jiff::Zoned::now();
    let run_started_at = std::time::SystemTime::now();
    let mut args = Args::parse();

    if args.password.is_some() {
        eprintln!(
            "Warning: passing --password on the command line is insecure \
             (visible in process list and shell history). \
             Use the PG_PASSWORD environment variable instead."
        );
    }

    // Load and merge TOML config if provided
    if let Some(ref path) = args.config.clone() {
        let file_cfg = load_config_file(path).context("Failed to load configuration file")?;
        args = merge_config(file_cfg, args);
    }

    // Fill anything still unset from --dsn / PG_DSN. Runs after the config file so
    // that individually-named settings always beat DSN-bundled ones.
    let dsn_outcome;
    (args, dsn_outcome) = apply_dsn(args).context("Failed to apply connection string")?;

    if dsn_outcome.password_from_dsn {
        eprintln!(
            "Warning: the connection string contains a password, which is insecure \
             (visible in process list and shell history). \
             Use the PG_PASSWORD environment variable instead."
        );
    }

    let run_deadline = deadline::resolve(
        args.max_runtime_minutes,
        args.stop_at.as_deref(),
        &launched_at,
    )
    .unwrap_or_else(|message| {
        // Usage error: exit 2, like clap's own.
        Args::command()
            .error(clap::error::ErrorKind::ValueValidation, message)
            .exit()
    });
    let deadline_mode = args.deadline_mode.unwrap_or_default();
    if deadline_mode == DeadlineMode::Hard && args.shutdown_mode == ShutdownMode::Finish {
        Args::command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                "--deadline-mode hard cannot be used with --shutdown-mode finish",
            )
            .exit();
    }
    let deadline_instant = run_deadline.as_ref().map(|d| {
        let budget = d.at.timestamp().duration_since(launched_at.timestamp());
        launched + budget.unsigned_abs()
    });

    let policy_mode = args.policy_mode.unwrap_or_default();
    let policy_max_skip_days = args.policy_max_skip_days.unwrap_or(14);
    if policy_max_skip_days < 1 {
        Args::command()
            .error(
                clap::error::ErrorKind::ValueValidation,
                "--policy-max-skip-days must be at least 1",
            )
            .exit();
    }

    // Validate: need either --schema or --discover-all-schemas
    if args.schema.is_none() && !args.discover_all_schemas {
        return Err(anyhow::anyhow!(
            "Either --schema or --discover-all-schemas must be provided"
        ));
    }

    // Parse and validate modes
    let enabled_modes: HashSet<Mode> = if let Some(ref mode_strs) = args.mode {
        let mut modes = HashSet::new();
        for mode_str in mode_strs {
            let mode: Mode = mode_str
                .parse()
                .map_err(|e: String| anyhow::anyhow!("Invalid mode: {e}"))?;
            modes.insert(mode);
        }
        if modes.is_empty() {
            return Err(anyhow::anyhow!("--mode list cannot be empty"));
        }
        modes
    } else {
        return Err(anyhow::anyhow!(
            "--mode is required (e.g. --mode never-vacuumed,never-analyzed,prevent-wraparound,prevent-bloat); \
             every mode is opt-in and none run by default. Set it via --mode or the `mode` key in a TOML config file."
        ));
    };

    // Validate overdue maintenance modes and flags
    if enabled_modes.contains(&Mode::VacuumOverdue) {
        if args.vacuum_older_than_days.is_none() {
            return Err(anyhow::anyhow!(
                "--mode vacuum-overdue requires --vacuum-older-than-days"
            ));
        }
        if let Some(days) = args.vacuum_older_than_days
            && (days < 1 || days > i32::MAX as i64)
        {
            return Err(anyhow::anyhow!(
                "--vacuum-older-than-days ({days}) must be >= 1"
            ));
        }
    }
    if enabled_modes.contains(&Mode::AnalyzeOverdue) {
        if args.analyze_older_than_days.is_none() {
            return Err(anyhow::anyhow!(
                "--mode analyze-overdue requires --analyze-older-than-days"
            ));
        }
        if let Some(days) = args.analyze_older_than_days
            && (days < 1 || days > i32::MAX as i64)
        {
            return Err(anyhow::anyhow!(
                "--analyze-older-than-days ({days}) must be >= 1"
            ));
        }
    }

    // Validate --limit
    if let Some(limit) = args.limit
        && limit <= 0
    {
        return Err(anyhow::anyhow!("--limit ({limit}) must be > 0"));
    }

    // Validate --force and --skip-active-vacuum are mutually exclusive
    if args.force && args.skip_active_vacuum {
        return Err(anyhow::anyhow!(
            "--force and --skip-active-vacuum are mutually exclusive: choose one intent (terminate or skip)"
        ));
    }

    // Validate --vacuum-threshold and --vacuum-scale-factor
    if let Some(threshold) = args.vacuum_threshold
        && threshold < 0
    {
        return Err(anyhow::anyhow!(
            "--vacuum-threshold ({threshold}) must be >= 0"
        ));
    }
    if let Some(factor) = args.vacuum_scale_factor
        && factor < 0.0
    {
        return Err(anyhow::anyhow!(
            "--vacuum-scale-factor ({factor}) must be >= 0.0"
        ));
    }

    // Validate bloat_threshold_pct range
    if !(0.0..=100.0).contains(&args.bloat_threshold_pct) {
        return Err(anyhow::anyhow!(
            "--bloat-threshold-pct ({}) must be between 0 and 100",
            args.bloat_threshold_pct
        ));
    }

    // Validate and convert size filters (GB to bytes)
    let min_gb = args.min_table_size_gb.unwrap_or(0.0);
    let max_gb = args.max_table_size_gb.unwrap_or(f64::INFINITY);
    if min_gb < 0.0 || max_gb < 0.0 {
        return Err(anyhow::anyhow!(
            "--min-table-size-gb and --max-table-size-gb must be >= 0"
        ));
    }
    if min_gb > max_gb && max_gb != f64::INFINITY {
        return Err(anyhow::anyhow!(
            "--min-table-size-gb ({min_gb}) must be <= --max-table-size-gb ({max_gb})"
        ));
    }
    let min_bytes = (min_gb * 1_073_741_824.0) as i64;
    let max_bytes = if max_gb == f64::INFINITY {
        i64::MAX
    } else {
        (max_gb * 1_073_741_824.0) as i64
    };

    // Validate maintenance_work_mem_gb
    if args.maintenance_work_mem_gb > pg_maintainer::config::MAX_MAINTENANCE_WORK_MEM_GB {
        return Err(anyhow::anyhow!(
            "--maintenance-work-mem-gb ({}) exceeds maximum ({})",
            args.maintenance_work_mem_gb,
            pg_maintainer::config::MAX_MAINTENANCE_WORK_MEM_GB
        ));
    }

    // Resolve and validate I/O throttling (--gentle fills in whatever was left unset)
    let throttle = pg_maintainer::types::ThrottleSettings::resolve(
        args.vacuum_cost_delay_ms,
        args.vacuum_cost_limit,
        args.gentle,
    );
    throttle.validate().map_err(|e| anyhow::anyhow!(e))?;

    // Validate replication-lag gating
    if let Some(threshold) = args.max_replica_lag_seconds
        && threshold < 0.0
    {
        return Err(anyhow::anyhow!(
            "--max-replica-lag-seconds ({threshold}) must be >= 0"
        ));
    }

    // Validate xmin horizon check
    if args.xmin_horizon_warn_age < 0 {
        return Err(anyhow::anyhow!(
            "--xmin-horizon-warn-age ({}) must be >= 0",
            args.xmin_horizon_warn_age
        ));
    }

    if let Some(n) = args.vacuum_parallel
        && n > pg_maintainer::config::MAX_VACUUM_PARALLEL
    {
        return Err(anyhow::anyhow!(
            "--vacuum-parallel ({n}) must be between 0 and {}",
            pg_maintainer::config::MAX_VACUUM_PARALLEL
        ));
    }

    // Validate lock_timeout settings
    if !(1..=pg_maintainer::config::MAX_LOCK_TIMEOUT_MS).contains(&args.lock_timeout_ms) {
        return Err(anyhow::anyhow!(
            "--lock-timeout-ms ({}) must be between 1 and {}",
            args.lock_timeout_ms,
            pg_maintainer::config::MAX_LOCK_TIMEOUT_MS
        ));
    }
    if args.lock_timeout_retries > pg_maintainer::config::MAX_LOCK_TIMEOUT_RETRIES {
        return Err(anyhow::anyhow!(
            "--lock-timeout-retries ({}) must be <= {}",
            args.lock_timeout_retries,
            pg_maintainer::config::MAX_LOCK_TIMEOUT_RETRIES
        ));
    }
    if !(1..=pg_maintainer::config::MAX_LOCK_TIMEOUT_RETRY_DELAY_MS)
        .contains(&args.lock_timeout_retry_delay_ms)
    {
        return Err(anyhow::anyhow!(
            "--lock-timeout-retry-delay-ms ({}) must be between 1 and {}",
            args.lock_timeout_retry_delay_ms,
            pg_maintainer::config::MAX_LOCK_TIMEOUT_RETRY_DELAY_MS
        ));
    }

    if !(1..=pg_maintainer::config::MAX_SHUTDOWN_GRACE_SECONDS)
        .contains(&args.shutdown_grace_seconds)
    {
        return Err(anyhow::anyhow!(
            "--shutdown-grace-seconds ({}) must be between 1 and {}",
            args.shutdown_grace_seconds,
            pg_maintainer::config::MAX_SHUTDOWN_GRACE_SECONDS
        ));
    }

    // Parse the explicit table list up front so a typo fails before we connect.
    let also_tables = match args.also_tables {
        Some(ref entries) => pg_maintainer::types::ExplicitTable::parse_list(entries)
            .map_err(|e| anyhow::anyhow!(e))?,
        None => Vec::new(),
    };

    // Validate wraparound_pct range
    if let Some(pct) = args.wraparound_pct
        && !(0.0..=100.0).contains(&pct)
    {
        return Err(anyhow::anyhow!(
            "--wraparound-pct ({pct}) must be between 0 and 100"
        ));
    }

    let effective_log_file = pg_maintainer::logging::rotated_log_path(
        &args.log_file,
        args.log_rotation,
        jiff::Timestamp::now()
            .to_zoned(jiff::tz::TimeZone::UTC)
            .date(),
    );

    let logger = Arc::new(Logger::new(
        effective_log_file.clone(),
        args.silence_mode,
        args.log_format,
    ));

    if args.silence_mode {
        println!(
            "Starting pg-maintainer (silence mode — logs: {})",
            effective_log_file
        );
    }

    // Warn if overdue flags are given but modes are not enabled
    if !enabled_modes.contains(&Mode::VacuumOverdue) && args.vacuum_older_than_days.is_some() {
        logger.log(
            LogLevel::Warning,
            "Warning: --vacuum-older-than-days is ignored unless --mode includes vacuum-overdue",
        );
    }
    if !enabled_modes.contains(&Mode::AnalyzeOverdue) && args.analyze_older_than_days.is_some() {
        logger.log(
            LogLevel::Warning,
            "Warning: --analyze-older-than-days is ignored unless --mode includes analyze-overdue",
        );
    }

    // Set up graceful shutdown signal handlers (SIGTERM and Ctrl-C). Each signal
    // sets the shutdown flag right away (the phase loops stop at their next
    // check) and is forwarded to the shutdown watcher, which may also cancel or
    // terminate the running statement. Handlers keep listening, so a second
    // signal escalates.
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let (signal_tx, signal_rx) = tokio::sync::mpsc::unbounded_channel::<&'static str>();

    {
        let shutdown_tx = shutdown_tx.clone();
        let signal_tx = signal_tx.clone();
        tokio::spawn(async move {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut sigterm) => {
                    while sigterm.recv().await.is_some() {
                        pg_maintainer::shutdown::mark_requested();
                        let _ = shutdown_tx.send(true);
                        let _ = signal_tx.send("SIGTERM");
                    }
                }
                Err(e) => {
                    eprintln!("Failed to setup SIGTERM handler: {e}");
                }
            }
        });
    }

    {
        let shutdown_tx = shutdown_tx.clone();
        let signal_tx = signal_tx.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = tokio::signal::ctrl_c().await {
                    eprintln!("Failed to setup SIGINT handler: {e}");
                    break;
                }
                pg_maintainer::shutdown::mark_requested();
                let _ = shutdown_tx.send(true);
                let _ = signal_tx.send("SIGINT");
            }
        });
    }

    // Build connection config
    let conn_cfg = ConnectionConfig::from_args(
        args.host.clone(),
        args.port,
        args.database.clone(),
        args.username.clone(),
        args.password.clone(),
        args.sslmode,
        args.ssl_ca_cert.clone(),
        args.ssl_client_cert.clone(),
        args.ssl_client_key.clone(),
        args.connect_timeout_seconds,
    )?;

    let conn_string = conn_cfg.build_connection_string();

    if let Some(ref redacted) = dsn_outcome.redacted {
        logger.log(
            LogLevel::Info,
            &format!("Using connection string: {redacted}"),
        );
        if !dsn_outcome.ignored_params.is_empty() {
            logger.log(
                LogLevel::Warning,
                &format!(
                    "Ignoring connection string parameter(s) not used by pg-maintainer: {}",
                    dsn_outcome.ignored_params.join(", ")
                ),
            );
        }
    }

    logger.log(
        LogLevel::Info,
        &format!(
            "Connecting to database '{}' at {}:{}",
            conn_cfg.database, conn_cfg.host, conn_cfg.port
        ),
    );

    let client = connection::connect(
        &conn_string,
        &conn_cfg.sslmode,
        conn_cfg.ssl_ca_cert.clone(),
        conn_cfg.ssl_client_cert.clone(),
        conn_cfg.ssl_client_key.clone(),
        args.statement_timeout_seconds,
    )
    .await
    .context("Failed to connect to PostgreSQL")?;

    logger.log(
        LogLevel::Success,
        &format!("Connected to database '{}'", conn_cfg.database),
    );

    // Shutdown watcher: cancels/terminates the running statement on a signal.
    // Spawned only now that a session exists to act on; earlier signals wait in
    // the channel.
    let backend_pid: i32 = client
        .query_one(pg_maintainer::queries::GET_BACKEND_PID, &[])
        .await
        .context("Failed to read pg_backend_pid()")?
        .get(0);
    if args.shutdown_mode != ShutdownMode::Finish {
        pg_maintainer::shutdown::spawn_shutdown_watcher(
            pg_maintainer::shutdown::WatcherConfig {
                mode: args.shutdown_mode,
                grace: std::time::Duration::from_secs(args.shutdown_grace_seconds),
                backend_pid,
                connection_string: conn_string.clone(),
                sslmode: conn_cfg.sslmode,
                ssl_ca_cert: conn_cfg.ssl_ca_cert.clone(),
                ssl_client_cert: conn_cfg.ssl_client_cert.clone(),
                ssl_client_key: conn_cfg.ssl_client_key.clone(),
            },
            signal_rx,
            logger.clone(),
        );

        // Hard mode: at the deadline, stop the run the same way a signal does.
        if deadline_mode == DeadlineMode::Hard && deadline_instant.is_some() {
            let shutdown_tx = shutdown_tx.clone();
            let signal_tx = signal_tx.clone();
            tokio::spawn(async move {
                deadline::wait(deadline_instant).await;
                pg_maintainer::shutdown::mark_deadline();
                let _ = shutdown_tx.send(true);
                let _ = signal_tx.send("deadline");
            });
        }
    }

    // Resolve schemas early so we can acquire the advisory lock before any maintenance work
    let schemas: Vec<String> = if args.discover_all_schemas && args.schema.is_none() {
        logger.log(LogLevel::Info, "Discovering all user schemas...");
        let discovered = operations::discover_all_user_schemas(&client).await?;
        if discovered.is_empty() {
            return Err(anyhow::anyhow!(
                "No user schemas found. System schemas are excluded."
            ));
        }
        logger.log(
            LogLevel::Success,
            &format!(
                "Discovered {} schema(s): {}",
                discovered.len(),
                discovered.join(", ")
            ),
        );
        discovered
    } else {
        args.schema
            .as_deref()
            .unwrap_or("")
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };

    // The logbook schema is managed internally by pg-maintainer and must never be
    // vacuumed/analyzed as regular user data, even if explicitly requested.
    let logbook_requested = schemas.iter().any(|s| s == LOGBOOK_SCHEMA_NAME);
    let schemas: Vec<String> = schemas
        .into_iter()
        .filter(|s| s != LOGBOOK_SCHEMA_NAME)
        .collect();

    if logbook_requested {
        logger.log(
            LogLevel::Warning,
            &format!(
                "Excluding '{LOGBOOK_SCHEMA_NAME}' schema from maintenance — it is managed internally by pg-maintainer"
            ),
        );
    }

    if schemas.is_empty() {
        return Err(anyhow::anyhow!("No schemas to process."));
    }

    // Try to acquire advisory lock to prevent concurrent pg-maintainer instances
    operations::try_acquire_schema_lock(&client, &schemas)
        .await
        .context("Failed to acquire concurrency guard")?;
    logger.log(
        LogLevel::Info,
        &format!(
            "Acquired advisory lock for schema(s): {}",
            schemas.join(", ")
        ),
    );

    // Create logbook schema and tables (best-effort; failure doesn't abort maintenance)
    match pg_maintainer::schema::ensure_logbook_schema(&client).await {
        Ok(created) => {
            if created {
                logger.log(LogLevel::Info, "Created maintainer_logbook schema");
            }
        }
        Err(e) => {
            logger.log(
                LogLevel::Warning,
                &format!("Could not set up logbook schema: {e} — maintenance will continue without logging"),
            );
        }
    }

    // Set maintenance_work_mem
    connection::set_maintenance_work_mem(&client, args.maintenance_work_mem_gb)
        .await
        .context("Failed to set maintenance_work_mem")?;
    logger.log(
        LogLevel::Info,
        &format!(
            "maintenance_work_mem set to {}GB for this session",
            args.maintenance_work_mem_gb
        ),
    );

    // Apply I/O throttling. Unlike vacuum_buffer_usage_limit below, these are hard
    // errors: an operator who asked to run gently on a production box must not get an
    // un-throttled run because a SET quietly failed.
    if let Some(delay_ms) = throttle.cost_delay_ms {
        connection::set_vacuum_cost_delay(&client, delay_ms)
            .await
            .context("Failed to set vacuum_cost_delay")?;
        if delay_ms > 0.0 {
            logger.log(
                LogLevel::Info,
                &format!(
                    "vacuum_cost_delay set to {delay_ms}ms for this session — VACUUM and ANALYZE are throttled"
                ),
            );
        } else {
            logger.log(
                LogLevel::Info,
                "vacuum_cost_delay set to 0 for this session — I/O throttling explicitly disabled",
            );
        }
    }
    if let Some(cost_limit) = throttle.cost_limit {
        connection::set_vacuum_cost_limit(&client, cost_limit)
            .await
            .context("Failed to set vacuum_cost_limit")?;
        logger.log(
            LogLevel::Info,
            &format!("vacuum_cost_limit set to {cost_limit} for this session"),
        );
    }

    // Set vacuum_buffer_usage_limit to 1/16 of shared_buffers (PostgreSQL 16+).
    match connection::set_vacuum_buffer_usage_limit(&client).await {
        Ok((shared_buffers_kb, limit_kb)) => logger.log(
            LogLevel::Info,
            &format!(
                "vacuum_buffer_usage_limit set to {} (1/16 of shared_buffers {})",
                connection::format_kb_readable(limit_kb),
                connection::format_kb_readable(shared_buffers_kb),
            ),
        ),
        Err(e) => logger.log(
            LogLevel::Warning,
            &format!("Could not set vacuum_buffer_usage_limit (requires PostgreSQL 16+): {e}"),
        ),
    }

    // Set max_parallel_maintenance_workers: by default the server's whole
    // max_parallel_workers pool, so VACUUM's index-cleanup phase can use it
    // (no effect on Phase 3/freeze, which runs with INDEX_CLEANUP FALSE). With
    // --vacuum-parallel N it is min(N, max_parallel_workers) instead.
    match connection::set_max_parallel_maintenance_workers(&client, args.vacuum_parallel).await {
        Ok(workers) => {
            match args.vacuum_parallel {
                None => logger.log(
                    LogLevel::Info,
                    &format!(
                        "max_parallel_maintenance_workers set to {workers} (matches max_parallel_workers)"
                    ),
                ),
                Some(requested) => {
                    let limits = client
                        .query_one(
                            "SELECT current_setting('max_parallel_workers'), \
                                    current_setting('max_worker_processes')",
                            &[],
                        )
                        .await;
                    let (max_pw, max_wp) = match limits {
                        Ok(row) => (row.get::<_, String>(0), row.get::<_, String>(1)),
                        Err(_) => ("?".to_string(), "?".to_string()),
                    };
                    logger.log(
                        LogLevel::Info,
                        &format!(
                            "VACUUM PARALLEL {requested} requested; max_parallel_maintenance_workers set to {workers} \
                             (server max_parallel_workers={max_pw}, max_worker_processes={max_wp})"
                        ),
                    );
                    if i64::from(requested) > i64::from(workers) {
                        logger.log(
                            LogLevel::Warning,
                            &format!(
                                "--vacuum-parallel {requested} exceeds max_parallel_workers; effective cap is {workers}"
                            ),
                        );
                    }
                }
            }
            if throttle.is_active() && workers > 0 {
                logger.log(
                    LogLevel::Warning,
                    &format!(
                        "I/O throttling is active alongside {workers} parallel maintenance worker(s) — \
                         PostgreSQL shares one cost budget across all workers, so the extra workers \
                         will not exceed the configured I/O limit, but will not speed the run up either"
                    ),
                );
            }
        }
        Err(e) => logger.log(
            LogLevel::Warning,
            &format!("Could not set max_parallel_maintenance_workers: {e}"),
        ),
    }

    // Set lock_timeout so VACUUM/ANALYZE fail fast instead of blocking indefinitely.
    connection::set_lock_timeout(&client, args.lock_timeout_ms)
        .await
        .context("Failed to set lock_timeout")?;
    logger.log(
        LogLevel::Info,
        &format!(
            "lock_timeout set to {}ms for this session",
            args.lock_timeout_ms
        ),
    );

    // Resolve --limit (default to no limit if not specified)
    let limit_n = args.limit.unwrap_or(i64::MAX);

    if args.dry_run {
        logger.log(
            LogLevel::Warning,
            "DRY RUN MODE — no maintenance commands will be executed.",
        );
    }

    let table_filter = args.table.as_deref();
    if let Some(tbl) = table_filter {
        logger.log(
            LogLevel::Info,
            &format!("Table filter active — limiting all phases to table \"{tbl}\""),
        );
    }

    // Resolve the effective wraparound min-age for Phase 3.
    // If --wraparound-pct is given, convert it to an absolute XID age using the
    // server's autovacuum_freeze_max_age; otherwise use --wraparound-min-age as-is.
    let effective_wraparound_min_age = if let Some(pct) = args.wraparound_pct {
        let freeze_max_age = operations::get_freeze_max_age(&client).await?;
        let computed = (pct / 100.0 * freeze_max_age as f64) as i64;
        logger.log(
            LogLevel::Info,
            &format!(
                "Wraparound threshold: {pct:.1}% of freeze_max_age {freeze_max_age} = {computed} XID age"
            ),
        );
        computed
    } else {
        args.wraparound_min_age
    };

    // Replication-lag gating. Observing once up front tells the operator the
    // cluster state before any work starts, and disables the gate immediately when
    // there is nothing to watch.
    let lag_gate = match args.max_replica_lag_seconds {
        Some(threshold) => {
            let gate = Arc::new(pg_maintainer::types::ReplicaLagGate::new(
                threshold,
                args.max_replica_lag_wait_seconds,
            ));
            operations::log_initial_replica_lag(&client, &gate, &logger)
                .await
                .context("Failed to read replication lag")?;
            Some(gate)
        }
        None => None,
    };

    // Check the vacuum (xmin) horizon before any phases run.
    if !args.skip_xmin_horizon_check {
        operations::log_initial_xmin_horizon(&client, args.xmin_horizon_warn_age, &logger)
            .await
            .context("Failed to check the vacuum horizon")?;
    }

    // Report tables with autovacuum disabled. The set also labels needs-vacuum candidates.
    let mut autovacuum_disabled = std::collections::HashSet::new();
    let wants_inventory = [
        Mode::NeedsVacuum,
        Mode::PreventBloat,
        Mode::PreventWraparound,
    ]
    .iter()
    .any(|m| enabled_modes.contains(m));
    if wants_inventory && !args.skip_autovacuum_disabled_check {
        match operations::find_autovacuum_disabled_tables(&client, &schemas, args.table.as_deref())
            .await
        {
            Ok(tables) => {
                let (threshold, scale_factor) =
                    operations::get_vacuum_settings(&client).await.unwrap_or((
                        pg_maintainer::config::DEFAULT_VACUUM_THRESHOLD,
                        pg_maintainer::config::DEFAULT_VACUUM_SCALE_FACTOR,
                    ));
                operations::log_autovacuum_disabled(
                    &tables,
                    args.vacuum_threshold.unwrap_or(threshold),
                    args.vacuum_scale_factor.unwrap_or(scale_factor),
                    &logger,
                );
                autovacuum_disabled
                    .extend(tables.into_iter().map(|t| (t.schema_name, t.table_name)));
            }
            Err(e) => logger.log(
                LogLevel::Warning,
                &format!("Cannot observe which tables have autovacuum disabled: {e:#}"),
            ),
        }
    }

    // Resolve the explicit table list against the schemas and the catalog.
    let also_tables = operations::resolve_explicit_tables(&client, &also_tables, &schemas, &logger)
        .await
        .context("Failed to resolve --also-tables entries")?;

    if let Some(ref d) = run_deadline {
        logger.log(
            LogLevel::Info,
            &format!(
                "Deadline: {} (set by {}, {deadline_mode:?} mode); no new table is started after it.",
                d.at.strftime("%Y-%m-%d %H:%M:%S %:z"),
                d.flag
            ),
        );
    }
    let mut phases_not_started: Vec<&str> = Vec::new();

    let start = std::time::Instant::now();

    let mut run_policy = pg_maintainer::types::RunPolicy {
        dry_run: args.dry_run,
        force: args.force,
        skip_active_vacuum: args.skip_active_vacuum,
        check_xmin_horizon: !args.skip_xmin_horizon_check,
        lock_timeout_ms: args.lock_timeout_ms,
        lock_timeout_retries: args.lock_timeout_retries,
        lock_timeout_retry_delay_ms: args.lock_timeout_retry_delay_ms,
        deadline: deadline_instant,
        run_started_at,
        tuning: None,
    };

    let vacuum_opts = pg_maintainer::types::VacuumOptions {
        truncate: args.vacuum_truncate,
        disable_page_skipping: args.vacuum_disable_page_skipping,
        skip_locked: args.vacuum_skip_locked,
        index_cleanup: args.vacuum_index_cleanup,
        parallel: args.vacuum_parallel,
    };

    // The policy table is created and read only when policy is enabled.
    if policy_mode != PolicyMode::Off
        && let Err(e) = pg_maintainer::schema::ensure_policy_table(&client).await
    {
        logger.log(
            LogLevel::Warning,
            &format!("Could not create the table policy table: {e}"),
        );
    }
    let policies = operations::load_table_policies(
        &client,
        policy_mode,
        policy_max_skip_days,
        args.policy_allow_escalation,
        &logger,
    )
    .await;
    run_policy.tuning = policies.tuning;
    operations::warn_policy_on_explicit_tables(&policies, &also_tables, &logger);

    let mut already_handled: HashSet<(String, String)> = HashSet::new();
    let mut already_vacuumed: HashSet<(String, String)> = HashSet::new();
    let mut already_analyzed: HashSet<(String, String)> = HashSet::new();

    // ── Phase 1: VACUUM never-vacuumed tables ─────────────────────────────────
    let vacuum_summary = if may_start(
        enabled_modes.contains(&Mode::NeverVacuumed),
        "never-vacuumed",
        signalled(),
        deadline_instant,
        &logger,
        &mut phases_not_started,
    ) {
        logger.log(LogLevel::Info, "═══ VACUUM (never vacuumed) ═══");
        logger.log(
            LogLevel::Info,
            "Searching for tables that have never been vacuumed...",
        );
        let candidates = operations::find_never_vacuumed(
            &client,
            &schemas,
            table_filter,
            min_bytes,
            max_bytes,
            limit_n,
            args.order_by,
        )
        .await
        .context("Failed to query never-vacuumed tables")?;
        let candidates = operations::apply_table_policy(
            &client,
            &policies,
            candidates,
            "never-vacuumed",
            "VACUUM",
            run_policy,
            &logger,
        )
        .await;
        for t in &candidates {
            already_handled.insert((t.schema_name.clone(), t.table_name.clone()));
            already_vacuumed.insert((t.schema_name.clone(), t.table_name.clone()));
        }
        operations::run_vacuum_never_vacuumed(
            &client,
            &candidates,
            run_policy,
            &logger,
            &mut shutdown_rx,
            vacuum_opts,
            lag_gate.as_deref(),
        )
        .await
        .context("VACUUM phase failed")?
    } else {
        logger.log(
            LogLevel::Info,
            &format!(
                "Skipping VACUUM (never vacuumed) ({})",
                skip_reason(enabled_modes.contains(&Mode::NeverVacuumed), signalled())
            ),
        );
        Default::default()
    };

    // ── Phase 2: ANALYZE never-analyzed tables ────────────────────────────────
    let analyze_summary = if may_start(
        enabled_modes.contains(&Mode::NeverAnalyzed),
        "never-analyzed",
        signalled(),
        deadline_instant,
        &logger,
        &mut phases_not_started,
    ) {
        logger.log(LogLevel::Info, "═══ ANALYZE (never analyzed) ═══");
        logger.log(
            LogLevel::Info,
            "Searching for tables that have never been analyzed...",
        );
        let candidates = operations::find_never_analyzed(
            &client,
            &schemas,
            table_filter,
            min_bytes,
            max_bytes,
            limit_n,
            args.order_by,
        )
        .await
        .context("Failed to query never-analyzed tables")?;
        let candidates = operations::apply_table_policy(
            &client,
            &policies,
            candidates,
            "never-analyzed",
            "ANALYZE",
            run_policy,
            &logger,
        )
        .await;
        for t in &candidates {
            already_handled.insert((t.schema_name.clone(), t.table_name.clone()));
            already_analyzed.insert((t.schema_name.clone(), t.table_name.clone()));
        }
        operations::run_analyze_never_analyzed(
            &client,
            &candidates,
            run_policy,
            &logger,
            &mut shutdown_rx,
            lag_gate.as_deref(),
        )
        .await
        .context("ANALYZE phase failed")?
    } else {
        logger.log(
            LogLevel::Info,
            &format!(
                "Skipping ANALYZE (never analyzed) ({})",
                skip_reason(enabled_modes.contains(&Mode::NeverAnalyzed), signalled())
            ),
        );
        Default::default()
    };

    // ── Phase 3: VACUUM FREEZE wraparound candidates ──────────────────────────
    let freeze_summary = if may_start(
        enabled_modes.contains(&Mode::PreventWraparound),
        "prevent-wraparound",
        signalled(),
        deadline_instant,
        &logger,
        &mut phases_not_started,
    ) {
        logger.log(
            LogLevel::Info,
            "═══ VACUUM FREEZE (wraparound candidates) ═══",
        );
        let candidates = operations::find_wraparound_candidates(
            &client,
            &schemas,
            effective_wraparound_min_age,
            table_filter,
            min_bytes,
            max_bytes,
            limit_n,
            args.order_by,
        )
        .await
        .context("Failed to query wraparound candidates")?;
        let candidates = operations::apply_table_policy(
            &client,
            &policies,
            candidates,
            "prevent-wraparound",
            "FREEZE",
            run_policy,
            &logger,
        )
        .await;
        for t in &candidates {
            already_handled.insert((t.schema_name.clone(), t.table_name.clone()));
            already_vacuumed.insert((t.schema_name.clone(), t.table_name.clone()));
        }
        operations::run_freeze_wraparound(
            &client,
            &candidates,
            run_policy,
            &logger,
            &mut shutdown_rx,
            vacuum_opts,
            lag_gate.as_deref(),
        )
        .await
        .context("VACUUM FREEZE phase failed")?
    } else {
        logger.log(
            LogLevel::Info,
            &format!(
                "Skipping VACUUM FREEZE (wraparound candidates) ({})",
                skip_reason(
                    enabled_modes.contains(&Mode::PreventWraparound),
                    signalled()
                )
            ),
        );
        Default::default()
    };

    // ── Phase 4: VACUUM bloat candidates ─────────────────────────────────────
    let bloat_summary = if may_start(
        enabled_modes.contains(&Mode::PreventBloat),
        "prevent-bloat",
        signalled(),
        deadline_instant,
        &logger,
        &mut phases_not_started,
    ) {
        logger.log(LogLevel::Info, "═══ VACUUM (bloat) ═══");
        logger.log(
            LogLevel::Info,
            &format!(
                "Searching for bloat candidates (>{:.1}% dead tuples)...",
                args.bloat_threshold_pct
            ),
        );
        let candidates = operations::find_bloat_candidates(
            &client,
            &schemas,
            table_filter,
            operations::bloat_discovery_threshold(&policies, args.bloat_threshold_pct),
            pg_maintainer::config::DEFAULT_BLOAT_MIN_DEAD_TUP,
            min_bytes,
            max_bytes,
            // With policy rows, --limit is applied after the per-table thresholds.
            if policies
                .rows
                .iter()
                .any(|r| r.bloat_threshold_pct.is_some())
            {
                i64::MAX
            } else {
                limit_n
            },
            args.order_by,
        )
        .await
        .context("Failed to query bloat candidates")?;
        let candidates = operations::apply_bloat_thresholds(
            &policies,
            candidates,
            args.bloat_threshold_pct,
            limit_n,
            &logger,
        );
        let candidates = operations::apply_table_policy(
            &client,
            &policies,
            candidates,
            "prevent-bloat",
            "VACUUM",
            run_policy,
            &logger,
        )
        .await;
        let summary = operations::run_bloat_vacuum(
            &client,
            &candidates,
            run_policy,
            &already_handled,
            &logger,
            &mut shutdown_rx,
            vacuum_opts,
            lag_gate.as_deref(),
        )
        .await
        .context("VACUUM BLOAT phase failed")?;
        for t in &candidates {
            already_handled.insert((t.schema_name.clone(), t.table_name.clone()));
            already_vacuumed.insert((t.schema_name.clone(), t.table_name.clone()));
        }
        summary
    } else {
        logger.log(
            LogLevel::Info,
            &format!(
                "Skipping VACUUM (bloat) ({})",
                skip_reason(enabled_modes.contains(&Mode::PreventBloat), signalled())
            ),
        );
        Default::default()
    };

    // ── Phase 5: VACUUM needs-vacuum candidates ──────────────────────────────
    let needs_vacuum_summary = if may_start(
        enabled_modes.contains(&Mode::NeedsVacuum),
        "needs-vacuum",
        signalled(),
        deadline_instant,
        &logger,
        &mut phases_not_started,
    ) {
        logger.log(LogLevel::Info, "═══ VACUUM (needs vacuum) ═══");

        let (server_vacuum_threshold, server_vacuum_scale_factor) =
            match operations::get_vacuum_settings(&client).await {
                Ok(v) => v,
                Err(e) => {
                    logger.log(
                        LogLevel::Warning,
                        &format!(
                            "Could not read autovacuum_vacuum settings from server, \
                             falling back to defaults ({}, {}): {e:#}",
                            pg_maintainer::config::DEFAULT_VACUUM_THRESHOLD,
                            pg_maintainer::config::DEFAULT_VACUUM_SCALE_FACTOR,
                        ),
                    );
                    (
                        pg_maintainer::config::DEFAULT_VACUUM_THRESHOLD,
                        pg_maintainer::config::DEFAULT_VACUUM_SCALE_FACTOR,
                    )
                }
            };
        let effective_vacuum_threshold = args.vacuum_threshold.unwrap_or(server_vacuum_threshold);
        let effective_vacuum_scale_factor = args
            .vacuum_scale_factor
            .unwrap_or(server_vacuum_scale_factor);
        logger.log(
            LogLevel::Info,
            &format!(
                "Needs-vacuum thresholds: vacuum_threshold={effective_vacuum_threshold} (server: {server_vacuum_threshold}), vacuum_scale_factor={effective_vacuum_scale_factor} (server: {server_vacuum_scale_factor})",
            ),
        );

        logger.log(
            LogLevel::Info,
            &format!(
                "Searching for needs-vacuum candidates (dead tuples > {} + {:.2}% × live rows)...",
                effective_vacuum_threshold,
                effective_vacuum_scale_factor * 100.0
            ),
        );
        let candidates = operations::find_needs_vacuum_candidates(
            &client,
            &schemas,
            table_filter,
            effective_vacuum_threshold,
            effective_vacuum_scale_factor,
            min_bytes,
            max_bytes,
            limit_n,
            args.order_by,
        )
        .await
        .context("Failed to query needs-vacuum candidates")?;

        // Second discovery pass: mirror autovacuum's max-threshold cap, per-table
        // reloptions and insert threshold, then union with the classic list.
        let server_version_num = match connection::get_server_version_num(&client).await {
            Ok(v) => v,
            Err(e) => {
                logger.log(
                    LogLevel::Warning,
                    &format!("Could not read server version, assuming PostgreSQL < 18: {e}"),
                );
                0
            }
        };
        let max_threshold =
            match operations::get_vacuum_max_threshold(&client, server_version_num).await {
                Ok(v) => v,
                Err(e) => {
                    let fallback = operations::derive_max_threshold(Some(
                        pg_maintainer::config::DEFAULT_VACUUM_MAX_THRESHOLD_PRE18,
                    ));
                    logger.log(
                        LogLevel::Warning,
                        &format!("{e:#}; falling back to a max threshold of {fallback:.0}"),
                    );
                    fallback
                }
            };
        if max_threshold >= 0.0 {
            logger.log(
                LogLevel::Info,
                &format!(
                    "Needs-vacuum max threshold: {max_threshold:.0} dead tuples (server version {server_version_num}{})",
                    if server_version_num < pg_maintainer::config::PG18_VERSION_NUM {
                        ", autovacuum_vacuum_max_threshold unavailable — assumed PG 18 default"
                    } else {
                        ", autovacuum_vacuum_max_threshold reduced by 20%"
                    }
                ),
            );
        } else {
            logger.log(
                LogLevel::Info,
                "Needs-vacuum max threshold: disabled (autovacuum_vacuum_max_threshold = -1)",
            );
        }
        let classic_count = candidates.len();
        let max_thr_candidates = match operations::find_needs_vacuum_max_threshold_candidates(
            &client,
            &schemas,
            table_filter,
            max_threshold,
            server_version_num,
            min_bytes,
            max_bytes,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                logger.log(
                    LogLevel::Warning,
                    &format!(
                        "Max-threshold discovery failed, using classic candidates only: {e:#}"
                    ),
                );
                Vec::new()
            }
        };
        let max_thr_count = max_thr_candidates.len();
        let candidates = operations::merge_needs_vacuum_candidates(
            candidates,
            max_thr_candidates,
            args.order_by,
            limit_n,
        );
        let added = candidates.iter().filter(|t| t.via_max_threshold).count();
        logger.log(
            LogLevel::Info,
            &format!(
                "Needs-vacuum candidates: classic={classic_count}, max-threshold pass={max_thr_count}, \
                 merged (unique)={} ({added} added by the max-threshold pass)",
                candidates.len()
            ),
        );
        for t in candidates.iter().filter(|t| t.via_max_threshold) {
            logger.log(
                LogLevel::Info,
                &format!(
                    "  + \"{}\".\"{}\" (dead_tup={}) added by max-threshold pass",
                    t.schema_name, t.table_name, t.n_dead_tup
                ),
            );
        }

        let candidates = operations::apply_table_policy(
            &client,
            &policies,
            candidates,
            "needs-vacuum",
            "VACUUM",
            run_policy,
            &logger,
        )
        .await;
        let summary = operations::run_needs_vacuum(
            &client,
            &candidates,
            effective_vacuum_threshold,
            effective_vacuum_scale_factor,
            run_policy,
            &already_vacuumed,
            &logger,
            &mut shutdown_rx,
            vacuum_opts,
            lag_gate.as_deref(),
            &autovacuum_disabled,
        )
        .await
        .context("VACUUM NEEDS VACUUM phase failed")?;
        for t in &candidates {
            already_handled.insert((t.schema_name.clone(), t.table_name.clone()));
            already_vacuumed.insert((t.schema_name.clone(), t.table_name.clone()));
        }
        summary
    } else {
        logger.log(
            LogLevel::Info,
            &format!(
                "Skipping VACUUM (needs vacuum) ({})",
                skip_reason(enabled_modes.contains(&Mode::NeedsVacuum), signalled())
            ),
        );
        Default::default()
    };

    // ── Phase 6: VACUUM overdue candidates ────────────────────────────────────
    let vacuum_overdue_summary = if may_start(
        enabled_modes.contains(&Mode::VacuumOverdue),
        "vacuum-overdue",
        signalled(),
        deadline_instant,
        &logger,
        &mut phases_not_started,
    ) {
        let older_than_days = args.vacuum_older_than_days.unwrap() as i32;
        logger.log(
            LogLevel::Info,
            &format!("═══ VACUUM (not vacuumed in {older_than_days} days) ═══"),
        );
        logger.log(
            LogLevel::Info,
            &format!("Searching for tables not vacuumed in {older_than_days} days..."),
        );
        let candidates = operations::find_vacuum_overdue_candidates(
            &client,
            &schemas,
            table_filter,
            older_than_days,
            min_bytes,
            max_bytes,
            limit_n,
        )
        .await
        .context("Failed to query vacuum-overdue candidates")?;
        let candidates = operations::apply_table_policy(
            &client,
            &policies,
            candidates,
            "vacuum-overdue",
            "VACUUM",
            run_policy,
            &logger,
        )
        .await;
        let summary = operations::run_vacuum_overdue(
            &client,
            &candidates,
            run_policy,
            &already_vacuumed,
            &logger,
            &mut shutdown_rx,
            vacuum_opts,
            lag_gate.as_deref(),
        )
        .await
        .context("VACUUM OVERDUE phase failed")?;
        for t in &candidates {
            already_handled.insert((t.schema_name.clone(), t.table_name.clone()));
        }
        summary
    } else {
        logger.log(
            LogLevel::Info,
            &format!(
                "Skipping VACUUM (overdue) ({})",
                skip_reason(enabled_modes.contains(&Mode::VacuumOverdue), signalled())
            ),
        );
        Default::default()
    };

    // ── Phase 7: ANALYZE overdue candidates ───────────────────────────────────
    let analyze_overdue_summary = if may_start(
        enabled_modes.contains(&Mode::AnalyzeOverdue),
        "analyze-overdue",
        signalled(),
        deadline_instant,
        &logger,
        &mut phases_not_started,
    ) {
        let older_than_days = args.analyze_older_than_days.unwrap() as i32;
        logger.log(
            LogLevel::Info,
            &format!("═══ ANALYZE (not analyzed in {older_than_days} days) ═══"),
        );
        logger.log(
            LogLevel::Info,
            &format!("Searching for tables not analyzed in {older_than_days} days..."),
        );
        let candidates = operations::find_analyze_overdue_candidates(
            &client,
            &schemas,
            table_filter,
            older_than_days,
            min_bytes,
            max_bytes,
            limit_n,
        )
        .await
        .context("Failed to query analyze-overdue candidates")?;
        let candidates = operations::apply_table_policy(
            &client,
            &policies,
            candidates,
            "analyze-overdue",
            "ANALYZE",
            run_policy,
            &logger,
        )
        .await;
        let summary = operations::run_analyze_overdue(
            &client,
            &candidates,
            run_policy,
            &already_analyzed,
            &logger,
            &mut shutdown_rx,
            lag_gate.as_deref(),
        )
        .await
        .context("ANALYZE OVERDUE phase failed")?;
        for t in &candidates {
            already_handled.insert((t.schema_name.clone(), t.table_name.clone()));
        }
        summary
    } else {
        logger.log(
            LogLevel::Info,
            &format!(
                "Skipping ANALYZE (overdue) ({})",
                skip_reason(enabled_modes.contains(&Mode::AnalyzeOverdue), signalled())
            ),
        );
        Default::default()
    };

    // ── Phase 8: VACUUM (ANALYZE) explicitly listed tables ───────────────────
    // Runs after whichever modes were selected, in addition to them — it is not a
    // --mode value.
    let also_tables_summary = if may_start(
        !also_tables.is_empty(),
        "also-tables",
        signalled(),
        deadline_instant,
        &logger,
        &mut phases_not_started,
    ) {
        logger.log(LogLevel::Info, "═══ VACUUM (ANALYZE) (--also-tables) ═══");
        operations::run_also_tables(
            &client,
            &also_tables,
            run_policy,
            &already_handled,
            &logger,
            &mut shutdown_rx,
            vacuum_opts,
            lag_gate.as_deref(),
        )
        .await
        .context("VACUUM ANALYZE (--also-tables) phase failed")?
    } else {
        Default::default()
    };

    // ── Final summary ─────────────────────────────────────────────────────────
    let elapsed = start.elapsed();
    let total_tables = vacuum_summary.total
        + analyze_summary.total
        + freeze_summary.total
        + bloat_summary.total
        + needs_vacuum_summary.total
        + vacuum_overdue_summary.total
        + analyze_overdue_summary.total
        + also_tables_summary.total;
    let total_ok = vacuum_summary.succeeded
        + analyze_summary.succeeded
        + freeze_summary.succeeded
        + bloat_summary.succeeded
        + needs_vacuum_summary.succeeded
        + vacuum_overdue_summary.succeeded
        + analyze_overdue_summary.succeeded
        + also_tables_summary.succeeded;
    let total_fail = vacuum_summary.failed
        + analyze_summary.failed
        + freeze_summary.failed
        + bloat_summary.failed
        + needs_vacuum_summary.failed
        + vacuum_overdue_summary.failed
        + analyze_overdue_summary.failed
        + also_tables_summary.failed;

    logger.log_always(
        LogLevel::Success,
        &format!(
            "pg-maintainer completed in {elapsed:.2?} — \
             tables processed: {total_tables} | succeeded: {total_ok} | failed: {total_fail}"
        ),
    );

    if enabled_modes.contains(&Mode::NeverVacuumed) {
        logger.log_always(
            LogLevel::Info,
            &format!(
                "  VACUUM        — total: {}, ok: {}, failed: {}, skipped: {}",
                vacuum_summary.total,
                vacuum_summary.succeeded,
                vacuum_summary.failed,
                vacuum_summary.skipped
            ),
        );
    }
    if enabled_modes.contains(&Mode::NeverAnalyzed) {
        logger.log_always(
            LogLevel::Info,
            &format!(
                "  ANALYZE       — total: {}, ok: {}, failed: {}, skipped: {}",
                analyze_summary.total,
                analyze_summary.succeeded,
                analyze_summary.failed,
                analyze_summary.skipped
            ),
        );
    }
    if enabled_modes.contains(&Mode::PreventWraparound) {
        logger.log_always(
            LogLevel::Info,
            &format!(
                "  VACUUM FREEZE — total: {}, ok: {}, failed: {}, skipped: {}",
                freeze_summary.total,
                freeze_summary.succeeded,
                freeze_summary.failed,
                freeze_summary.skipped
            ),
        );
    }
    if enabled_modes.contains(&Mode::PreventBloat) {
        logger.log_always(
            LogLevel::Info,
            &format!(
                "  VACUUM (bloat) — total: {}, ok: {}, failed: {}, skipped: {}",
                bloat_summary.total,
                bloat_summary.succeeded,
                bloat_summary.failed,
                bloat_summary.skipped
            ),
        );
    }
    if enabled_modes.contains(&Mode::NeedsVacuum) {
        logger.log_always(
            LogLevel::Info,
            &format!(
                "  VACUUM (needs-vacuum) — total: {}, ok: {}, failed: {}, skipped: {}",
                needs_vacuum_summary.total,
                needs_vacuum_summary.succeeded,
                needs_vacuum_summary.failed,
                needs_vacuum_summary.skipped
            ),
        );
    }
    if enabled_modes.contains(&Mode::VacuumOverdue) {
        logger.log_always(
            LogLevel::Info,
            &format!(
                "  VACUUM (overdue)  — total: {}, ok: {}, failed: {}, skipped: {}",
                vacuum_overdue_summary.total,
                vacuum_overdue_summary.succeeded,
                vacuum_overdue_summary.failed,
                vacuum_overdue_summary.skipped
            ),
        );
    }
    if enabled_modes.contains(&Mode::AnalyzeOverdue) {
        logger.log_always(
            LogLevel::Info,
            &format!(
                "  ANALYZE (overdue) — total: {}, ok: {}, failed: {}, skipped: {}",
                analyze_overdue_summary.total,
                analyze_overdue_summary.succeeded,
                analyze_overdue_summary.failed,
                analyze_overdue_summary.skipped
            ),
        );
    }

    if !also_tables.is_empty() {
        logger.log_always(
            LogLevel::Info,
            &format!(
                "  VACUUM ANALYZE (also-tables) — total: {}, ok: {}, failed: {}, skipped: {}",
                also_tables_summary.total,
                also_tables_summary.succeeded,
                also_tables_summary.failed,
                also_tables_summary.skipped
            ),
        );
    }
    if let Some(ref gate) = lag_gate
        && !gate.is_disabled()
    {
        logger.log_always(
            LogLevel::Info,
            &format!(
                "  Replication lag — waited {:.0}s total, {} table(s) skipped",
                gate.total_waited().as_secs_f64(),
                gate.tables_skipped()
            ),
        );
    }

    if deadline::reached() {
        let phases = if phases_not_started.is_empty() {
            "none".to_string()
        } else {
            phases_not_started.join(", ")
        };
        logger.log_always(
            LogLevel::Warning,
            &format!(
                "  Deadline reached — {} table(s) left in discovered lists; phases not started: {phases}",
                deadline::tables_left()
            ),
        );
    }

    // Exit with code 130 if shutdown was requested (SIGTERM/SIGINT)
    if signalled() {
        logger.log_always(
            LogLevel::Warning,
            "pg-maintainer was terminated by signal — exiting with code 130",
        );
        return Ok(130);
    }

    if total_fail > 0 {
        return Err(anyhow::anyhow!(
            "pg-maintainer completed with {total_fail} error(s)"
        ));
    }

    if args.fail_on_deadline && deadline::reached() {
        return Ok(4);
    }

    Ok(0)
}
