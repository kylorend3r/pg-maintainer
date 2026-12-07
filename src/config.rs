// Connection defaults
/// Per-table warnings printed by the autovacuum-disabled inventory.
pub const AUTOVACUUM_DISABLED_LIST_CAP: usize = 20;
/// XID age the inventory summary counts disabled tables above.
pub const AUTOVACUUM_DISABLED_XID_AGE: i64 = 150_000_000;

pub const DEFAULT_POSTGRES_HOST: &str = "localhost";
pub const DEFAULT_POSTGRES_PORT: u16 = 5432;
pub const DEFAULT_POSTGRES_DATABASE: &str = "postgres";
pub const DEFAULT_POSTGRES_USERNAME: &str = "postgres";
pub const DEFAULT_CONNECT_TIMEOUT_SECONDS: u64 = 10;

// Upper bound PostgreSQL accepts for VACUUM (PARALLEL n).
pub const MAX_VACUUM_PARALLEL: u32 = 1024;

// TCP keepalives, so a silently dead peer (e.g. a firewall dropping packets
// without an RST) is detected instead of hanging until the OS gives up.
pub const TCP_KEEPALIVE_IDLE_SECONDS: u64 = 30;
pub const TCP_KEEPALIVE_INTERVAL_SECONDS: u64 = 10;
pub const TCP_KEEPALIVE_RETRIES: u32 = 3;

// Shutdown handling: grace between pg_cancel_backend and pg_terminate_backend,
// and how long to wait for the short-lived control connection that issues them.
pub const DEFAULT_SHUTDOWN_GRACE_SECONDS: u64 = 10;
pub const MAX_SHUTDOWN_GRACE_SECONDS: u64 = 300;
pub const CONTROL_CONNECT_TIMEOUT_SECONDS: u64 = 5;

// Maintenance work memory
pub const DEFAULT_MAINTENANCE_WORK_MEM_GB: u64 = 1;
pub const MAX_MAINTENANCE_WORK_MEM_GB: u64 = 32;

// XID age threshold: tables whose age exceeds autovacuum_freeze_max_age are wraparound candidates.
// This default aligns with PostgreSQL's built-in autovacuum trigger point.
// Can be overridden per-run via --wraparound-min-age.
pub const DEFAULT_WRAPAROUND_MIN_AGE: i64 = 200_000_000;

// Bloat detection thresholds
pub const DEFAULT_BLOAT_THRESHOLD_PCT: f64 = 80.0;
pub const DEFAULT_BLOAT_MIN_DEAD_TUP: i64 = 1000;

// Needs-vacuum thresholds — defaults match PostgreSQL's autovacuum GUCs
pub const DEFAULT_VACUUM_THRESHOLD: i64 = 50;
pub const DEFAULT_VACUUM_SCALE_FACTOR: f64 = 0.2;

// autovacuum_vacuum_max_threshold only exists on PostgreSQL 18+. On older servers
// we assume the value PostgreSQL 18 ships as its default (100M dead tuples).
// On 18+ the live GUC is read and scaled by MAX_THRESHOLD_FACTOR so tables are
// picked up a little earlier than autovacuum would act on them.
pub const DEFAULT_VACUUM_MAX_THRESHOLD_PRE18: i64 = 100_000_000;
pub const MAX_THRESHOLD_FACTOR: f64 = 0.8;
pub const PG18_VERSION_NUM: i32 = 180000;

// Stale-stats (re-analyze) thresholds — defaults match PostgreSQL's autovacuum GUCs
pub const DEFAULT_ANALYZE_THRESHOLD: i64 = 50;
pub const DEFAULT_ANALYZE_SCALE_FACTOR: f64 = 0.1;

// Vacuum-horizon pre-check: an arbitrary "worth investigating" floor, not tied
// to a PostgreSQL GUC (unlike the wraparound/analyze/vacuum thresholds above) —
// there's no server-side equivalent to read live, so this is just a sane default.
pub const DEFAULT_XMIN_HORIZON_WARN_AGE: i64 = 1_000_000;

// I/O throttling (cost-based vacuum delay). Ranges match PostgreSQL's GUC limits:
// vacuum_cost_delay is a floating-point value in ms with range 0–100 (PostgreSQL 12+),
// vacuum_cost_limit is an integer with range 1–10000.
pub const MAX_VACUUM_COST_DELAY_MS: f64 = 100.0;
pub const MIN_VACUUM_COST_LIMIT: i32 = 1;
pub const MAX_VACUUM_COST_LIMIT: i32 = 10_000;

// The --gentle preset: PostgreSQL's historical conservative cost pair.
pub const GENTLE_VACUUM_COST_DELAY_MS: f64 = 10.0;
pub const GENTLE_VACUUM_COST_LIMIT: i32 = 200;

// Minimum supported PostgreSQL server version
// idle_session_timeout (set unconditionally in connection::connect()) requires PostgreSQL 14+
pub const MIN_SUPPORTED_PG_VERSION_NUM: i32 = 140000;
pub const MIN_SUPPORTED_PG_VERSION_LABEL: &str = "PostgreSQL 14";

// The tool's own logging schema — always excluded from maintenance so pg-maintainer
// never vacuums/analyzes its own logbook table.
pub const LOGBOOK_SCHEMA_NAME: &str = "maintainer_logbook";

// Replica-lag gating. The gate is off unless --max-replica-lag-seconds is given.
pub const DEFAULT_REPLICA_LAG_WAIT_SECONDS: u64 = 300;
pub const REPLICA_LAG_POLL_INTERVAL_SECONDS: u64 = 5;

// lock_timeout retry. 0 retries (the default) preserves the original behavior:
// a table that can't get its lock within lock_timeout is skipped immediately.
// The delay doubles after each retry, so the max total wait per table is bounded
// by MAX_LOCK_TIMEOUT_RETRIES retries at up to MAX_LOCK_TIMEOUT_RETRY_DELAY_MS each.
pub const DEFAULT_LOCK_TIMEOUT_RETRIES: u32 = 0;
pub const MAX_LOCK_TIMEOUT_RETRIES: u32 = 20;
pub const DEFAULT_LOCK_TIMEOUT_RETRY_DELAY_MS: u64 = 50;
pub const MAX_LOCK_TIMEOUT_RETRY_DELAY_MS: u64 = 60_000;

// Session lock_timeout. The default preserves the original fail-fast 10ms. 0 is
// rejected on purpose: PostgreSQL treats it as "wait forever".
pub const DEFAULT_LOCK_TIMEOUT_MS: u64 = 10;
pub const MAX_LOCK_TIMEOUT_MS: u64 = 60_000;
