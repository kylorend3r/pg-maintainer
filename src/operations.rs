use crate::config::{AUTOVACUUM_DISABLED_LIST_CAP, AUTOVACUUM_DISABLED_XID_AGE};
use crate::db_error::{self, ConnectionLost};
use crate::deadline;
use crate::logging::{LogContext, LogLevel, Logger};
use crate::policy::{self, Baseline, PolicyMode, PolicyRow, SessionTuning, WRAPAROUND_CEILING_PCT};
use crate::queries;
use crate::types::{
    AutovacuumDisabledTable, BloatTableInfo, ExplicitTable, FreezeTableInfo, HorizonObservation,
    LagGateVerdict, LagObservation, OperationSummary, OrderBy, ReplicaLagGate, RunPolicy,
    StandbyLag, TableInfo, VacuumOptions, XminHorizonBlocker,
};
use crate::vacuum_output;
use anyhow::{Context, Result};
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::watch;
use tokio_postgres::Client;
use tokio_postgres::error::SqlState;

/// Result of a table maintenance operation.
struct OperationResult {
    dead_tuples_before: Option<i64>,
    dead_tuples_reduced_approx: Option<i64>,
}

/// Log entry details for a maintenance operation.
struct LogEntry<'a> {
    schema: &'a str,
    table: &'a str,
    operation: &'a str,
    mode: &'a str,
    status: &'a str,
    dead_tuples_before: Option<i64>,
    dead_tuples_reduced_approx: Option<i64>,
    duration_ms: i64,
    error_message: Option<&'a str>,
}

// ─── Concurrency guard ────────────────────────────────────────────────────────

/// Try to acquire a session-scoped advisory lock for the given schema list.
/// The lock ID is derived from a hash of the concatenated schema names.
/// Returns Ok(()) if the lock was acquired; Err if another pg-maintainer instance
/// is already running against these schemas (lock is already held elsewhere).
/// The lock is automatically released when the connection closes.
pub async fn try_acquire_schema_lock(client: &Client, schemas: &[String]) -> Result<()> {
    let schemas_str = schemas.join(",");
    // Use hashtext() to convert the schema list to a 32-bit hash suitable for advisory locks
    let row = client
        .query_one("SELECT hashtext($1)::int AS lock_id", &[&schemas_str])
        .await
        .context("Failed to compute schema lock ID")?;

    let lock_id: i32 = row.get("lock_id");

    // pg_try_advisory_lock(int4) returns true if the lock was acquired, false if already held
    let row = client
        .query_one(
            "SELECT pg_try_advisory_lock($1::int) AS acquired",
            &[&lock_id],
        )
        .await
        .context("Failed to acquire advisory lock")?;

    let acquired: bool = row.get("acquired");
    if !acquired {
        return Err(anyhow::anyhow!(
            "Another pg-maintainer run is already active on schema(s): {schemas_str}. \
             Release the existing lock or wait for the other process to complete."
        ));
    }

    Ok(())
}

// ─── Logging to maintenance logbook ──────────────────────────────────────────────

/// Insert a maintenance operation log entry (only if not dry_run).
/// Logging failures are silently ignored to prevent operation failures.
async fn log_maintenance_operation(client: &Client, policy: RunPolicy, entry: LogEntry<'_>) {
    if policy.dry_run {
        return; // Don't log during dry-run
    }

    let params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[
        &entry.schema,
        &entry.table,
        &entry.operation,
        &entry.mode,
        &entry.status,
        &entry.dead_tuples_before,
        &entry.dead_tuples_reduced_approx,
        &entry.duration_ms,
        &entry.error_message,
        &policy.run_started_at,
    ];

    if client
        .execute(queries::INSERT_MAINTENANCE_LOG, params)
        .await
        .is_err()
    {
        // Silently ignore logging errors — they should not fail maintenance operations
    }
}

// ─── Discovery queries ────────────────────────────────────────────────────────

/// Returns tables in the given schemas that have never been vacuumed.
/// If `table` is Some, only that table is checked.
pub async fn find_never_vacuumed(
    client: &Client,
    schemas: &[String],
    table: Option<&str>,
    min_bytes: i64,
    max_bytes: i64,
    limit: i64,
    order_by: Option<OrderBy>,
) -> Result<Vec<TableInfo>> {
    // Vec<String> implements ToSql for array binding; &[String] does not.
    let schemas_vec: Vec<String> = schemas.to_vec();
    let rows = if let Some(tbl) = table {
        client
            .query(
                queries::FIND_NEVER_VACUUMED_TABLE,
                &[&schemas_vec, &tbl, &min_bytes, &max_bytes],
            )
            .await
            .context("Failed to query never-vacuumed tables")?
    } else {
        let query = match order_by {
            None => queries::FIND_NEVER_VACUUMED,
            Some(OrderBy::Size) => queries::FIND_NEVER_VACUUMED_BY_SIZE,
            Some(OrderBy::LastMaintained) => queries::FIND_NEVER_VACUUMED_BY_LAST_MAINTAINED,
        };
        client
            .query(query, &[&schemas_vec, &min_bytes, &max_bytes, &limit])
            .await
            .context("Failed to query never-vacuumed tables")?
    };

    Ok(rows
        .into_iter()
        .map(|row| TableInfo {
            schema_name: row.get("schemaname"),
            table_name: row.get("tablename"),
            n_live_tup: row.get("n_live_tup"),
            n_dead_tup: row.get("n_dead_tup"),
            size_bytes: row.get("size_bytes"),
            last_maintained: row.get("last_maintained"),
        })
        .collect())
}

/// Returns tables in the given schemas that have never been analyzed.
/// If `table` is Some, only that table is checked.
pub async fn find_never_analyzed(
    client: &Client,
    schemas: &[String],
    table: Option<&str>,
    min_bytes: i64,
    max_bytes: i64,
    limit: i64,
    order_by: Option<OrderBy>,
) -> Result<Vec<TableInfo>> {
    let schemas_vec: Vec<String> = schemas.to_vec();
    let rows = if let Some(tbl) = table {
        client
            .query(
                queries::FIND_NEVER_ANALYZED_TABLE,
                &[&schemas_vec, &tbl, &min_bytes, &max_bytes],
            )
            .await
            .context("Failed to query never-analyzed tables")?
    } else {
        let query = match order_by {
            None => queries::FIND_NEVER_ANALYZED,
            Some(OrderBy::Size) => queries::FIND_NEVER_ANALYZED_BY_SIZE,
            Some(OrderBy::LastMaintained) => queries::FIND_NEVER_ANALYZED_BY_LAST_MAINTAINED,
        };
        client
            .query(query, &[&schemas_vec, &min_bytes, &max_bytes, &limit])
            .await
            .context("Failed to query never-analyzed tables")?
    };

    Ok(rows
        .into_iter()
        .map(|row| TableInfo {
            schema_name: row.get("schemaname"),
            table_name: row.get("tablename"),
            n_live_tup: row.get("n_live_tup"),
            n_dead_tup: row.get("n_dead_tup"),
            size_bytes: row.get("size_bytes"),
            last_maintained: row.get("last_maintained"),
        })
        .collect())
}

/// Returns tables whose XID age exceeds `min_age`, ordered worst-first.
/// If `table` is Some, only that table is checked.
#[allow(clippy::too_many_arguments)]
pub async fn find_wraparound_candidates(
    client: &Client,
    schemas: &[String],
    min_age: i64,
    table: Option<&str>,
    min_bytes: i64,
    max_bytes: i64,
    limit: i64,
    order_by: Option<OrderBy>,
) -> Result<Vec<FreezeTableInfo>> {
    let schemas_vec: Vec<String> = schemas.to_vec();
    let rows = if let Some(tbl) = table {
        client
            .query(
                queries::FIND_WRAPAROUND_CANDIDATES_TABLE,
                &[&schemas_vec, &min_age, &tbl, &min_bytes, &max_bytes],
            )
            .await
            .context("Failed to query wraparound candidates")?
    } else {
        let query = match order_by {
            None => queries::FIND_WRAPAROUND_CANDIDATES,
            Some(OrderBy::Size) => queries::FIND_WRAPAROUND_CANDIDATES_BY_SIZE,
            Some(OrderBy::LastMaintained) => queries::FIND_WRAPAROUND_CANDIDATES_BY_LAST_MAINTAINED,
        };
        client
            .query(
                query,
                &[&schemas_vec, &min_age, &min_bytes, &max_bytes, &limit],
            )
            .await
            .context("Failed to query wraparound candidates")?
    };

    Ok(rows
        .into_iter()
        .map(|row| FreezeTableInfo {
            schema_name: row.get("schema_name"),
            table_name: row.get("table_name"),
            xid_age: row.get("xid_age"),
            freeze_max_age: row.get("freeze_max_age"),
            size_bytes: row.get("size_bytes"),
            last_maintained: row.get("last_maintained"),
        })
        .collect())
}

/// Returns tables with excessive dead tuples (bloat candidates).
/// If `table` is Some, only that table is checked.
#[allow(clippy::too_many_arguments)]
pub async fn find_bloat_candidates(
    client: &Client,
    schemas: &[String],
    table: Option<&str>,
    bloat_threshold_pct: f64,
    bloat_min_dead_tup: i64,
    min_bytes: i64,
    max_bytes: i64,
    limit: i64,
    order_by: Option<OrderBy>,
) -> Result<Vec<BloatTableInfo>> {
    let schemas_vec: Vec<String> = schemas.to_vec();
    let rows = if let Some(tbl) = table {
        client
            .query(
                queries::FIND_BLOAT_CANDIDATES_TABLE,
                &[
                    &schemas_vec,
                    &tbl,
                    &bloat_threshold_pct,
                    &bloat_min_dead_tup,
                    &min_bytes,
                    &max_bytes,
                ],
            )
            .await
            .context("Failed to query bloat candidates")?
    } else {
        let query = match order_by {
            None => queries::FIND_BLOAT_CANDIDATES,
            Some(OrderBy::Size) => queries::FIND_BLOAT_CANDIDATES_BY_SIZE,
            Some(OrderBy::LastMaintained) => queries::FIND_BLOAT_CANDIDATES_BY_LAST_MAINTAINED,
        };
        client
            .query(
                query,
                &[
                    &schemas_vec,
                    &bloat_threshold_pct,
                    &bloat_min_dead_tup,
                    &min_bytes,
                    &max_bytes,
                    &limit,
                ],
            )
            .await
            .context("Failed to query bloat candidates")?
    };

    Ok(rows
        .into_iter()
        .map(|row| BloatTableInfo {
            schema_name: row.get("schemaname"),
            table_name: row.get("tablename"),
            n_live_tup: row.get("n_live_tup"),
            n_dead_tup: row.get("n_dead_tup"),
            size_bytes: row.get("size_bytes"),
            last_maintained: row.get("last_maintained"),
        })
        .collect())
}

// ─── Settings reads ───────────────────────────────────────────────────────────

/// Returns the server's autovacuum_freeze_max_age as a transaction count.
/// Used to convert a percentage threshold into an absolute XID age.
pub async fn get_freeze_max_age(client: &Client) -> Result<i64> {
    let row = client
        .query_one(queries::GET_FREEZE_MAX_AGE, &[])
        .await
        .context("Failed to read autovacuum_freeze_max_age")?;
    Ok(row.get::<_, i64>(0))
}

/// Returns the server's autovacuum_vacuum_threshold and autovacuum_vacuum_scale_factor
/// as configured on the connected server.
pub async fn get_vacuum_settings(client: &Client) -> Result<(i64, f64)> {
    let row = client
        .query_one(queries::GET_VACUUM_SETTINGS, &[])
        .await
        .context("Failed to read autovacuum_vacuum settings")?;
    Ok((
        row.get::<_, i64>("vacuum_threshold"),
        row.get::<_, f64>("vacuum_scale_factor"),
    ))
}

/// Returns tables where dead tuples exceed the vacuum threshold formula.
/// If `table` is Some, only that table is checked.
#[allow(clippy::too_many_arguments)]
pub async fn find_needs_vacuum_candidates(
    client: &Client,
    schemas: &[String],
    table: Option<&str>,
    vacuum_threshold: i64,
    vacuum_scale_factor: f64,
    min_bytes: i64,
    max_bytes: i64,
    limit: i64,
    order_by: Option<OrderBy>,
) -> Result<Vec<crate::types::NeedsVacuumTableInfo>> {
    let schemas_vec: Vec<String> = schemas.to_vec();
    let rows = if let Some(tbl) = table {
        client
            .query(
                queries::FIND_NEEDS_VACUUM_TABLE,
                &[
                    &schemas_vec,
                    &tbl,
                    &vacuum_threshold,
                    &vacuum_scale_factor,
                    &min_bytes,
                    &max_bytes,
                ],
            )
            .await
            .context("Failed to query needs-vacuum candidates")?
    } else {
        let query = match order_by {
            None => queries::FIND_NEEDS_VACUUM,
            Some(OrderBy::Size) => queries::FIND_NEEDS_VACUUM_BY_SIZE,
            Some(OrderBy::LastMaintained) => queries::FIND_NEEDS_VACUUM_BY_LAST_MAINTAINED,
        };
        client
            .query(
                query,
                &[
                    &schemas_vec,
                    &vacuum_threshold,
                    &vacuum_scale_factor,
                    &min_bytes,
                    &max_bytes,
                    &limit,
                ],
            )
            .await
            .context("Failed to query needs-vacuum candidates")?
    };

    Ok(rows
        .into_iter()
        .map(|row| crate::types::NeedsVacuumTableInfo {
            schema_name: row.get("schemaname"),
            table_name: row.get("tablename"),
            n_live_tup: row.get("n_live_tup"),
            n_dead_tup: row.get("n_dead_tup"),
            size_bytes: row.get("size_bytes"),
            last_maintained: row.get("last_maintained"),
            via_max_threshold: false,
        })
        .collect())
}

/// Turns the server's autovacuum_vacuum_max_threshold (`None` on PostgreSQL < 18,
/// where the GUC does not exist) into the dead-tuple cap used by the
/// max-threshold discovery pass: the PG 18 default on older servers, otherwise
/// the GUC reduced by 20%. A GUC of -1 (cap disabled) yields -1.0 (no cap).
pub fn derive_max_threshold(guc: Option<i64>) -> f64 {
    match guc {
        None => crate::config::DEFAULT_VACUUM_MAX_THRESHOLD_PRE18 as f64,
        Some(v) if v < 0 => -1.0,
        Some(v) => v as f64 * crate::config::MAX_THRESHOLD_FACTOR,
    }
}

/// Resolves the max-threshold cap for the connected server: reads
/// autovacuum_vacuum_max_threshold on PostgreSQL 18+, assumes the PG 18 default
/// on older versions (see `derive_max_threshold`).
pub async fn get_vacuum_max_threshold(client: &Client, server_version_num: i32) -> Result<f64> {
    if server_version_num < crate::config::PG18_VERSION_NUM {
        return Ok(derive_max_threshold(None));
    }
    let row = client
        .query_one(queries::GET_VACUUM_MAX_THRESHOLD, &[])
        .await
        .context("Failed to read autovacuum_vacuum_max_threshold")?;
    Ok(derive_max_threshold(Some(row.get::<_, i64>(0))))
}

/// Returns tables autovacuum would act on, using per-table reloptions, the
/// (reduced) max-threshold cap and the insert threshold. Complements
/// `find_needs_vacuum_candidates`, whose flat formula ignores the cap on very
/// large tables. All returned rows have `via_max_threshold = true`; use
/// `merge_needs_vacuum_candidates` to combine and dedupe the two lists.
pub async fn find_needs_vacuum_max_threshold_candidates(
    client: &Client,
    schemas: &[String],
    table: Option<&str>,
    max_threshold: f64,
    server_version_num: i32,
    min_bytes: i64,
    max_bytes: i64,
) -> Result<Vec<crate::types::NeedsVacuumTableInfo>> {
    let query = if server_version_num >= crate::config::PG18_VERSION_NUM {
        queries::FIND_NEEDS_VACUUM_MAX_THR
    } else {
        queries::FIND_NEEDS_VACUUM_MAX_THR_PRE18
    };
    let schemas_vec: Vec<String> = schemas.to_vec();
    let rows = client
        .query(
            query,
            &[&schemas_vec, &max_threshold, &min_bytes, &max_bytes, &table],
        )
        .await
        .map_err(|e| {
            anyhow::anyhow!("Failed to query needs-vacuum max-threshold candidates: {e}")
        })?;

    Ok(rows
        .into_iter()
        .map(|row| crate::types::NeedsVacuumTableInfo {
            schema_name: row.get("schemaname"),
            table_name: row.get("tablename"),
            n_live_tup: row.get("n_live_tup"),
            n_dead_tup: row.get("n_dead_tup"),
            size_bytes: row.get("size_bytes"),
            last_maintained: row.get("last_maintained"),
            via_max_threshold: true,
        })
        .collect())
}

/// Combines the classic needs-vacuum candidates with the max-threshold pass,
/// keeping one entry per (schema, table) — the classic entry wins — then
/// re-applies `--order-by` (default: most dead tuples first) and `--limit`.
pub fn merge_needs_vacuum_candidates(
    classic: Vec<crate::types::NeedsVacuumTableInfo>,
    max_threshold: Vec<crate::types::NeedsVacuumTableInfo>,
    order_by: Option<OrderBy>,
    limit: i64,
) -> Vec<crate::types::NeedsVacuumTableInfo> {
    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    let mut merged: Vec<_> = classic
        .into_iter()
        .chain(max_threshold)
        .filter(|t| seen.insert((t.schema_name.clone(), t.table_name.clone())))
        .collect();

    match order_by {
        None => merged.sort_by_key(|t| std::cmp::Reverse(t.n_dead_tup)),
        Some(OrderBy::Size) => merged.sort_by_key(|t| std::cmp::Reverse(t.size_bytes)),
        // Option's Ord puts None (never maintained) first, matching NULLS FIRST.
        Some(OrderBy::LastMaintained) => merged.sort_by_key(|t| t.last_maintained),
    }
    merged.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    merged
}

/// Returns tables whose most recent VACUUM (manual or auto) is older than the
/// configured number of days. Never-vacuumed tables are excluded.
#[allow(clippy::too_many_arguments)]
pub async fn find_vacuum_overdue_candidates(
    client: &Client,
    schemas: &[String],
    table: Option<&str>,
    older_than_days: i32,
    min_bytes: i64,
    max_bytes: i64,
    limit: i64,
) -> Result<Vec<crate::types::OverdueVacuumTableInfo>> {
    let schemas_vec: Vec<String> = schemas.to_vec();
    let rows = if let Some(tbl) = table {
        client
            .query(
                queries::FIND_VACUUM_OVERDUE_TABLE,
                &[&schemas_vec, &tbl, &older_than_days, &min_bytes, &max_bytes],
            )
            .await
            .context("Failed to query vacuum-overdue candidates")?
    } else {
        client
            .query(
                queries::FIND_VACUUM_OVERDUE,
                &[
                    &schemas_vec,
                    &older_than_days,
                    &min_bytes,
                    &max_bytes,
                    &limit,
                ],
            )
            .await
            .context("Failed to query vacuum-overdue candidates")?
    };

    Ok(rows
        .into_iter()
        .map(|row| crate::types::OverdueVacuumTableInfo {
            schema_name: row.get("schemaname"),
            table_name: row.get("tablename"),
            n_live_tup: row.get("n_live_tup"),
            n_dead_tup: row.get("n_dead_tup"),
            days_since_vacuum: row.get("days_since_vacuum"),
        })
        .collect())
}

/// Returns tables whose most recent ANALYZE (manual or auto) is older than the
/// configured number of days. Never-analyzed tables are excluded.
#[allow(clippy::too_many_arguments)]
pub async fn find_analyze_overdue_candidates(
    client: &Client,
    schemas: &[String],
    table: Option<&str>,
    older_than_days: i32,
    min_bytes: i64,
    max_bytes: i64,
    limit: i64,
) -> Result<Vec<crate::types::OverdueAnalyzeTableInfo>> {
    let schemas_vec: Vec<String> = schemas.to_vec();
    let rows = if let Some(tbl) = table {
        client
            .query(
                queries::FIND_ANALYZE_OVERDUE_TABLE,
                &[&schemas_vec, &tbl, &older_than_days, &min_bytes, &max_bytes],
            )
            .await
            .context("Failed to query analyze-overdue candidates")?
    } else {
        client
            .query(
                queries::FIND_ANALYZE_OVERDUE,
                &[
                    &schemas_vec,
                    &older_than_days,
                    &min_bytes,
                    &max_bytes,
                    &limit,
                ],
            )
            .await
            .context("Failed to query analyze-overdue candidates")?
    };

    Ok(rows
        .into_iter()
        .map(|row| crate::types::OverdueAnalyzeTableInfo {
            schema_name: row.get("schemaname"),
            table_name: row.get("tablename"),
            n_live_tup: row.get("n_live_tup"),
            n_mod_since_analyze: row.get("n_mod_since_analyze"),
            days_since_analyze: row.get("days_since_analyze"),
        })
        .collect())
}

// ─── Active vacuum detection ──────────────────────────────────────────────────

/// Returns the PIDs of any VACUUM or autovacuum workers currently running on
/// the given table, along with backend_type so the caller can distinguish
/// autovacuum workers from manual VACUUM sessions.
async fn find_active_vacuums(
    client: &Client,
    schema: &str,
    table: &str,
) -> Result<Vec<(i32, String)>> {
    let rows = client
        .query(queries::FIND_ACTIVE_VACUUMS_ON_TABLE, &[&schema, &table])
        .await
        .map_err(|e| {
            anyhow::anyhow!("Failed to check active vacuums on \"{schema}\".\"{table}\" : {e}")
        })?;
    Ok(rows
        .into_iter()
        .map(|row| {
            (
                row.get::<_, i32>("pid"),
                row.get::<_, String>("backend_type"),
            )
        })
        .collect())
}

/// Terminate the given backend PIDs via pg_terminate_backend().
async fn terminate_backends(client: &Client, pids: &[i32]) -> Result<()> {
    for pid in pids {
        client
            .execute("SELECT pg_terminate_backend($1)", &[pid])
            .await
            .with_context(|| format!("pg_terminate_backend({pid}) failed"))?;
    }
    Ok(())
}

// ─── Lock timeout detection ───────────────────────────────────────────────────

/// Returns true when a table operation error was caused by lock_timeout
/// (SQLSTATE 55P03, "canceling statement due to lock timeout").
fn is_lock_timeout(err: &tokio_postgres::Error) -> bool {
    err.code() == Some(&SqlState::LOCK_NOT_AVAILABLE)
}

/// Skip message for a table whose lock could not be acquired within lock_timeout.
fn lock_timeout_skip_message(policy: RunPolicy, schema: &str, table: &str) -> String {
    if policy.lock_timeout_retries > 0 && deadline::passed(policy.deadline) {
        return format!(
            "Skipping \"{schema}\".\"{table}\" — deadline reached while retrying for its lock"
        );
    }
    let retries = if policy.lock_timeout_retries > 0 {
        format!(" after {} retries", policy.lock_timeout_retries)
    } else {
        String::new()
    };
    format!(
        "Skipping \"{schema}\".\"{table}\" — could not acquire lock within {}ms{retries}",
        policy
            .tuning
            .and_then(|t| t
                .settings_for(schema, table)
                .into_iter()
                .find(|s| s.name == "lock_timeout"))
            .map_or_else(|| policy.lock_timeout_ms.to_string(), |s| s.value)
    )
}

/// How a failed table operation should be handled.
enum OpErrorKind {
    LockTimeout,
    ConnectionLost,
    /// The statement was cancelled or its session terminated because a shutdown
    /// was requested (pg_cancel_backend / pg_terminate_backend).
    ShutdownInterrupted,
    Other,
}

/// Classify a table-operation error. With a shutdown requested, a cancelled
/// statement or a dropped session is the expected outcome and takes priority
/// over the lost-connection handling.
fn classify_op_error(e: &tokio_postgres::Error, shutdown_requested: bool) -> OpErrorKind {
    let lost = db_error::is_connection_lost_pg(e);
    if shutdown_requested && (lost || e.code() == Some(&SqlState::QUERY_CANCELED)) {
        OpErrorKind::ShutdownInterrupted
    } else if lost {
        OpErrorKind::ConnectionLost
    } else if is_lock_timeout(e) {
        OpErrorKind::LockTimeout
    } else {
        OpErrorKind::Other
    }
}

/// Record a table whose statement was stopped by a shutdown. The logbook row is
/// written only if the session survived (a cancel keeps it, a terminate does not).
#[allow(clippy::too_many_arguments)]
async fn handle_shutdown_interrupt(
    client: &Client,
    logger: &Logger,
    policy: RunPolicy,
    summary: &mut OperationSummary,
    schema: &str,
    table: &str,
    operation: &str,
    mode: &str,
    duration_ms: i64,
) {
    let cause = if deadline::interrupted() {
        "deadline"
    } else {
        "shutdown"
    };
    let message = format!("cancelled by {cause}");
    logger.log(
        LogLevel::Warning,
        &format!(
            "\"{schema}\".\"{table}\" interrupted by {cause} (statement cancelled); safe to re-run"
        ),
    );
    summary.skipped += 1;
    if !client.is_closed() {
        log_maintenance_operation(
            client,
            policy,
            LogEntry {
                schema,
                table,
                operation,
                mode,
                status: STATUS_CANCELLED,
                dead_tuples_before: None,
                dead_tuples_reduced_approx: None,
                duration_ms,
                error_message: Some(&message),
            },
        )
        .await;
    }
}

/// Log the lost connection once and build the error that aborts the run.
fn connection_lost_error(
    logger: &Logger,
    operation: &str,
    schema: &str,
    table: &str,
    position: Option<(usize, usize)>,
    cause: &str,
) -> anyhow::Error {
    let lost = ConnectionLost {
        operation: operation.to_string(),
        schema: schema.to_string(),
        table: table.to_string(),
        position,
        cause: cause.to_string(),
    };
    logger.log_always(LogLevel::Error, &lost.to_string());
    anyhow::Error::new(lost)
}

/// Retry `op` when it fails on lock_timeout, up to `policy.lock_timeout_retries`
/// times, waiting `policy.lock_timeout_retry_delay_ms` before the first retry and
/// doubling the delay after each subsequent one. With the default of 0 retries,
/// `op` runs exactly once, matching the original fail-fast behavior.
///
/// A non-lock_timeout error, or a lock_timeout error once retries are exhausted,
/// is returned as-is so the caller's existing skip/fail handling runs unchanged.
/// A shutdown signal received while waiting between retries also returns the
/// lock_timeout error immediately — the table is recorded as skipped, and the
/// caller's loop stops after it on the next shutdown check.
async fn with_lock_timeout_retry<F, Fut>(
    client: &Client,
    mut policy: RunPolicy,
    schema: &str,
    table: &str,
    logger: &Logger,
    shutdown_rx: &mut watch::Receiver<bool>,
    op: F,
) -> Result<OperationResult, tokio_postgres::Error>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<OperationResult, tokio_postgres::Error>>,
{
    let settings = policy
        .tuning
        .map(|t| t.settings_for(schema, table))
        .unwrap_or_default();
    for setting in &settings {
        apply_setting(client, setting.name, &setting.value, logger).await;
        logger.log(
            LogLevel::Info,
            &format!(
                "\"{schema}\".\"{table}\": {} = {} (table policy)",
                setting.name, setting.value
            ),
        );
    }
    // Used in the retry messages below.
    policy.tuning = None;

    let result = retry_on_lock_timeout(policy, schema, table, logger, shutdown_rx, op).await;

    // Restore, so one table's override cannot leak into the next.
    for setting in &settings {
        if !client.is_closed() {
            apply_setting(client, setting.name, &setting.restore, logger).await;
        }
    }
    result
}

async fn apply_setting(client: &Client, name: &str, value: &str, logger: &Logger) {
    if let Err(e) = client
        .execute(queries::SET_SESSION_SETTING, &[&name, &value])
        .await
    {
        logger.log(
            LogLevel::Warning,
            &format!("Could not set {name} = {value}: {e}"),
        );
    }
}

async fn retry_on_lock_timeout<F, Fut>(
    policy: RunPolicy,
    schema: &str,
    table: &str,
    logger: &Logger,
    shutdown_rx: &mut watch::Receiver<bool>,
    op: F,
) -> Result<OperationResult, tokio_postgres::Error>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<OperationResult, tokio_postgres::Error>>,
{
    let mut delay_ms = policy.lock_timeout_retry_delay_ms;
    let mut attempt = 0;
    loop {
        let err = match op().await {
            Ok(result) => return Ok(result),
            Err(e) => e,
        };
        if !is_lock_timeout(&err) || attempt >= policy.lock_timeout_retries {
            return Err(err);
        }
        // Retries cut short by the deadline leave this table as unfinished work.
        if deadline::passed(policy.deadline) {
            deadline::reach(logger, 1);
            return Err(err);
        }
        if *shutdown_rx.borrow() {
            return Err(err);
        }
        attempt += 1;
        logger.log(
            LogLevel::Warning,
            &format!(
                "\"{schema}\".\"{table}\" hit lock_timeout — retrying ({attempt}/{}) in {delay_ms}ms",
                policy.lock_timeout_retries
            ),
        );
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => {}
            // A hard deadline also signals shutdown; it is handled below.
            _ = shutdown_rx.changed() => {
                if !deadline::passed(policy.deadline) {
                    return Err(err);
                }
            }
            _ = deadline::wait(policy.deadline) => {}
        }
        if deadline::passed(policy.deadline) {
            deadline::reach(logger, 1);
            return Err(err);
        }
        delay_ms = delay_ms.saturating_mul(2);
    }
}

// ─── Individual table operations ──────────────────────────────────────────────

/// Double any embedded `"` so an identifier can't break out of its quoting.
fn quote_ident(s: &str) -> String {
    s.replace('"', "\"\"")
}

/// Append the `PARALLEL n` clause when one was requested.
fn push_parallel(opts: &mut Vec<String>, v: VacuumOptions) {
    if let Some(n) = v.parallel {
        opts.push(format!("PARALLEL {n}"));
    }
}

fn vacuum_statement(opts: &[String], schema: &str, table: &str) -> String {
    format!(
        "VACUUM ({}) \"{}\".\"{}\"",
        opts.join(", "),
        quote_ident(schema),
        quote_ident(table)
    )
}

/// VACUUM statement for the regular (non-freeze) modes.
fn vacuum_sql(schema: &str, table: &str, vacuum_opts: VacuumOptions) -> String {
    let mut opts = vec!["VERBOSE".to_string()];
    if !vacuum_opts.truncate {
        opts.push("TRUNCATE FALSE".to_string());
    }
    if vacuum_opts.disable_page_skipping {
        opts.push("DISABLE_PAGE_SKIPPING".to_string());
    }
    if vacuum_opts.skip_locked {
        opts.push("SKIP_LOCKED".to_string());
    }
    match vacuum_opts.index_cleanup {
        Some(true) => opts.push("INDEX_CLEANUP TRUE".to_string()),
        Some(false) => opts.push("INDEX_CLEANUP FALSE".to_string()),
        None => {}
    }
    push_parallel(&mut opts, vacuum_opts);
    vacuum_statement(&opts, schema, table)
}

/// VACUUM FREEZE statement for prevent-wraparound.
/// INDEX_CLEANUP FALSE avoids index bloat during aggressive freeze passes.
/// VERBOSE surfaces progress notices to the PostgreSQL log.
fn freeze_sql(schema: &str, table: &str, vacuum_opts: VacuumOptions) -> String {
    let mut opts = vec!["VERBOSE".to_string(), "FREEZE".to_string()];
    match vacuum_opts.index_cleanup {
        Some(true) => opts.push("INDEX_CLEANUP TRUE".to_string()),
        Some(false) | None => opts.push("INDEX_CLEANUP FALSE".to_string()),
    }
    if !vacuum_opts.truncate {
        opts.push("TRUNCATE FALSE".to_string());
    }
    if vacuum_opts.disable_page_skipping {
        opts.push("DISABLE_PAGE_SKIPPING".to_string());
    }
    if vacuum_opts.skip_locked {
        opts.push("SKIP_LOCKED".to_string());
    }
    push_parallel(&mut opts, vacuum_opts);
    vacuum_statement(&opts, schema, table)
}

/// VACUUM (ANALYZE) statement for --also-tables.
fn vacuum_analyze_sql(schema: &str, table: &str, vacuum_opts: VacuumOptions) -> String {
    let mut opts = vec!["VERBOSE".to_string(), "ANALYZE".to_string()];
    if !vacuum_opts.truncate {
        opts.push("TRUNCATE FALSE".to_string());
    }
    if vacuum_opts.disable_page_skipping {
        opts.push("DISABLE_PAGE_SKIPPING".to_string());
    }
    if vacuum_opts.skip_locked {
        opts.push("SKIP_LOCKED".to_string());
    }
    match vacuum_opts.index_cleanup {
        Some(true) => opts.push("INDEX_CLEANUP TRUE".to_string()),
        Some(false) => opts.push("INDEX_CLEANUP FALSE".to_string()),
        None => {}
    }
    push_parallel(&mut opts, vacuum_opts);
    vacuum_statement(&opts, schema, table)
}

async fn vacuum_table(
    client: &Client,
    schema: &str,
    table: &str,
    vacuum_opts: VacuumOptions,
) -> Result<OperationResult, tokio_postgres::Error> {
    // Get dead tuple count before VACUUM
    let dead_before: i64 = client
        .query_one(queries::GET_DEAD_TUPLE_COUNT, &[&schema, &table])
        .await?
        .get(0);

    let sql = vacuum_sql(schema, table, vacuum_opts);
    client.execute(&sql, &[]).await?;

    // Get dead tuple count after VACUUM
    let dead_after: i64 = client
        .query_one(queries::GET_DEAD_TUPLE_COUNT, &[&schema, &table])
        .await?
        .get(0);

    let reduced = vacuum_output::estimate_dead_tuples_reduced(dead_before, dead_after);
    Ok(OperationResult {
        dead_tuples_before: if dead_before > 0 {
            Some(dead_before)
        } else {
            None
        },
        dead_tuples_reduced_approx: reduced,
    })
}

async fn analyze_table(
    client: &Client,
    schema: &str,
    table: &str,
) -> Result<OperationResult, tokio_postgres::Error> {
    let sql = format!(
        "ANALYZE \"{}\".\"{}\"",
        quote_ident(schema),
        quote_ident(table)
    );
    client.execute(&sql, &[]).await?;
    Ok(OperationResult {
        dead_tuples_before: None,
        dead_tuples_reduced_approx: None,
    })
}

async fn freeze_table(
    client: &Client,
    schema: &str,
    table: &str,
    vacuum_opts: VacuumOptions,
) -> Result<OperationResult, tokio_postgres::Error> {
    let sql = freeze_sql(schema, table, vacuum_opts);
    client.execute(&sql, &[]).await?;
    Ok(OperationResult {
        dead_tuples_before: None,
        dead_tuples_reduced_approx: None,
    })
}

// ─── Shared active-vacuum gate ────────────────────────────────────────────────

/// Check for active vacuums on `schema`.`table`.
///
/// Returns `true` if the caller should proceed with the operation, `false` if
/// the table should be skipped (recorded in `summary.skipped`).
///
/// Autovacuum workers are always terminated unconditionally (no --force needed).
/// Manual VACUUM sessions are only terminated if `force` is set; otherwise the
/// table is skipped.
///
/// In dry-run mode nothing is terminated; the function only logs what would happen
/// and still returns `true` when actions would proceed or `false` when the table
/// would be skipped.
async fn handle_active_vacuums(
    client: &Client,
    schema: &str,
    table: &str,
    policy: RunPolicy,
    logger: &Arc<Logger>,
    summary: &mut OperationSummary,
) -> Result<bool> {
    let active_sessions = find_active_vacuums(client, schema, table).await?;
    if active_sessions.is_empty() {
        return Ok(true); // no conflict — proceed
    }

    // If --skip-active-vacuum is set, always skip this table
    if policy.skip_active_vacuum {
        logger.log(
            LogLevel::Warning,
            &format!(
                "Skipping \"{}\".\"{}\" — {} active VACUUM session(s) found (--skip-active-vacuum)",
                schema,
                table,
                active_sessions.len()
            ),
        );
        summary.skipped += 1;
        return Ok(false);
    }

    let autovacuum_pids: Vec<i32> = active_sessions
        .iter()
        .filter(|(_, backend_type)| backend_type == BACKEND_TYPE_AUTOVACUUM_WORKER)
        .map(|(pid, _)| *pid)
        .collect();
    let manual_pids: Vec<i32> = active_sessions
        .iter()
        .filter(|(_, backend_type)| backend_type != BACKEND_TYPE_AUTOVACUUM_WORKER)
        .map(|(pid, _)| *pid)
        .collect();

    // Always terminate autovacuum workers
    if !autovacuum_pids.is_empty() {
        if policy.dry_run {
            logger.log(
                LogLevel::Warning,
                &format!(
                    "[DRY RUN] Would terminate {} autovacuum worker(s) on \"{}\".\"{}\" then proceed",
                    autovacuum_pids.len(),
                    schema,
                    table
                ),
            );
        } else {
            terminate_backends(client, &autovacuum_pids).await?;
            logger.log(
                LogLevel::Warning,
                &format!(
                    "Terminated {} autovacuum worker(s) on \"{}\".\"{}\"",
                    autovacuum_pids.len(),
                    schema,
                    table
                ),
            );
        }
    }

    // Manual VACUUM sessions gate on --force
    if !manual_pids.is_empty() {
        if policy.force {
            if policy.dry_run {
                logger.log(
                    LogLevel::Warning,
                    &format!(
                        "[DRY RUN] Would terminate {} manual VACUUM session(s) on \"{}\".\"{}\" then proceed",
                        manual_pids.len(),
                        schema,
                        table
                    ),
                );
            } else {
                terminate_backends(client, &manual_pids).await?;
                logger.log(
                    LogLevel::Warning,
                    &format!(
                        "Terminated {} manual VACUUM session(s) on \"{}\".\"{}\" (--force)",
                        manual_pids.len(),
                        schema,
                        table
                    ),
                );
            }
            Ok(true) // proceed
        } else {
            logger.log(
                LogLevel::Warning,
                &format!(
                    "Skipping \"{}\".\"{}\" — {} manual VACUUM session(s) running \
                     (use --force to terminate and proceed)",
                    schema,
                    table,
                    manual_pids.len()
                ),
            );
            summary.skipped += 1;
            Ok(false) // skip this table
        }
    } else {
        Ok(true) // autovacuum(s) terminated, no manual conflicts — proceed
    }
}

// ─── Operation runners ────────────────────────────────────────────────────────

const STATUS_SUCCESS: &str = "success";
const STATUS_ERROR: &str = "error";
const STATUS_CANCELLED: &str = "cancelled";
const STATUS_POLICY_SKIP: &str = "policy_skip";

const OP_VACUUM: &str = "VACUUM";
const OP_ANALYZE: &str = "ANALYZE";
const OP_FREEZE: &str = "VACUUM FREEZE";
const OP_BLOAT: &str = "VACUUM (BLOAT)";
const OP_NEEDS_VACUUM: &str = "VACUUM (NEEDS VACUUM)";
const OP_VACUUM_OVERDUE: &str = "VACUUM (OVERDUE)";
const OP_ANALYZE_OVERDUE: &str = "ANALYZE (OVERDUE)";
const BACKEND_TYPE_AUTOVACUUM_WORKER: &str = "autovacuum worker";

/// Vacuum all tables that have never been vacuumed.
/// If `force` is true, active vacuums on the table are terminated before starting.
/// Otherwise tables with an active vacuum are skipped.
pub async fn run_vacuum_never_vacuumed(
    client: &Client,
    tables: &[TableInfo],
    policy: RunPolicy,
    logger: &Arc<Logger>,
    shutdown_rx: &mut watch::Receiver<bool>,
    vacuum_opts: VacuumOptions,
    lag_gate: Option<&ReplicaLagGate>,
) -> Result<OperationSummary> {
    let mut summary = OperationSummary {
        total: tables.len(),
        ..Default::default()
    };

    if tables.is_empty() {
        logger.log(LogLevel::Success, "No never-vacuumed tables found.");
        return Ok(summary);
    }

    logger.log(
        LogLevel::Info,
        &format!("Found {} never-vacuumed table(s).", tables.len()),
    );

    for (i, t) in tables.iter().enumerate() {
        if client.is_closed() {
            return Err(connection_lost_error(
                logger,
                OP_VACUUM,
                &t.schema_name,
                &t.table_name,
                Some((i + 1, tables.len())),
                "connection closed",
            ));
        }
        // Check if shutdown was requested
        if deadline::passed(policy.deadline) {
            deadline::reach(logger, tables.len() - i);
            break;
        }
        if *shutdown_rx.borrow() {
            logger.log(
                LogLevel::Warning,
                "Shutdown signal received — stopping after current table.",
            );
            break;
        }
        if let Some(gate) = lag_gate {
            match wait_for_replica_lag(
                client,
                gate,
                &t.schema_name,
                &t.table_name,
                policy,
                logger,
                shutdown_rx,
            )
            .await?
            {
                LagGateVerdict::Proceed => {}
                LagGateVerdict::SkipTable => {
                    summary.skipped += 1;
                    continue;
                }
                LagGateVerdict::ShutdownRequested => break,
                LagGateVerdict::DeadlineReached => {
                    deadline::reach(logger, tables.len() - i);
                    break;
                }
            }
        }

        let proceed = handle_active_vacuums(
            client,
            &t.schema_name,
            &t.table_name,
            policy,
            logger,
            &mut summary,
        )
        .await?;

        if !proceed {
            continue;
        }

        if policy.dry_run {
            logger.log(
                LogLevel::Info,
                &format!(
                    "[DRY RUN] Would run: VACUUM \"{}\".\"{}\"  (live={}, dead={})",
                    t.schema_name, t.table_name, t.n_live_tup, t.n_dead_tup
                ),
            );
            continue;
        }

        logger.log_table_start(
            i + 1,
            tables.len(),
            &t.schema_name,
            &t.table_name,
            OP_VACUUM,
        );
        let start = Instant::now();
        match with_lock_timeout_retry(
            client,
            policy,
            &t.schema_name,
            &t.table_name,
            logger,
            shutdown_rx,
            || vacuum_table(client, &t.schema_name, &t.table_name, vacuum_opts),
        )
        .await
        {
            Ok(result) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                logger.log_table_success(&t.schema_name, &t.table_name, OP_VACUUM, start.elapsed());
                if let Some(n) = result.dead_tuples_reduced_approx {
                    let msg = vacuum_output::format_dead_tuple_change(
                        "VACUUM",
                        &t.schema_name,
                        &t.table_name,
                        n,
                    );
                    let level = if n == 0 {
                        LogLevel::Warning
                    } else {
                        LogLevel::Info
                    };
                    logger.log(level, &msg);
                }
                log_maintenance_operation(
                    client,
                    policy,
                    LogEntry {
                        schema: &t.schema_name,
                        table: &t.table_name,
                        operation: "VACUUM",
                        mode: "never-vacuumed",
                        status: STATUS_SUCCESS,
                        dead_tuples_before: result.dead_tuples_before,
                        dead_tuples_reduced_approx: result.dead_tuples_reduced_approx,
                        duration_ms,
                        error_message: None,
                    },
                )
                .await;
                summary.succeeded += 1;
            }
            Err(e) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                match classify_op_error(&e, *shutdown_rx.borrow()) {
                    OpErrorKind::ConnectionLost => {
                        return Err(connection_lost_error(
                            logger,
                            OP_VACUUM,
                            &t.schema_name,
                            &t.table_name,
                            Some((i + 1, tables.len())),
                            &db_error::describe_pg_error(&e),
                        ));
                    }
                    OpErrorKind::ShutdownInterrupted => {
                        handle_shutdown_interrupt(
                            client,
                            logger,
                            policy,
                            &mut summary,
                            &t.schema_name,
                            &t.table_name,
                            "VACUUM",
                            "never-vacuumed",
                            duration_ms,
                        )
                        .await;
                        if deadline::interrupted() {
                            deadline::reach(logger, tables.len() - i - 1);
                        }
                        break;
                    }
                    OpErrorKind::LockTimeout | OpErrorKind::Other => {}
                }
                if is_lock_timeout(&e) {
                    logger.log(
                        LogLevel::Warning,
                        &lock_timeout_skip_message(policy, &t.schema_name, &t.table_name),
                    );
                    summary.skipped += 1;
                } else {
                    logger.log_table_failed(
                        &t.schema_name,
                        &t.table_name,
                        OP_VACUUM,
                        &e.to_string(),
                    );
                    log_maintenance_operation(
                        client,
                        policy,
                        LogEntry {
                            schema: &t.schema_name,
                            table: &t.table_name,
                            operation: "VACUUM",
                            mode: "never-vacuumed",
                            status: STATUS_ERROR,
                            dead_tuples_before: None,
                            dead_tuples_reduced_approx: None,
                            duration_ms,
                            error_message: Some(&e.to_string()),
                        },
                    )
                    .await;
                    summary.failed += 1;
                }
            }
        }
    }

    Ok(summary)
}

/// Analyze all tables that have never been analyzed.
/// If `table` is Some, only that table is checked and (if eligible) analyzed.
/// If `force` is true, active vacuums on the table are terminated before starting.
/// Otherwise tables with an active vacuum are skipped.
#[allow(clippy::too_many_arguments)]
pub async fn run_analyze_never_analyzed(
    client: &Client,
    tables: &[TableInfo],
    policy: RunPolicy,
    logger: &Arc<Logger>,
    shutdown_rx: &mut watch::Receiver<bool>,
    lag_gate: Option<&ReplicaLagGate>,
) -> Result<OperationSummary> {
    let mut summary = OperationSummary {
        total: tables.len(),
        ..Default::default()
    };

    if tables.is_empty() {
        logger.log(LogLevel::Success, "No never-analyzed tables found.");
        return Ok(summary);
    }

    logger.log(
        LogLevel::Info,
        &format!("Found {} never-analyzed table(s).", tables.len()),
    );

    for (i, t) in tables.iter().enumerate() {
        if client.is_closed() {
            return Err(connection_lost_error(
                logger,
                OP_ANALYZE,
                &t.schema_name,
                &t.table_name,
                Some((i + 1, tables.len())),
                "connection closed",
            ));
        }
        // Check if shutdown was requested
        if deadline::passed(policy.deadline) {
            deadline::reach(logger, tables.len() - i);
            break;
        }
        if *shutdown_rx.borrow() {
            logger.log(
                LogLevel::Warning,
                "Shutdown signal received — stopping after current table.",
            );
            break;
        }
        if let Some(gate) = lag_gate {
            match wait_for_replica_lag(
                client,
                gate,
                &t.schema_name,
                &t.table_name,
                policy,
                logger,
                shutdown_rx,
            )
            .await?
            {
                LagGateVerdict::Proceed => {}
                LagGateVerdict::SkipTable => {
                    summary.skipped += 1;
                    continue;
                }
                LagGateVerdict::ShutdownRequested => break,
                LagGateVerdict::DeadlineReached => {
                    deadline::reach(logger, tables.len() - i);
                    break;
                }
            }
        }

        let proceed = handle_active_vacuums(
            client,
            &t.schema_name,
            &t.table_name,
            policy,
            logger,
            &mut summary,
        )
        .await?;

        if !proceed {
            continue;
        }

        if policy.dry_run {
            logger.log(
                LogLevel::Info,
                &format!(
                    "[DRY RUN] Would run: ANALYZE \"{}\".\"{}\"  (live={})",
                    t.schema_name, t.table_name, t.n_live_tup
                ),
            );
            continue;
        }

        logger.log_table_start(
            i + 1,
            tables.len(),
            &t.schema_name,
            &t.table_name,
            OP_ANALYZE,
        );
        let start = Instant::now();
        match with_lock_timeout_retry(
            client,
            policy,
            &t.schema_name,
            &t.table_name,
            logger,
            shutdown_rx,
            || analyze_table(client, &t.schema_name, &t.table_name),
        )
        .await
        {
            Ok(result) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                logger.log_table_success(
                    &t.schema_name,
                    &t.table_name,
                    OP_ANALYZE,
                    start.elapsed(),
                );
                log_maintenance_operation(
                    client,
                    policy,
                    LogEntry {
                        schema: &t.schema_name,
                        table: &t.table_name,
                        operation: "ANALYZE",
                        mode: "never-analyzed",
                        status: STATUS_SUCCESS,
                        dead_tuples_before: result.dead_tuples_before,
                        dead_tuples_reduced_approx: result.dead_tuples_reduced_approx,
                        duration_ms,
                        error_message: None,
                    },
                )
                .await;
                summary.succeeded += 1;
            }
            Err(e) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                match classify_op_error(&e, *shutdown_rx.borrow()) {
                    OpErrorKind::ConnectionLost => {
                        return Err(connection_lost_error(
                            logger,
                            OP_ANALYZE,
                            &t.schema_name,
                            &t.table_name,
                            Some((i + 1, tables.len())),
                            &db_error::describe_pg_error(&e),
                        ));
                    }
                    OpErrorKind::ShutdownInterrupted => {
                        handle_shutdown_interrupt(
                            client,
                            logger,
                            policy,
                            &mut summary,
                            &t.schema_name,
                            &t.table_name,
                            "ANALYZE",
                            "never-analyzed",
                            duration_ms,
                        )
                        .await;
                        if deadline::interrupted() {
                            deadline::reach(logger, tables.len() - i - 1);
                        }
                        break;
                    }
                    OpErrorKind::LockTimeout | OpErrorKind::Other => {}
                }
                if is_lock_timeout(&e) {
                    logger.log(
                        LogLevel::Warning,
                        &lock_timeout_skip_message(policy, &t.schema_name, &t.table_name),
                    );
                    summary.skipped += 1;
                } else {
                    logger.log_table_failed(
                        &t.schema_name,
                        &t.table_name,
                        OP_ANALYZE,
                        &e.to_string(),
                    );
                    log_maintenance_operation(
                        client,
                        policy,
                        LogEntry {
                            schema: &t.schema_name,
                            table: &t.table_name,
                            operation: "ANALYZE",
                            mode: "never-analyzed",
                            status: STATUS_ERROR,
                            dead_tuples_before: None,
                            dead_tuples_reduced_approx: None,
                            duration_ms,
                            error_message: Some(&e.to_string()),
                        },
                    )
                    .await;
                    summary.failed += 1;
                }
            }
        }
    }

    Ok(summary)
}

/// Format a byte count as a human-readable kB/MB/GB string, for log lines.
fn format_bytes_readable(bytes: i64) -> String {
    crate::connection::format_kb_readable(bytes / 1024)
}

/// Format an optional last-maintained timestamp as "never" or "N.N days ago", for log lines.
fn format_last_maintained(last_maintained: Option<std::time::SystemTime>) -> String {
    match last_maintained {
        None => "never".to_string(),
        Some(t) => match std::time::SystemTime::now().duration_since(t) {
            Ok(elapsed) => format!("{:.1} days ago", elapsed.as_secs_f64() / 86400.0),
            Err(_) => "just now".to_string(),
        },
    }
}

/// Run VACUUM (VERBOSE, FREEZE, INDEX_CLEANUP FALSE) on all wraparound candidates.
/// If `force` is true, active vacuums on the table are terminated before starting.
/// Otherwise tables with an active vacuum are skipped.
pub async fn run_freeze_wraparound(
    client: &Client,
    tables: &[FreezeTableInfo],
    policy: RunPolicy,
    logger: &Arc<Logger>,
    shutdown_rx: &mut watch::Receiver<bool>,
    vacuum_opts: VacuumOptions,
    lag_gate: Option<&ReplicaLagGate>,
) -> Result<OperationSummary> {
    let mut summary = OperationSummary {
        total: tables.len(),
        ..Default::default()
    };

    if tables.is_empty() {
        logger.log(
            LogLevel::Success,
            "No wraparound candidates found — all tables are safely within the freeze window.",
        );
        return Ok(summary);
    }

    logger.log(
        LogLevel::Warning,
        &format!(
            "Found {} wraparound candidate(s) — these tables need immediate VACUUM FREEZE.",
            tables.len()
        ),
    );

    for t in tables {
        logger.log_with_context(
            LogLevel::Warning,
            &format!(
                "Wraparound candidate: \"{}\".\"{}\" — XID age {} ({:.1}% of freeze_max_age {}), size={}, last_maintained={}",
                t.schema_name,
                t.table_name,
                t.xid_age,
                t.pct_toward_wraparound(),
                t.freeze_max_age,
                format_bytes_readable(t.size_bytes),
                format_last_maintained(t.last_maintained),
            ),
            LogContext {
                schema: Some(&t.schema_name),
                table_name: Some(&t.table_name),
                xid_age: Some(t.xid_age),
                ..Default::default()
            },
        );
    }

    for (i, t) in tables.iter().enumerate() {
        if client.is_closed() {
            return Err(connection_lost_error(
                logger,
                OP_FREEZE,
                &t.schema_name,
                &t.table_name,
                Some((i + 1, tables.len())),
                "connection closed",
            ));
        }
        // Check if shutdown was requested
        if deadline::passed(policy.deadline) {
            deadline::reach(logger, tables.len() - i);
            break;
        }
        if *shutdown_rx.borrow() {
            logger.log(
                LogLevel::Warning,
                "Shutdown signal received — stopping after current table.",
            );
            break;
        }
        if let Some(gate) = lag_gate {
            match wait_for_replica_lag(
                client,
                gate,
                &t.schema_name,
                &t.table_name,
                policy,
                logger,
                shutdown_rx,
            )
            .await?
            {
                LagGateVerdict::Proceed => {}
                LagGateVerdict::SkipTable => {
                    summary.skipped += 1;
                    continue;
                }
                LagGateVerdict::ShutdownRequested => break,
                LagGateVerdict::DeadlineReached => {
                    deadline::reach(logger, tables.len() - i);
                    break;
                }
            }
        }

        let proceed = handle_active_vacuums(
            client,
            &t.schema_name,
            &t.table_name,
            policy,
            logger,
            &mut summary,
        )
        .await?;

        if !proceed {
            continue;
        }

        if policy.dry_run {
            let index_cleanup_str = match vacuum_opts.index_cleanup {
                Some(true) => "INDEX_CLEANUP TRUE",
                Some(false) | None => "INDEX_CLEANUP FALSE",
            };
            logger.log(
                LogLevel::Info,
                &format!(
                    "[DRY RUN] Would run: VACUUM (VERBOSE, FREEZE, {}) \"{}\".\"{}\"",
                    index_cleanup_str, t.schema_name, t.table_name
                ),
            );
            continue;
        }

        logger.log_table_start(
            i + 1,
            tables.len(),
            &t.schema_name,
            &t.table_name,
            OP_FREEZE,
        );
        let start = Instant::now();
        match with_lock_timeout_retry(
            client,
            policy,
            &t.schema_name,
            &t.table_name,
            logger,
            shutdown_rx,
            || freeze_table(client, &t.schema_name, &t.table_name, vacuum_opts),
        )
        .await
        {
            Ok(result) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                logger.log_table_success(&t.schema_name, &t.table_name, OP_FREEZE, start.elapsed());
                log_maintenance_operation(
                    client,
                    policy,
                    LogEntry {
                        schema: &t.schema_name,
                        table: &t.table_name,
                        operation: "FREEZE",
                        mode: "prevent-wraparound",
                        status: STATUS_SUCCESS,
                        dead_tuples_before: result.dead_tuples_before,
                        dead_tuples_reduced_approx: result.dead_tuples_reduced_approx,
                        duration_ms,
                        error_message: None,
                    },
                )
                .await;
                summary.succeeded += 1;
            }
            Err(e) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                match classify_op_error(&e, *shutdown_rx.borrow()) {
                    OpErrorKind::ConnectionLost => {
                        return Err(connection_lost_error(
                            logger,
                            OP_FREEZE,
                            &t.schema_name,
                            &t.table_name,
                            Some((i + 1, tables.len())),
                            &db_error::describe_pg_error(&e),
                        ));
                    }
                    OpErrorKind::ShutdownInterrupted => {
                        handle_shutdown_interrupt(
                            client,
                            logger,
                            policy,
                            &mut summary,
                            &t.schema_name,
                            &t.table_name,
                            "FREEZE",
                            "prevent-wraparound",
                            duration_ms,
                        )
                        .await;
                        if deadline::interrupted() {
                            deadline::reach(logger, tables.len() - i - 1);
                        }
                        break;
                    }
                    OpErrorKind::LockTimeout | OpErrorKind::Other => {}
                }
                if is_lock_timeout(&e) {
                    logger.log(
                        LogLevel::Warning,
                        &lock_timeout_skip_message(policy, &t.schema_name, &t.table_name),
                    );
                    summary.skipped += 1;
                } else {
                    logger.log_table_failed(
                        &t.schema_name,
                        &t.table_name,
                        OP_FREEZE,
                        &e.to_string(),
                    );
                    log_maintenance_operation(
                        client,
                        policy,
                        LogEntry {
                            schema: &t.schema_name,
                            table: &t.table_name,
                            operation: "FREEZE",
                            mode: "prevent-wraparound",
                            status: STATUS_ERROR,
                            dead_tuples_before: None,
                            dead_tuples_reduced_approx: None,
                            duration_ms,
                            error_message: Some(&e.to_string()),
                        },
                    )
                    .await;
                    summary.failed += 1;
                }
            }
        }
    }

    Ok(summary)
}

/// Run VACUUM on all tables with excessive dead tuples (bloat).
/// If `table` is Some, only that table is checked and (if eligible) vacuumed.
/// If `force` is true, active vacuums on the table are terminated before starting.
/// Otherwise tables with an active vacuum are skipped.
/// Tables already vacuumed by earlier phases are skipped (tracked in `already_handled`).
#[allow(clippy::too_many_arguments)]
pub async fn run_bloat_vacuum(
    client: &Client,
    tables: &[BloatTableInfo],
    policy: RunPolicy,
    already_handled: &std::collections::HashSet<(String, String)>,
    logger: &Arc<Logger>,
    shutdown_rx: &mut watch::Receiver<bool>,
    vacuum_opts: VacuumOptions,
    lag_gate: Option<&ReplicaLagGate>,
) -> Result<OperationSummary> {
    let mut summary = OperationSummary {
        total: tables.len(),
        ..Default::default()
    };

    if tables.is_empty() {
        logger.log(
            LogLevel::Success,
            "No bloat candidates found — all tables within the threshold.",
        );
        return Ok(summary);
    }

    logger.log(
        LogLevel::Info,
        &format!("Found {} bloat candidate(s).", tables.len()),
    );

    for (i, t) in tables.iter().enumerate() {
        if client.is_closed() {
            return Err(connection_lost_error(
                logger,
                OP_BLOAT,
                &t.schema_name,
                &t.table_name,
                Some((i + 1, tables.len())),
                "connection closed",
            ));
        }
        // Check if shutdown was requested
        if deadline::passed(policy.deadline) {
            deadline::reach(logger, tables.len() - i);
            break;
        }
        if *shutdown_rx.borrow() {
            logger.log(
                LogLevel::Warning,
                "Shutdown signal received — stopping after current table.",
            );
            break;
        }

        if already_handled.contains(&(t.schema_name.clone(), t.table_name.clone())) {
            logger.log(
                LogLevel::Info,
                &format!(
                    "Skipping \"{}\".\"{}\" — already handled by an earlier phase",
                    t.schema_name, t.table_name
                ),
            );
            summary.skipped += 1;
            continue;
        }

        if let Some(gate) = lag_gate {
            match wait_for_replica_lag(
                client,
                gate,
                &t.schema_name,
                &t.table_name,
                policy,
                logger,
                shutdown_rx,
            )
            .await?
            {
                LagGateVerdict::Proceed => {}
                LagGateVerdict::SkipTable => {
                    summary.skipped += 1;
                    continue;
                }
                LagGateVerdict::ShutdownRequested => break,
                LagGateVerdict::DeadlineReached => {
                    deadline::reach(logger, tables.len() - i);
                    break;
                }
            }
        }

        let proceed = handle_active_vacuums(
            client,
            &t.schema_name,
            &t.table_name,
            policy,
            logger,
            &mut summary,
        )
        .await?;

        if !proceed {
            continue;
        }

        if policy.dry_run {
            logger.log(
                LogLevel::Info,
                &format!(
                    "[DRY RUN] Would run: VACUUM (VERBOSE) \"{}\".\"{}\"  (bloat={:.1}%)",
                    t.schema_name,
                    t.table_name,
                    t.pct_bloat()
                ),
            );
            continue;
        }

        logger.log_table_start(i + 1, tables.len(), &t.schema_name, &t.table_name, OP_BLOAT);
        let start = Instant::now();
        match with_lock_timeout_retry(
            client,
            policy,
            &t.schema_name,
            &t.table_name,
            logger,
            shutdown_rx,
            || vacuum_table(client, &t.schema_name, &t.table_name, vacuum_opts),
        )
        .await
        {
            Ok(result) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                logger.log_table_success(&t.schema_name, &t.table_name, OP_BLOAT, start.elapsed());
                if let Some(n) = result.dead_tuples_reduced_approx {
                    let mut msg = vacuum_output::format_dead_tuple_change(
                        "VACUUM",
                        &t.schema_name,
                        &t.table_name,
                        n,
                    );
                    if n == 0 {
                        if policy.check_xmin_horizon
                            && let Ok(Some(blocker_desc)) =
                                describe_worst_xmin_blocker(client).await
                        {
                            msg.push_str(&format!(" — blocked by: {}", blocker_desc));
                        }
                        logger.log(LogLevel::Warning, &msg);
                    } else {
                        logger.log(LogLevel::Info, &msg);
                    }
                }
                log_maintenance_operation(
                    client,
                    policy,
                    LogEntry {
                        schema: &t.schema_name,
                        table: &t.table_name,
                        operation: "VACUUM",
                        mode: "prevent-bloat",
                        status: STATUS_SUCCESS,
                        dead_tuples_before: result.dead_tuples_before,
                        dead_tuples_reduced_approx: result.dead_tuples_reduced_approx,
                        duration_ms,
                        error_message: None,
                    },
                )
                .await;
                summary.succeeded += 1;
            }
            Err(e) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                match classify_op_error(&e, *shutdown_rx.borrow()) {
                    OpErrorKind::ConnectionLost => {
                        return Err(connection_lost_error(
                            logger,
                            OP_BLOAT,
                            &t.schema_name,
                            &t.table_name,
                            Some((i + 1, tables.len())),
                            &db_error::describe_pg_error(&e),
                        ));
                    }
                    OpErrorKind::ShutdownInterrupted => {
                        handle_shutdown_interrupt(
                            client,
                            logger,
                            policy,
                            &mut summary,
                            &t.schema_name,
                            &t.table_name,
                            "VACUUM",
                            "prevent-bloat",
                            duration_ms,
                        )
                        .await;
                        if deadline::interrupted() {
                            deadline::reach(logger, tables.len() - i - 1);
                        }
                        break;
                    }
                    OpErrorKind::LockTimeout | OpErrorKind::Other => {}
                }
                if is_lock_timeout(&e) {
                    logger.log(
                        LogLevel::Warning,
                        &lock_timeout_skip_message(policy, &t.schema_name, &t.table_name),
                    );
                    summary.skipped += 1;
                } else {
                    logger.log_table_failed(
                        &t.schema_name,
                        &t.table_name,
                        OP_BLOAT,
                        &e.to_string(),
                    );
                    log_maintenance_operation(
                        client,
                        policy,
                        LogEntry {
                            schema: &t.schema_name,
                            table: &t.table_name,
                            operation: "VACUUM",
                            mode: "prevent-bloat",
                            status: STATUS_ERROR,
                            dead_tuples_before: None,
                            dead_tuples_reduced_approx: None,
                            duration_ms,
                            error_message: Some(&e.to_string()),
                        },
                    )
                    .await;
                    summary.failed += 1;
                }
            }
        }
    }

    Ok(summary)
}

/// Run VACUUM on all tables where dead tuples exceed the threshold formula.
/// Tables already vacuumed by earlier phases are skipped (tracked in `already_vacuumed`).
#[allow(clippy::too_many_arguments)]
pub async fn run_needs_vacuum(
    client: &Client,
    tables: &[crate::types::NeedsVacuumTableInfo],
    vacuum_threshold: i64,
    vacuum_scale_factor: f64,
    policy: RunPolicy,
    already_vacuumed: &std::collections::HashSet<(String, String)>,
    logger: &Arc<Logger>,
    shutdown_rx: &mut watch::Receiver<bool>,
    vacuum_opts: VacuumOptions,
    lag_gate: Option<&ReplicaLagGate>,
    autovacuum_disabled: &std::collections::HashSet<(String, String)>,
) -> Result<OperationSummary> {
    let mut summary = OperationSummary {
        total: tables.len(),
        ..Default::default()
    };

    if tables.is_empty() {
        logger.log(LogLevel::Success, "No needs-vacuum candidates found.");
        return Ok(summary);
    }

    logger.log(
        LogLevel::Info,
        &format!("Found {} needs-vacuum candidate(s).", tables.len()),
    );

    for (i, t) in tables.iter().enumerate() {
        if client.is_closed() {
            return Err(connection_lost_error(
                logger,
                OP_NEEDS_VACUUM,
                &t.schema_name,
                &t.table_name,
                Some((i + 1, tables.len())),
                "connection closed",
            ));
        }
        // Check if shutdown was requested
        if deadline::passed(policy.deadline) {
            deadline::reach(logger, tables.len() - i);
            break;
        }
        if *shutdown_rx.borrow() {
            logger.log(
                LogLevel::Warning,
                "Shutdown signal received — stopping after current table.",
            );
            break;
        }

        if already_vacuumed.contains(&(t.schema_name.clone(), t.table_name.clone())) {
            logger.log(
                LogLevel::Info,
                &format!(
                    "Skipping \"{}\".\"{}\" — already handled by an earlier phase",
                    t.schema_name, t.table_name
                ),
            );
            summary.skipped += 1;
            continue;
        }

        if let Some(gate) = lag_gate {
            match wait_for_replica_lag(
                client,
                gate,
                &t.schema_name,
                &t.table_name,
                policy,
                logger,
                shutdown_rx,
            )
            .await?
            {
                LagGateVerdict::Proceed => {}
                LagGateVerdict::SkipTable => {
                    summary.skipped += 1;
                    continue;
                }
                LagGateVerdict::ShutdownRequested => break,
                LagGateVerdict::DeadlineReached => {
                    deadline::reach(logger, tables.len() - i);
                    break;
                }
            }
        }

        let proceed = handle_active_vacuums(
            client,
            &t.schema_name,
            &t.table_name,
            policy,
            logger,
            &mut summary,
        )
        .await?;

        if !proceed {
            continue;
        }

        if autovacuum_disabled.contains(&(t.schema_name.clone(), t.table_name.clone())) {
            logger.log_with_context(
                LogLevel::Info,
                &format!(
                    "{}\"{}\".\"{}\" has autovacuum disabled",
                    if policy.dry_run { "[DRY RUN] " } else { "" },
                    t.schema_name,
                    t.table_name
                ),
                LogContext {
                    schema: Some(&t.schema_name),
                    table_name: Some(&t.table_name),
                    operation: Some(OP_NEEDS_VACUUM),
                    autovacuum_disabled: Some(true),
                    ..Default::default()
                },
            );
        }

        if policy.dry_run {
            let effective_threshold = t.effective_threshold(vacuum_threshold, vacuum_scale_factor);
            logger.log(
                LogLevel::Info,
                &format!(
                    "[DRY RUN] Would run: VACUUM (VERBOSE) \"{}\".\"{}\"  (dead_tup={}, threshold={}{})",
                    t.schema_name,
                    t.table_name,
                    t.n_dead_tup,
                    effective_threshold,
                    if t.via_max_threshold {
                        "; found by max-threshold pass"
                    } else {
                        ""
                    }
                ),
            );
            continue;
        }

        logger.log_table_start(
            i + 1,
            tables.len(),
            &t.schema_name,
            &t.table_name,
            OP_NEEDS_VACUUM,
        );
        let start = Instant::now();
        match with_lock_timeout_retry(
            client,
            policy,
            &t.schema_name,
            &t.table_name,
            logger,
            shutdown_rx,
            || vacuum_table(client, &t.schema_name, &t.table_name, vacuum_opts),
        )
        .await
        {
            Ok(result) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                logger.log_table_success(
                    &t.schema_name,
                    &t.table_name,
                    OP_NEEDS_VACUUM,
                    start.elapsed(),
                );
                if let Some(n) = result.dead_tuples_reduced_approx {
                    let mut msg = vacuum_output::format_dead_tuple_change(
                        "VACUUM",
                        &t.schema_name,
                        &t.table_name,
                        n,
                    );
                    if n == 0 {
                        if policy.check_xmin_horizon
                            && let Ok(Some(blocker_desc)) =
                                describe_worst_xmin_blocker(client).await
                        {
                            msg.push_str(&format!(" — blocked by: {}", blocker_desc));
                        }
                        logger.log(LogLevel::Warning, &msg);
                    } else {
                        logger.log(LogLevel::Info, &msg);
                    }
                }
                log_maintenance_operation(
                    client,
                    policy,
                    LogEntry {
                        schema: &t.schema_name,
                        table: &t.table_name,
                        operation: "VACUUM",
                        mode: "needs-vacuum",
                        status: STATUS_SUCCESS,
                        dead_tuples_before: result.dead_tuples_before,
                        dead_tuples_reduced_approx: result.dead_tuples_reduced_approx,
                        duration_ms,
                        error_message: None,
                    },
                )
                .await;
                summary.succeeded += 1;
            }
            Err(e) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                match classify_op_error(&e, *shutdown_rx.borrow()) {
                    OpErrorKind::ConnectionLost => {
                        return Err(connection_lost_error(
                            logger,
                            OP_NEEDS_VACUUM,
                            &t.schema_name,
                            &t.table_name,
                            Some((i + 1, tables.len())),
                            &db_error::describe_pg_error(&e),
                        ));
                    }
                    OpErrorKind::ShutdownInterrupted => {
                        handle_shutdown_interrupt(
                            client,
                            logger,
                            policy,
                            &mut summary,
                            &t.schema_name,
                            &t.table_name,
                            "VACUUM",
                            "needs-vacuum",
                            duration_ms,
                        )
                        .await;
                        if deadline::interrupted() {
                            deadline::reach(logger, tables.len() - i - 1);
                        }
                        break;
                    }
                    OpErrorKind::LockTimeout | OpErrorKind::Other => {}
                }
                if is_lock_timeout(&e) {
                    logger.log(
                        LogLevel::Warning,
                        &lock_timeout_skip_message(policy, &t.schema_name, &t.table_name),
                    );
                    summary.skipped += 1;
                } else {
                    logger.log_table_failed(
                        &t.schema_name,
                        &t.table_name,
                        OP_NEEDS_VACUUM,
                        &e.to_string(),
                    );
                    log_maintenance_operation(
                        client,
                        policy,
                        LogEntry {
                            schema: &t.schema_name,
                            table: &t.table_name,
                            operation: "VACUUM",
                            mode: "needs-vacuum",
                            status: STATUS_ERROR,
                            dead_tuples_before: None,
                            dead_tuples_reduced_approx: None,
                            duration_ms,
                            error_message: Some(&e.to_string()),
                        },
                    )
                    .await;
                    summary.failed += 1;
                }
            }
        }
    }

    Ok(summary)
}

/// Run VACUUM on all tables overdue for vacuuming (not vacuumed in N days).
/// Tables already vacuumed by earlier phases are skipped (tracked in `already_vacuumed`).
#[allow(clippy::too_many_arguments)]
pub async fn run_vacuum_overdue(
    client: &Client,
    tables: &[crate::types::OverdueVacuumTableInfo],
    policy: RunPolicy,
    already_vacuumed: &std::collections::HashSet<(String, String)>,
    logger: &Arc<Logger>,
    shutdown_rx: &mut watch::Receiver<bool>,
    vacuum_opts: VacuumOptions,
    lag_gate: Option<&ReplicaLagGate>,
) -> Result<OperationSummary> {
    let mut summary = OperationSummary {
        total: tables.len(),
        ..Default::default()
    };

    if tables.is_empty() {
        logger.log(LogLevel::Success, "No tables overdue for VACUUM.");
        return Ok(summary);
    }

    logger.log(
        LogLevel::Info,
        &format!("Found {} table(s) overdue for VACUUM.", tables.len()),
    );

    for (i, t) in tables.iter().enumerate() {
        if client.is_closed() {
            return Err(connection_lost_error(
                logger,
                OP_VACUUM_OVERDUE,
                &t.schema_name,
                &t.table_name,
                Some((i + 1, tables.len())),
                "connection closed",
            ));
        }
        if deadline::passed(policy.deadline) {
            deadline::reach(logger, tables.len() - i);
            break;
        }
        if *shutdown_rx.borrow() {
            logger.log(
                LogLevel::Warning,
                "Shutdown signal received — stopping after current table.",
            );
            break;
        }

        if already_vacuumed.contains(&(t.schema_name.clone(), t.table_name.clone())) {
            logger.log(
                LogLevel::Info,
                &format!(
                    "Skipping \"{}\".\"{}\" — already vacuumed by an earlier phase",
                    t.schema_name, t.table_name
                ),
            );
            summary.skipped += 1;
            continue;
        }

        if let Some(gate) = lag_gate {
            match wait_for_replica_lag(
                client,
                gate,
                &t.schema_name,
                &t.table_name,
                policy,
                logger,
                shutdown_rx,
            )
            .await?
            {
                LagGateVerdict::Proceed => {}
                LagGateVerdict::SkipTable => {
                    summary.skipped += 1;
                    continue;
                }
                LagGateVerdict::ShutdownRequested => break,
                LagGateVerdict::DeadlineReached => {
                    deadline::reach(logger, tables.len() - i);
                    break;
                }
            }
        }

        let proceed = handle_active_vacuums(
            client,
            &t.schema_name,
            &t.table_name,
            policy,
            logger,
            &mut summary,
        )
        .await?;

        if !proceed {
            continue;
        }

        if policy.dry_run {
            logger.log(
                LogLevel::Info,
                &format!(
                    "[DRY RUN] Would run: VACUUM \"{}\".\"{}\"  (last vacuumed {:.1} days ago, live={}, dead={})",
                    t.schema_name, t.table_name, t.days_since_vacuum, t.n_live_tup, t.n_dead_tup
                ),
            );
            continue;
        }

        logger.log_table_start(
            i + 1,
            tables.len(),
            &t.schema_name,
            &t.table_name,
            OP_VACUUM_OVERDUE,
        );
        let start = Instant::now();
        match with_lock_timeout_retry(
            client,
            policy,
            &t.schema_name,
            &t.table_name,
            logger,
            shutdown_rx,
            || vacuum_table(client, &t.schema_name, &t.table_name, vacuum_opts),
        )
        .await
        {
            Ok(result) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                logger.log_table_success(
                    &t.schema_name,
                    &t.table_name,
                    OP_VACUUM_OVERDUE,
                    start.elapsed(),
                );
                log_maintenance_operation(
                    client,
                    policy,
                    LogEntry {
                        schema: &t.schema_name,
                        table: &t.table_name,
                        operation: "VACUUM",
                        mode: "vacuum-overdue",
                        status: STATUS_SUCCESS,
                        dead_tuples_before: result.dead_tuples_before,
                        dead_tuples_reduced_approx: result.dead_tuples_reduced_approx,
                        duration_ms,
                        error_message: None,
                    },
                )
                .await;
                summary.succeeded += 1;
            }
            Err(e) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                match classify_op_error(&e, *shutdown_rx.borrow()) {
                    OpErrorKind::ConnectionLost => {
                        return Err(connection_lost_error(
                            logger,
                            OP_VACUUM_OVERDUE,
                            &t.schema_name,
                            &t.table_name,
                            Some((i + 1, tables.len())),
                            &db_error::describe_pg_error(&e),
                        ));
                    }
                    OpErrorKind::ShutdownInterrupted => {
                        handle_shutdown_interrupt(
                            client,
                            logger,
                            policy,
                            &mut summary,
                            &t.schema_name,
                            &t.table_name,
                            "VACUUM",
                            "vacuum-overdue",
                            duration_ms,
                        )
                        .await;
                        if deadline::interrupted() {
                            deadline::reach(logger, tables.len() - i - 1);
                        }
                        break;
                    }
                    OpErrorKind::LockTimeout | OpErrorKind::Other => {}
                }
                if is_lock_timeout(&e) {
                    logger.log(
                        LogLevel::Warning,
                        &lock_timeout_skip_message(policy, &t.schema_name, &t.table_name),
                    );
                    summary.skipped += 1;
                } else {
                    logger.log_table_failed(
                        &t.schema_name,
                        &t.table_name,
                        OP_VACUUM_OVERDUE,
                        &e.to_string(),
                    );
                    log_maintenance_operation(
                        client,
                        policy,
                        LogEntry {
                            schema: &t.schema_name,
                            table: &t.table_name,
                            operation: "VACUUM",
                            mode: "vacuum-overdue",
                            status: STATUS_ERROR,
                            dead_tuples_before: None,
                            dead_tuples_reduced_approx: None,
                            duration_ms,
                            error_message: Some(&e.to_string()),
                        },
                    )
                    .await;
                    summary.failed += 1;
                }
            }
        }
    }

    Ok(summary)
}

/// Run ANALYZE on all tables overdue for analysis (not analyzed in N days).
/// Tables already analyzed by earlier phases are skipped (tracked in `already_analyzed`).
#[allow(clippy::too_many_arguments)]
pub async fn run_analyze_overdue(
    client: &Client,
    tables: &[crate::types::OverdueAnalyzeTableInfo],
    policy: RunPolicy,
    already_analyzed: &std::collections::HashSet<(String, String)>,
    logger: &Arc<Logger>,
    shutdown_rx: &mut watch::Receiver<bool>,
    lag_gate: Option<&ReplicaLagGate>,
) -> Result<OperationSummary> {
    let mut summary = OperationSummary {
        total: tables.len(),
        ..Default::default()
    };

    if tables.is_empty() {
        logger.log(LogLevel::Success, "No tables overdue for ANALYZE.");
        return Ok(summary);
    }

    logger.log(
        LogLevel::Info,
        &format!("Found {} table(s) overdue for ANALYZE.", tables.len()),
    );

    for (i, t) in tables.iter().enumerate() {
        if client.is_closed() {
            return Err(connection_lost_error(
                logger,
                OP_ANALYZE_OVERDUE,
                &t.schema_name,
                &t.table_name,
                Some((i + 1, tables.len())),
                "connection closed",
            ));
        }
        if deadline::passed(policy.deadline) {
            deadline::reach(logger, tables.len() - i);
            break;
        }
        if *shutdown_rx.borrow() {
            logger.log(
                LogLevel::Warning,
                "Shutdown signal received — stopping after current table.",
            );
            break;
        }

        if already_analyzed.contains(&(t.schema_name.clone(), t.table_name.clone())) {
            logger.log(
                LogLevel::Info,
                &format!(
                    "Skipping \"{}\".\"{}\" — already analyzed by an earlier phase",
                    t.schema_name, t.table_name
                ),
            );
            summary.skipped += 1;
            continue;
        }

        if let Some(gate) = lag_gate {
            match wait_for_replica_lag(
                client,
                gate,
                &t.schema_name,
                &t.table_name,
                policy,
                logger,
                shutdown_rx,
            )
            .await?
            {
                LagGateVerdict::Proceed => {}
                LagGateVerdict::SkipTable => {
                    summary.skipped += 1;
                    continue;
                }
                LagGateVerdict::ShutdownRequested => break,
                LagGateVerdict::DeadlineReached => {
                    deadline::reach(logger, tables.len() - i);
                    break;
                }
            }
        }

        let proceed = handle_active_vacuums(
            client,
            &t.schema_name,
            &t.table_name,
            policy,
            logger,
            &mut summary,
        )
        .await?;

        if !proceed {
            continue;
        }

        if policy.dry_run {
            logger.log(
                LogLevel::Info,
                &format!(
                    "[DRY RUN] Would run: ANALYZE \"{}\".\"{}\"  (last analyzed {:.1} days ago, mods={})",
                    t.schema_name, t.table_name, t.days_since_analyze, t.n_mod_since_analyze
                ),
            );
            continue;
        }

        logger.log_table_start(
            i + 1,
            tables.len(),
            &t.schema_name,
            &t.table_name,
            OP_ANALYZE_OVERDUE,
        );
        let start = Instant::now();
        match with_lock_timeout_retry(
            client,
            policy,
            &t.schema_name,
            &t.table_name,
            logger,
            shutdown_rx,
            || analyze_table(client, &t.schema_name, &t.table_name),
        )
        .await
        {
            Ok(result) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                logger.log_table_success(
                    &t.schema_name,
                    &t.table_name,
                    OP_ANALYZE_OVERDUE,
                    start.elapsed(),
                );
                log_maintenance_operation(
                    client,
                    policy,
                    LogEntry {
                        schema: &t.schema_name,
                        table: &t.table_name,
                        operation: "ANALYZE",
                        mode: "analyze-overdue",
                        status: STATUS_SUCCESS,
                        dead_tuples_before: result.dead_tuples_before,
                        dead_tuples_reduced_approx: result.dead_tuples_reduced_approx,
                        duration_ms,
                        error_message: None,
                    },
                )
                .await;
                summary.succeeded += 1;
            }
            Err(e) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                match classify_op_error(&e, *shutdown_rx.borrow()) {
                    OpErrorKind::ConnectionLost => {
                        return Err(connection_lost_error(
                            logger,
                            OP_ANALYZE_OVERDUE,
                            &t.schema_name,
                            &t.table_name,
                            Some((i + 1, tables.len())),
                            &db_error::describe_pg_error(&e),
                        ));
                    }
                    OpErrorKind::ShutdownInterrupted => {
                        handle_shutdown_interrupt(
                            client,
                            logger,
                            policy,
                            &mut summary,
                            &t.schema_name,
                            &t.table_name,
                            "ANALYZE",
                            "analyze-overdue",
                            duration_ms,
                        )
                        .await;
                        if deadline::interrupted() {
                            deadline::reach(logger, tables.len() - i - 1);
                        }
                        break;
                    }
                    OpErrorKind::LockTimeout | OpErrorKind::Other => {}
                }
                if is_lock_timeout(&e) {
                    logger.log(
                        LogLevel::Warning,
                        &lock_timeout_skip_message(policy, &t.schema_name, &t.table_name),
                    );
                    summary.skipped += 1;
                } else {
                    logger.log_table_failed(
                        &t.schema_name,
                        &t.table_name,
                        OP_ANALYZE_OVERDUE,
                        &e.to_string(),
                    );
                    log_maintenance_operation(
                        client,
                        policy,
                        LogEntry {
                            schema: &t.schema_name,
                            table: &t.table_name,
                            operation: "ANALYZE",
                            mode: "analyze-overdue",
                            status: STATUS_ERROR,
                            dead_tuples_before: None,
                            dead_tuples_reduced_approx: None,
                            duration_ms,
                            error_message: Some(&e.to_string()),
                        },
                    )
                    .await;
                    summary.failed += 1;
                }
            }
        }
    }

    Ok(summary)
}

// ─── Schema discovery ─────────────────────────────────────────────────────────

/// Discover all user-visible schemas (excludes system and temporary schemas).
pub async fn discover_all_user_schemas(client: &Client) -> Result<Vec<String>> {
    let rows = client
        .query(queries::GET_ALL_USER_SCHEMAS, &[])
        .await
        .context("Failed to discover schemas")?;

    Ok(rows
        .into_iter()
        .map(|row| row.get::<_, String>(0))
        .collect())
}

// ─── Replication lag ──────────────────────────────────────────────────────────

/// Read every standby's replay lag from the primary.
///
/// Probes role membership first: without `pg_read_all_stats` the view returns no
/// rows, which would otherwise be indistinguishable from a healthy cluster with
/// no replicas.
pub async fn observe_replica_lag(client: &Client) -> Result<LagObservation> {
    let can_read: bool = client
        .query_one(queries::GET_CAN_READ_REPLICATION_STATS, &[])
        .await
        .context("Failed to check replication-stats privileges")?
        .get("can_read");

    if !can_read {
        return Ok(LagObservation::Unobservable);
    }

    let rows = client
        .query(queries::GET_REPLICATION_LAG, &[])
        .await
        .context("Failed to read pg_stat_replication")?;

    if rows.is_empty() {
        return Ok(LagObservation::NoReplicas);
    }

    Ok(LagObservation::Observed(
        rows.into_iter()
            .map(|row| StandbyLag {
                application_name: row.get("application_name"),
                state: row.get("state"),
                sync_state: row.get("sync_state"),
                replay_lag_seconds: row.get("replay_lag_seconds"),
            })
            .collect(),
    ))
}

/// Describe a standby for a log line.
fn describe_standby(s: &StandbyLag) -> String {
    let name = if s.application_name.is_empty() {
        "<unnamed>"
    } else {
        &s.application_name
    };
    match s.replay_lag_seconds {
        Some(lag) => format!("{name} ({}, {}) {lag:.1}s behind", s.state, s.sync_state),
        None => format!("{name} ({}, {}) caught up", s.state, s.sync_state),
    }
}

/// Hold maintenance on one table until replication lag falls under the threshold.
///
/// Returns `Proceed` when the table may be maintained, `SkipTable` when the wait
/// expired, and `ShutdownRequested` when a signal arrived mid-wait.
pub async fn wait_for_replica_lag(
    client: &Client,
    gate: &ReplicaLagGate,
    schema: &str,
    table: &str,
    policy: RunPolicy,
    logger: &Arc<Logger>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<LagGateVerdict> {
    if gate.is_disabled() {
        return Ok(LagGateVerdict::Proceed);
    }

    let observation = observe_replica_lag(client).await?;

    match observation {
        LagObservation::Unobservable => {
            gate.disable();
            logger.log(
                LogLevel::Warning,
                "Cannot observe replication lag — the connected role lacks pg_read_all_stats \
                 (granted by pg_monitor). Lag gating is disabled for this run; grant the role \
                 pg_monitor to enable it.",
            );
            return Ok(LagGateVerdict::Proceed);
        }
        LagObservation::NoReplicas => {
            gate.disable();
            logger.log(
                LogLevel::Info,
                "No replicas are streaming from this server — replication-lag gating is \
                 disabled for this run.",
            );
            return Ok(LagGateVerdict::Proceed);
        }
        LagObservation::Observed(_) => {}
    }

    // Within threshold: proceed silently. Logging here would add a line per table.
    if !observation.exceeds(gate.threshold_seconds) {
        return Ok(LagGateVerdict::Proceed);
    }

    let observed = observation.max_lag_seconds().unwrap_or(0.0);

    if policy.dry_run {
        logger.log(
            LogLevel::Info,
            &format!(
                "[DRY RUN] Would wait before \"{schema}\".\"{table}\" — replication lag {observed:.1}s \
                 exceeds {:.1}s",
                gate.threshold_seconds
            ),
        );
        return Ok(LagGateVerdict::Proceed);
    }

    if gate.max_wait_seconds == 0 {
        gate.record_skip();
        logger.log(
            LogLevel::Warning,
            &format!(
                "Skipping \"{schema}\".\"{table}\" — replication lag {observed:.1}s exceeds \
                 {:.1}s and --max-replica-lag-wait-seconds is 0",
                gate.threshold_seconds
            ),
        );
        return Ok(LagGateVerdict::SkipTable);
    }

    logger.log(
        LogLevel::Info,
        &format!(
            "Replication lag {observed:.1}s exceeds {:.1}s — waiting up to {}s before \
             \"{schema}\".\"{table}\"",
            gate.threshold_seconds, gate.max_wait_seconds
        ),
    );

    let started = Instant::now();
    let deadline = std::time::Duration::from_secs(gate.max_wait_seconds);
    let poll = std::time::Duration::from_secs(gate.poll_interval_seconds.max(1));

    loop {
        // Never sleep past the deadline: with a 5s poll and a 12s budget, sleeping a
        // full interval each time would overshoot to 15s and make the "up to Ns"
        // message a lie.
        let remaining = deadline.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            let waited = started.elapsed();
            gate.add_waited(waited);
            gate.record_skip();
            logger.log(
                LogLevel::Warning,
                &format!(
                    "Skipping \"{schema}\".\"{table}\" — replication lag did not recover \
                     within {:.0}s",
                    waited.as_secs_f64()
                ),
            );
            return Ok(LagGateVerdict::SkipTable);
        }

        // A signal must interrupt the sleep rather than be noticed after it.
        tokio::select! {
            _ = tokio::time::sleep(poll.min(remaining)) => {}
            _ = shutdown_rx.changed() => {
                gate.add_waited(started.elapsed());
                if deadline::interrupted() {
                    return Ok(LagGateVerdict::DeadlineReached);
                }
                logger.log(
                    LogLevel::Warning,
                    "Shutdown signal received while waiting for replication lag.",
                );
                return Ok(LagGateVerdict::ShutdownRequested);
            }
            _ = deadline::wait(policy.deadline) => {
                gate.add_waited(started.elapsed());
                return Ok(LagGateVerdict::DeadlineReached);
            }
        }

        let current = observe_replica_lag(client).await?;
        let current_lag = current.max_lag_seconds().unwrap_or(0.0);

        if !current.exceeds(gate.threshold_seconds) {
            let waited = started.elapsed();
            gate.add_waited(waited);
            logger.log(
                LogLevel::Info,
                &format!(
                    "Replication lag recovered to {current_lag:.1}s after {:.0}s — proceeding \
                     with \"{schema}\".\"{table}\"",
                    waited.as_secs_f64()
                ),
            );
            return Ok(LagGateVerdict::Proceed);
        }

        if started.elapsed() >= deadline {
            let waited = started.elapsed();
            gate.add_waited(waited);
            gate.record_skip();
            let worst = current
                .worst_standby()
                .map(describe_standby)
                .unwrap_or_else(|| "unknown standby".to_string());
            logger.log(
                LogLevel::Warning,
                &format!(
                    "Skipping \"{schema}\".\"{table}\" — replication lag still {current_lag:.1}s \
                     after waiting {:.0}s (worst: {worst})",
                    waited.as_secs_f64()
                ),
            );
            return Ok(LagGateVerdict::SkipTable);
        }
    }
}

/// Log the cluster's replication state once, before any maintenance runs.
pub async fn log_initial_replica_lag(
    client: &Client,
    gate: &ReplicaLagGate,
    logger: &Arc<Logger>,
) -> Result<()> {
    match observe_replica_lag(client).await? {
        LagObservation::Unobservable => {
            gate.disable();
            logger.log(
                LogLevel::Warning,
                "Cannot observe replication lag — the connected role lacks pg_read_all_stats \
                 (granted by pg_monitor). Lag gating is disabled for this run.",
            );
        }
        LagObservation::NoReplicas => {
            gate.disable();
            logger.log(
                LogLevel::Info,
                "Replication-lag gating requested, but no replicas are streaming from this \
                 server — gating is disabled for this run.",
            );
        }
        observed @ LagObservation::Observed(_) => {
            let detail = match &observed {
                LagObservation::Observed(standbys) => standbys
                    .iter()
                    .map(describe_standby)
                    .collect::<Vec<_>>()
                    .join("; "),
                _ => String::new(),
            };
            logger.log(
                LogLevel::Info,
                &format!(
                    "Replication-lag gating active at {:.1}s (max wait {}s) — {} standby(s): {}",
                    gate.threshold_seconds,
                    gate.max_wait_seconds,
                    observed.standby_count(),
                    detail
                ),
            );
        }
    }
    Ok(())
}

/// Probe the cluster for transactions/processes holding back the vacuum (xmin) horizon.
pub async fn observe_xmin_horizon(client: &Client) -> Result<HorizonObservation> {
    let can_read: bool = client
        .query_one(queries::GET_CAN_READ_ACTIVITY_XMIN, &[])
        .await
        .context("Failed to check activity/xmin privileges")?
        .get("can_read");

    if !can_read {
        return Ok(HorizonObservation::Unobservable);
    }

    let rows = client
        .query(queries::FIND_XMIN_HORIZON_BLOCKERS, &[])
        .await
        .context("Failed to read xmin horizon blockers")?;

    Ok(HorizonObservation::Observed(
        rows.into_iter()
            .map(|row| {
                let xact_secs: Option<i64> = row.get("xact_duration_secs");
                let query_secs: Option<i64> = row.get("query_duration_secs");
                XminHorizonBlocker {
                    holder_type: row.get("holder_type"),
                    identifier: row.get("identifier"),
                    detail: row.get("detail"),
                    status: row.get("status"),
                    xid_age: row.get("xid_age"),
                    xact_duration: xact_secs.map(|s| std::time::Duration::from_secs(s as u64)),
                    query_duration: query_secs.map(|s| std::time::Duration::from_secs(s as u64)),
                    query_snippet: row.get("query_snippet"),
                }
            })
            .collect(),
    ))
}

/// Format a single xmin horizon blocker for a log line.
fn describe_xmin_blocker(b: &XminHorizonBlocker) -> String {
    match b.holder_type.as_str() {
        "backend" => {
            let detail = b.detail.as_deref().unwrap_or("<unknown>");
            let status = b.status.as_deref().unwrap_or("unknown");
            match (b.xact_duration, b.query_duration) {
                (Some(xact_dur), Some(query_dur)) => {
                    let query_text = b.query_snippet.as_deref().unwrap_or("");
                    let xact_str = format_duration(xact_dur);
                    let query_str = format_duration(query_dur);
                    if status == "idle" {
                        format!(
                            "backend PID {} ({}), idle in transaction {} (last query {} ago)",
                            b.identifier, detail, xact_str, query_str
                        )
                    } else {
                        format!(
                            "backend PID {} ({}), running for {}: {}",
                            b.identifier, detail, xact_str, query_text
                        )
                    }
                }
                (Some(xact_dur), None) => {
                    let xact_str = format_duration(xact_dur);
                    format!(
                        "backend PID {} ({}), transaction open for {}",
                        b.identifier, detail, xact_str
                    )
                }
                _ => format!("backend PID {}", b.identifier),
            }
        }
        "replication_slot" => {
            let slot_type = b.detail.as_deref().unwrap_or("unknown");
            let active = b.status.as_deref().unwrap_or("unknown");
            let age_str = format_xid_age(b.xid_age);
            format!(
                "replication slot '{}' ({}, active: {}), XID age {}",
                b.identifier, slot_type, active, age_str
            )
        }
        "prepared_xact" => {
            let owner = b.detail.as_deref().unwrap_or("unknown");
            let age_str = format_xid_age(b.xid_age);
            format!(
                "prepared transaction '{}' (owner: {}), XID age {}",
                b.identifier, owner, age_str
            )
        }
        _ => format!("{} {}", b.holder_type, b.identifier),
    }
}

/// Format an XID age for human readability.
fn format_xid_age(age: i64) -> String {
    format!("{} XIDs", age)
}

/// Format a duration for human readability.
fn format_duration(d: std::time::Duration) -> String {
    let total_secs = d.as_secs();
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{}h{:02}m{:02}s", hours, minutes, secs)
    } else if minutes > 0 {
        format!("{}m{:02}s", minutes, secs)
    } else {
        format!("{}s", secs)
    }
}

/// Log the initial vacuum-horizon observation before any phases run.
pub async fn log_initial_xmin_horizon(
    client: &Client,
    warn_age_threshold: i64,
    logger: &Arc<Logger>,
) -> Result<()> {
    match observe_xmin_horizon(client).await? {
        HorizonObservation::Unobservable => {
            logger.log(
                LogLevel::Warning,
                "Cannot check the vacuum horizon — the connected role lacks pg_read_all_stats \
                 (granted by pg_monitor). Horizon diagnostics are disabled for this run.",
            );
        }
        HorizonObservation::Observed(blockers) => {
            if blockers.is_empty() {
                logger.log(
                    LogLevel::Info,
                    "Vacuum horizon check: no long-running transactions, slots, or prepared \
                     transactions found.",
                );
            } else {
                let worst = &blockers[0];
                if worst.xid_age >= warn_age_threshold {
                    let described = blockers
                        .iter()
                        .take(3)
                        .map(describe_xmin_blocker)
                        .collect::<Vec<_>>()
                        .join("; ");
                    logger.log(
                        LogLevel::Warning,
                        &format!(
                            "Vacuum horizon may be pinned: {} (oldest XID age: {})",
                            described, worst.xid_age
                        ),
                    );
                } else {
                    let age_str = format_xid_age(worst.xid_age);
                    logger.log(
                        LogLevel::Info,
                        &format!("Vacuum horizon is healthy (oldest XID age: {})", age_str),
                    );
                }
            }
        }
    }
    Ok(())
}

/// Check the vacuum horizon and return a description of the worst blocker, if any.
/// Used to enrich the "estimated dead tuples did not decrease" warning per-table.
pub async fn describe_worst_xmin_blocker(client: &Client) -> Result<Option<String>> {
    match observe_xmin_horizon(client).await? {
        HorizonObservation::Unobservable => Ok(None),
        HorizonObservation::Observed(blockers) => {
            if blockers.is_empty() {
                Ok(None)
            } else {
                Ok(Some(describe_xmin_blocker(&blockers[0])))
            }
        }
    }
}

// ─── Explicit table list (--also-tables) ──────────────────────────────────────

const OP_VACUUM_ANALYZE: &str = "VACUUM ANALYZE";

/// Narrow an explicit table list to the entries that can actually be maintained.
///
/// Two gates, each warning rather than failing so one bad entry cannot cost the
/// operator the whole list:
///   * the schema must be one of the resolved schemas, because the advisory lock
///     is derived from exactly that list — maintaining outside it would run
///     without the concurrency guard;
///   * the table must exist.
pub async fn resolve_explicit_tables(
    client: &Client,
    requested: &[ExplicitTable],
    schemas: &[String],
    logger: &Arc<Logger>,
) -> Result<Vec<ExplicitTable>> {
    if requested.is_empty() {
        return Ok(Vec::new());
    }

    let mut in_scope: Vec<ExplicitTable> = Vec::new();
    for t in requested {
        if t.schema_name == crate::config::LOGBOOK_SCHEMA_NAME {
            logger.log(
                LogLevel::Warning,
                &format!(
                    "Ignoring \"{}\".\"{}\" — the {} schema is managed internally by pg-maintainer",
                    t.schema_name,
                    t.table_name,
                    crate::config::LOGBOOK_SCHEMA_NAME
                ),
            );
            continue;
        }
        if !schemas.contains(&t.schema_name) {
            logger.log(
                LogLevel::Warning,
                &format!(
                    "Ignoring \"{}\".\"{}\" — schema \"{}\" is not in the schema list for this \
                     run; add it to --schema to include it",
                    t.schema_name, t.table_name, t.schema_name
                ),
            );
            continue;
        }
        in_scope.push(t.clone());
    }

    if in_scope.is_empty() {
        return Ok(Vec::new());
    }

    let schema_names: Vec<String> = in_scope.iter().map(|t| t.schema_name.clone()).collect();
    let table_names: Vec<String> = in_scope.iter().map(|t| t.table_name.clone()).collect();

    let rows = client
        .query(
            queries::FIND_EXPLICIT_TABLES,
            &[&schema_names, &table_names],
        )
        .await
        .context("Failed to resolve --also-tables entries")?;

    let existing: std::collections::HashSet<(String, String)> = rows
        .into_iter()
        .map(|row| {
            (
                row.get::<_, String>("schema_name"),
                row.get::<_, String>("table_name"),
            )
        })
        .collect();

    // Preserve the order the operator wrote, so the log reads the way the flag did.
    let mut resolved = Vec::new();
    for t in in_scope {
        if existing.contains(&(t.schema_name.clone(), t.table_name.clone())) {
            resolved.push(t);
        } else {
            logger.log(
                LogLevel::Warning,
                &format!(
                    "Ignoring \"{}\".\"{}\" — no such table, materialized view or partitioned \
                     table (names are matched exactly, and PostgreSQL folds unquoted identifiers \
                     to lower case)",
                    t.schema_name, t.table_name
                ),
            );
        }
    }

    Ok(resolved)
}

/// VACUUM (ANALYZE) one table, reusing vacuum_table's before/after dead-tuple
/// polling so the existing removal reporting works unchanged.
async fn vacuum_analyze_table(
    client: &Client,
    schema: &str,
    table: &str,
    vacuum_opts: VacuumOptions,
) -> Result<OperationResult, tokio_postgres::Error> {
    let dead_before: i64 = client
        .query_one(queries::GET_DEAD_TUPLE_COUNT, &[&schema, &table])
        .await?
        .get(0);

    let sql = vacuum_analyze_sql(schema, table, vacuum_opts);
    client.execute(&sql, &[]).await?;

    let dead_after: i64 = client
        .query_one(queries::GET_DEAD_TUPLE_COUNT, &[&schema, &table])
        .await?
        .get(0);

    let reduced = vacuum_output::estimate_dead_tuples_reduced(dead_before, dead_after);
    Ok(OperationResult {
        dead_tuples_before: if dead_before > 0 {
            Some(dead_before)
        } else {
            None
        },
        dead_tuples_reduced_approx: reduced,
    })
}

/// Run VACUUM (ANALYZE) on every explicitly listed table, unconditionally.
///
/// No discovery criteria apply — that is the point of the flag. Tables already
/// maintained by an earlier phase are skipped, and every safety mechanic
/// (active-vacuum handling, lock_timeout, dry run, shutdown, lag gating) behaves
/// exactly as it does in the discovery phases.
#[allow(clippy::too_many_arguments)]
pub async fn run_also_tables(
    client: &Client,
    tables: &[ExplicitTable],
    policy: RunPolicy,
    already_handled: &std::collections::HashSet<(String, String)>,
    logger: &Arc<Logger>,
    shutdown_rx: &mut watch::Receiver<bool>,
    vacuum_opts: VacuumOptions,
    lag_gate: Option<&ReplicaLagGate>,
) -> Result<OperationSummary> {
    let mut summary = OperationSummary {
        total: tables.len(),
        ..Default::default()
    };

    if tables.is_empty() {
        logger.log(
            LogLevel::Success,
            "No explicitly listed tables to maintain.",
        );
        return Ok(summary);
    }

    logger.log(
        LogLevel::Info,
        &format!("Maintaining {} explicitly listed table(s).", tables.len()),
    );

    for (i, t) in tables.iter().enumerate() {
        if client.is_closed() {
            return Err(connection_lost_error(
                logger,
                OP_VACUUM_ANALYZE,
                &t.schema_name,
                &t.table_name,
                Some((i + 1, tables.len())),
                "connection closed",
            ));
        }
        if deadline::passed(policy.deadline) {
            deadline::reach(logger, tables.len() - i);
            break;
        }
        if *shutdown_rx.borrow() {
            logger.log(
                LogLevel::Warning,
                "Shutdown signal received — stopping after current table.",
            );
            break;
        }

        if already_handled.contains(&(t.schema_name.clone(), t.table_name.clone())) {
            logger.log(
                LogLevel::Info,
                &format!(
                    "Skipping \"{}\".\"{}\" — already handled by an earlier phase",
                    t.schema_name, t.table_name
                ),
            );
            summary.skipped += 1;
            continue;
        }

        if let Some(gate) = lag_gate {
            match wait_for_replica_lag(
                client,
                gate,
                &t.schema_name,
                &t.table_name,
                policy,
                logger,
                shutdown_rx,
            )
            .await?
            {
                LagGateVerdict::Proceed => {}
                LagGateVerdict::SkipTable => {
                    summary.skipped += 1;
                    continue;
                }
                LagGateVerdict::ShutdownRequested => break,
                LagGateVerdict::DeadlineReached => {
                    deadline::reach(logger, tables.len() - i);
                    break;
                }
            }
        }

        let proceed = handle_active_vacuums(
            client,
            &t.schema_name,
            &t.table_name,
            policy,
            logger,
            &mut summary,
        )
        .await?;

        if !proceed {
            continue;
        }

        if policy.dry_run {
            logger.log(
                LogLevel::Info,
                &format!(
                    "[DRY RUN] Would run: VACUUM (VERBOSE, ANALYZE) \"{}\".\"{}\"",
                    t.schema_name, t.table_name
                ),
            );
            continue;
        }

        logger.log_table_start(
            i + 1,
            tables.len(),
            &t.schema_name,
            &t.table_name,
            OP_VACUUM_ANALYZE,
        );
        let start = Instant::now();
        match with_lock_timeout_retry(
            client,
            policy,
            &t.schema_name,
            &t.table_name,
            logger,
            shutdown_rx,
            || vacuum_analyze_table(client, &t.schema_name, &t.table_name, vacuum_opts),
        )
        .await
        {
            Ok(result) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                logger.log_table_success(
                    &t.schema_name,
                    &t.table_name,
                    OP_VACUUM_ANALYZE,
                    start.elapsed(),
                );
                if let Some(n) = result.dead_tuples_reduced_approx
                    && n > 0
                {
                    logger.log(
                        LogLevel::Info,
                        &vacuum_output::format_dead_tuple_change(
                            "VACUUM (ANALYZE)",
                            &t.schema_name,
                            &t.table_name,
                            n,
                        ),
                    );
                }
                log_maintenance_operation(
                    client,
                    policy,
                    LogEntry {
                        schema: &t.schema_name,
                        table: &t.table_name,
                        operation: OP_VACUUM_ANALYZE,
                        mode: "also-tables",
                        status: STATUS_SUCCESS,
                        dead_tuples_before: result.dead_tuples_before,
                        dead_tuples_reduced_approx: result.dead_tuples_reduced_approx,
                        duration_ms,
                        error_message: None,
                    },
                )
                .await;
                summary.succeeded += 1;
            }
            Err(e) => {
                let duration_ms = start.elapsed().as_millis() as i64;
                match classify_op_error(&e, *shutdown_rx.borrow()) {
                    OpErrorKind::ConnectionLost => {
                        return Err(connection_lost_error(
                            logger,
                            OP_VACUUM_ANALYZE,
                            &t.schema_name,
                            &t.table_name,
                            Some((i + 1, tables.len())),
                            &db_error::describe_pg_error(&e),
                        ));
                    }
                    OpErrorKind::ShutdownInterrupted => {
                        handle_shutdown_interrupt(
                            client,
                            logger,
                            policy,
                            &mut summary,
                            &t.schema_name,
                            &t.table_name,
                            OP_VACUUM_ANALYZE,
                            "also-tables",
                            duration_ms,
                        )
                        .await;
                        if deadline::interrupted() {
                            deadline::reach(logger, tables.len() - i - 1);
                        }
                        break;
                    }
                    OpErrorKind::LockTimeout | OpErrorKind::Other => {}
                }
                if is_lock_timeout(&e) {
                    logger.log(
                        LogLevel::Warning,
                        &lock_timeout_skip_message(policy, &t.schema_name, &t.table_name),
                    );
                    summary.skipped += 1;
                } else {
                    logger.log_table_failed(
                        &t.schema_name,
                        &t.table_name,
                        OP_VACUUM_ANALYZE,
                        &e.to_string(),
                    );
                    log_maintenance_operation(
                        client,
                        policy,
                        LogEntry {
                            schema: &t.schema_name,
                            table: &t.table_name,
                            operation: OP_VACUUM_ANALYZE,
                            mode: "also-tables",
                            status: STATUS_ERROR,
                            dead_tuples_before: None,
                            dead_tuples_reduced_approx: None,
                            duration_ms,
                            error_message: Some(&e.to_string()),
                        },
                    )
                    .await;
                    summary.failed += 1;
                }
            }
        }
    }

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(lock_timeout_ms: u64, lock_timeout_retries: u32) -> RunPolicy {
        RunPolicy {
            dry_run: false,
            force: false,
            skip_active_vacuum: false,
            check_xmin_horizon: false,
            lock_timeout_ms,
            lock_timeout_retries,
            lock_timeout_retry_delay_ms: 50,
            deadline: None,
            tuning: None,
            run_started_at: std::time::SystemTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn test_lock_timeout_skip_message_uses_configured_value() {
        assert_eq!(
            lock_timeout_skip_message(policy(2000, 0), "public", "big"),
            "Skipping \"public\".\"big\" — could not acquire lock within 2000ms"
        );
    }

    #[test]
    fn test_lock_timeout_skip_message_mentions_retries() {
        assert_eq!(
            lock_timeout_skip_message(policy(10, 3), "public", "big"),
            "Skipping \"public\".\"big\" — could not acquire lock within 10ms after 3 retries"
        );
    }

    fn opts(parallel: Option<u32>) -> VacuumOptions {
        VacuumOptions {
            truncate: true,
            disable_page_skipping: false,
            skip_locked: false,
            index_cleanup: None,
            parallel,
        }
    }

    fn all_flags(parallel: Option<u32>) -> VacuumOptions {
        VacuumOptions {
            truncate: false,
            disable_page_skipping: true,
            skip_locked: true,
            index_cleanup: Some(true),
            parallel,
        }
    }

    // Golden strings: with `parallel: None` the SQL must be byte-identical to
    // what the tool generated before --vacuum-parallel existed.
    #[test]
    fn test_golden_sql_without_parallel() {
        assert_eq!(
            vacuum_sql("public", "t", opts(None)),
            "VACUUM (VERBOSE) \"public\".\"t\""
        );
        assert_eq!(
            freeze_sql("public", "t", opts(None)),
            "VACUUM (VERBOSE, FREEZE, INDEX_CLEANUP FALSE) \"public\".\"t\""
        );
        assert_eq!(
            vacuum_analyze_sql("public", "t", opts(None)),
            "VACUUM (VERBOSE, ANALYZE) \"public\".\"t\""
        );
        assert_eq!(
            vacuum_sql("public", "t", all_flags(None)),
            "VACUUM (VERBOSE, TRUNCATE FALSE, DISABLE_PAGE_SKIPPING, SKIP_LOCKED, INDEX_CLEANUP TRUE) \"public\".\"t\""
        );
        assert_eq!(
            freeze_sql("public", "t", all_flags(None)),
            "VACUUM (VERBOSE, FREEZE, INDEX_CLEANUP TRUE, TRUNCATE FALSE, DISABLE_PAGE_SKIPPING, SKIP_LOCKED) \"public\".\"t\""
        );
        assert_eq!(
            vacuum_analyze_sql("public", "t", all_flags(None)),
            "VACUUM (VERBOSE, ANALYZE, TRUNCATE FALSE, DISABLE_PAGE_SKIPPING, SKIP_LOCKED, INDEX_CLEANUP TRUE) \"public\".\"t\""
        );
    }

    #[test]
    fn test_parallel_is_appended_last() {
        assert_eq!(
            vacuum_sql("public", "t", opts(Some(4))),
            "VACUUM (VERBOSE, PARALLEL 4) \"public\".\"t\""
        );
        assert_eq!(
            freeze_sql("public", "t", opts(Some(0))),
            "VACUUM (VERBOSE, FREEZE, INDEX_CLEANUP FALSE, PARALLEL 0) \"public\".\"t\""
        );
        assert_eq!(
            vacuum_analyze_sql("public", "t", all_flags(Some(4))),
            "VACUUM (VERBOSE, ANALYZE, TRUNCATE FALSE, DISABLE_PAGE_SKIPPING, SKIP_LOCKED, INDEX_CLEANUP TRUE, PARALLEL 4) \"public\".\"t\""
        );
    }
}

// ── Per-table policy ────────────────────────────────────────────────────────

/// Policy rows for this run and what to do with them.
#[derive(Default)]
pub struct TablePolicies {
    pub mode: PolicyMode,
    pub rows: Vec<PolicyRow>,
    /// XID age from which `skip` no longer holds back a freeze. 0 if unknown,
    /// so that no freeze is ever skipped on a guess.
    pub wraparound_ceiling: i64,
    /// `None` if the session settings could not be read: no tuning then.
    pub baseline: Option<Baseline>,
    pub escalate: bool,
    /// Set in enforce mode; the run loops apply it around each table.
    pub tuning: Option<&'static SessionTuning>,
}

/// A discovered candidate that policy can act on.
pub trait PolicyTarget {
    fn name(&self) -> (&str, &str);
    /// XID age, for wraparound candidates only.
    fn wraparound_age(&self) -> Option<i64> {
        None
    }
}

macro_rules! policy_target {
    ($($t:ty),*) => {$(
        impl PolicyTarget for $t {
            fn name(&self) -> (&str, &str) {
                (&self.schema_name, &self.table_name)
            }
        }
    )*};
}
policy_target!(
    TableInfo,
    BloatTableInfo,
    crate::types::NeedsVacuumTableInfo,
    crate::types::OverdueVacuumTableInfo,
    crate::types::OverdueAnalyzeTableInfo
);

impl PolicyTarget for FreezeTableInfo {
    fn name(&self) -> (&str, &str) {
        (&self.schema_name, &self.table_name)
    }
    fn wraparound_age(&self) -> Option<i64> {
        Some(self.xid_age)
    }
}

/// Read the policy table. If it cannot be read, say so and carry on with the
/// global settings.
pub async fn load_table_policies(
    client: &Client,
    mode: PolicyMode,
    max_skip_days: i32,
    escalate: bool,
    logger: &Logger,
) -> TablePolicies {
    let mut policies = TablePolicies {
        mode,
        escalate,
        ..Default::default()
    };
    if mode == PolicyMode::Off {
        return policies;
    }
    match query_policy_rows(client, max_skip_days).await {
        Ok(Some(rows)) => {
            logger.log(
                LogLevel::Info,
                &format!(
                    "Table policy ({mode:?} mode): {} active row(s).",
                    rows.len()
                ),
            );
            policies.rows = rows;
        }
        Ok(None) => logger.log(
            LogLevel::Warning,
            "Cannot observe table policy: maintainer_logbook.table_policy is missing or not \
             readable. Using global settings.",
        ),
        Err(e) => logger.log(
            LogLevel::Warning,
            &format!("Cannot observe table policy, using global settings: {e:#}"),
        ),
    }
    policies.wraparound_ceiling = get_freeze_max_age(client)
        .await
        .map(|age| age / 100 * WRAPAROUND_CEILING_PCT)
        .unwrap_or(0);
    if !policies.rows.is_empty() {
        match client.query_one(queries::GET_TUNABLE_SETTINGS, &[]).await {
            Ok(row) => {
                policies.baseline = Some(Baseline {
                    cost_delay_ms: row.get("cost_delay_ms"),
                    cost_limit: row.get("cost_limit"),
                    parallel_workers: row.get("parallel_workers"),
                    lock_timeout_ms: row.get("lock_timeout_ms"),
                });
            }
            Err(e) => logger.log(
                LogLevel::Warning,
                &format!("Cannot read session settings, policy tuning is off: {e}"),
            ),
        }
    }
    if mode == PolicyMode::Enforce {
        // Lives for the whole run; leaked once so that RunPolicy stays Copy.
        policies.tuning = policies.baseline.map(|baseline| {
            &*Box::leak(Box::new(SessionTuning {
                rows: policies.rows.clone(),
                baseline,
                escalate,
                exempt: Default::default(),
            }))
        });
    }
    policies
}

async fn query_policy_rows(client: &Client, max_skip_days: i32) -> Result<Option<Vec<PolicyRow>>> {
    let can_read: Option<bool> = client
        .query_one(queries::GET_CAN_READ_TABLE_POLICY, &[])
        .await?
        .get("can_read");
    if can_read != Some(true) {
        return Ok(None);
    }
    let rows = client
        .query(queries::FIND_TABLE_POLICIES, &[&max_skip_days])
        .await?;
    Ok(Some(
        rows.into_iter()
            .map(|row| PolicyRow {
                id: row.get("id"),
                schema_name: row.get("schema_name"),
                table_name: row.get("table_name"),
                is_pattern: row.get("is_pattern"),
                skip: row.get("skip"),
                skip_ends: row.get("skip_ends"),
                skip_modes: row.get("skip_modes"),
                priority: row.get("priority"),
                bloat_threshold_pct: row.get("bloat_threshold_pct"),
                vacuum_cost_delay_ms: row.get("vacuum_cost_delay_ms"),
                vacuum_cost_limit: row.get("vacuum_cost_limit"),
                vacuum_parallel: row.get("vacuum_parallel"),
                lock_timeout_ms: row.get("lock_timeout_ms"),
                owner_team: row.get("owner_team"),
                reason: row.get("reason"),
            })
            .collect(),
    ))
}

/// Drop skipped candidates and order the rest by priority (higher first),
/// keeping the discovery order among equals.
pub async fn apply_table_policy<T: PolicyTarget>(
    client: &Client,
    policies: &TablePolicies,
    candidates: Vec<T>,
    mode: &str,
    operation: &str,
    policy: RunPolicy,
    logger: &Logger,
) -> Vec<T> {
    if policies.rows.is_empty() {
        return candidates;
    }
    let enforce = policies.mode == PolicyMode::Enforce;
    let prefix = if enforce { "" } else { "[policy read] would: " };
    let mut kept = Vec::with_capacity(candidates.len());

    for candidate in candidates {
        let (schema, table) = candidate.name();
        let row = policy::resolve(&policies.rows, schema, table);
        let priority = row.and_then(|r| r.priority).unwrap_or(0);
        let at_ceiling = candidate
            .wraparound_age()
            .is_some_and(|age| age >= policies.wraparound_ceiling);
        if at_ceiling
            && let Some(tuning) = policies.tuning
            && let Ok(mut exempt) = tuning.exempt.lock()
        {
            exempt.insert((schema.to_string(), table.to_string()));
        }

        if let Some(row) = row.filter(|r| r.skips(mode)) {
            if let Some(age) = candidate
                .wraparound_age()
                .filter(|age| *age >= policies.wraparound_ceiling)
            {
                logger.log(
                    LogLevel::Warning,
                    &format!(
                        "\"{schema}\".\"{table}\": skip ignored, XID age {age} has reached the \
                         wraparound ceiling {} ({})",
                        policies.wraparound_ceiling,
                        row.source()
                    ),
                );
            } else {
                logger.log(
                    LogLevel::Info,
                    &format!("{prefix}skip \"{schema}\".\"{table}\" ({})", row.source()),
                );
                if enforce {
                    log_maintenance_operation(
                        client,
                        policy,
                        LogEntry {
                            schema,
                            table,
                            operation,
                            mode,
                            status: STATUS_POLICY_SKIP,
                            dead_tuples_before: None,
                            dead_tuples_reduced_approx: None,
                            duration_ms: 0,
                            error_message: Some(&row.source()),
                        },
                    )
                    .await;
                    continue;
                }
            }
        } else if let Some(row) = row.filter(|_| priority != 0) {
            logger.log(
                LogLevel::Info,
                &format!(
                    "{prefix}priority {priority} for \"{schema}\".\"{table}\" ({})",
                    row.source()
                ),
            );
        }
        // Dry-run and read mode never reach the run loops' SET, so report it here.
        if (policy.dry_run || !enforce)
            && !at_ceiling
            && let (Some(row), Some(baseline)) = (row, policies.baseline)
        {
            for setting in policy::session_settings(row, baseline, policies.escalate) {
                logger.log(
                    LogLevel::Info,
                    &format!(
                        "{prefix}set {} = {} for \"{schema}\".\"{table}\" ({})",
                        setting.name,
                        setting.value,
                        row.source()
                    ),
                );
            }
        }
        kept.push((if enforce { priority } else { 0 }, candidate));
    }

    kept.sort_by_key(|(priority, _)| std::cmp::Reverse(*priority));
    kept.into_iter().map(|(_, candidate)| candidate).collect()
}

/// The threshold to discover bloat candidates with: lower than the global one
/// only when an enforced, escalating row asks for it.
pub fn bloat_discovery_threshold(policies: &TablePolicies, global: f64) -> f64 {
    if policies.mode != PolicyMode::Enforce {
        return global;
    }
    policies
        .rows
        .iter()
        .map(|r| policy::bloat_threshold(Some(r), global, policies.escalate))
        .fold(global, f64::min)
}

/// Hold each candidate to its own bloat threshold, then apply `--limit`.
pub fn apply_bloat_thresholds(
    policies: &TablePolicies,
    mut candidates: Vec<BloatTableInfo>,
    global: f64,
    limit: i64,
    logger: &Logger,
) -> Vec<BloatTableInfo> {
    let enforce = policies.mode == PolicyMode::Enforce;
    candidates.retain(|t| {
        let row = policy::resolve(&policies.rows, &t.schema_name, &t.table_name);
        let threshold = policy::bloat_threshold(row, global, policies.escalate);
        let total = (t.n_live_tup + t.n_dead_tup).max(1);
        let pct = 100.0 * t.n_dead_tup as f64 / total as f64;
        if pct >= threshold {
            return true;
        }
        logger.log(
            LogLevel::Info,
            &format!(
                "{}\"{}\".\"{}\" is below its bloat threshold ({pct:.1}% < {threshold}%)",
                if enforce {
                    ""
                } else {
                    "[policy read] would exclude: "
                },
                t.schema_name,
                t.table_name
            ),
        );
        !enforce
    });
    candidates.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    candidates
}

/// `--also-tables` runs regardless of policy; say so when policy said skip.
pub fn warn_policy_on_explicit_tables(
    policies: &TablePolicies,
    tables: &[ExplicitTable],
    logger: &Logger,
) {
    for t in tables {
        if let Some(row) = policy::resolve(&policies.rows, &t.schema_name, &t.table_name)
            .filter(|r| r.skips("also-tables"))
        {
            logger.log(
                LogLevel::Warning,
                &format!(
                    "\"{}\".\"{}\" is listed in --also-tables and runs although policy says skip ({})",
                    t.schema_name,
                    t.table_name,
                    row.source()
                ),
            );
        }
    }
}

// ── Autovacuum-disabled inventory ───────────────────────────────────────────

pub async fn find_autovacuum_disabled_tables(
    client: &Client,
    schemas: &[String],
    table_filter: Option<&str>,
) -> Result<Vec<AutovacuumDisabledTable>> {
    let rows = client
        .query(
            queries::FIND_AUTOVACUUM_DISABLED_TABLES,
            &[&schemas, &table_filter],
        )
        .await
        .context("Failed to query tables with autovacuum disabled")?;
    Ok(rows
        .into_iter()
        .map(|row| AutovacuumDisabledTable {
            schema_name: row.get("schemaname"),
            table_name: row.get("tablename"),
            size_bytes: row.get("size_bytes"),
            n_live_tup: row.get("n_live_tup"),
            n_dead_tup: row.get("n_dead_tup"),
            xid_age: row.get("xid_age"),
            last_vacuumed: row.get("last_vacuumed"),
            scope: row.get("scope"),
        })
        .collect())
}

/// The one-line summary of the inventory.
pub fn autovacuum_disabled_summary(
    tables: &[AutovacuumDisabledTable],
    vacuum_threshold: i64,
    vacuum_scale_factor: f64,
) -> String {
    if tables.is_empty() {
        return "No tables have autovacuum disabled.".to_string();
    }
    let over = tables
        .iter()
        .filter(|t| {
            t.n_dead_tup as f64
                > vacuum_threshold as f64 + vacuum_scale_factor * t.n_live_tup as f64
        })
        .count();
    let old = tables
        .iter()
        .filter(|t| t.xid_age > AUTOVACUUM_DISABLED_XID_AGE)
        .count();
    format!(
        "Autovacuum is disabled on {} table(s) ({over} over the needs-vacuum threshold, \
         {old} with XID age above {}M)",
        tables.len(),
        AUTOVACUUM_DISABLED_XID_AGE / 1_000_000
    )
}

/// Log the summary and one warning per table, up to the cap.
pub fn log_autovacuum_disabled(
    tables: &[AutovacuumDisabledTable],
    vacuum_threshold: i64,
    vacuum_scale_factor: f64,
    logger: &Arc<Logger>,
) {
    logger.log(
        LogLevel::Info,
        &autovacuum_disabled_summary(tables, vacuum_threshold, vacuum_scale_factor),
    );
    for t in tables.iter().take(AUTOVACUUM_DISABLED_LIST_CAP) {
        logger.log_with_context(
            LogLevel::Warning,
            &format!(
                "Autovacuum disabled ({}): \"{}\".\"{}\" size_bytes={} live={} dead={} \
                 xid_age={} last_vacuum={}",
                t.scope,
                t.schema_name,
                t.table_name,
                t.size_bytes,
                t.n_live_tup,
                t.n_dead_tup,
                t.xid_age,
                t.last_vacuumed.as_deref().unwrap_or("never"),
            ),
            LogContext {
                schema: Some(&t.schema_name),
                table_name: Some(&t.table_name),
                xid_age: Some(t.xid_age),
                autovacuum_disabled: Some(true),
                ..Default::default()
            },
        );
    }
    if tables.len() > AUTOVACUUM_DISABLED_LIST_CAP {
        logger.log(
            LogLevel::Warning,
            &format!(
                "... and {} more table(s) with autovacuum disabled",
                tables.len() - AUTOVACUUM_DISABLED_LIST_CAP
            ),
        );
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;

    /// `maintenance_logbook.status` is VARCHAR(16); a longer value fails the INSERT.
    #[test]
    fn logbook_statuses_fit_the_column() {
        for status in [
            STATUS_SUCCESS,
            STATUS_ERROR,
            STATUS_CANCELLED,
            STATUS_POLICY_SKIP,
        ] {
            assert!(status.len() <= 16, "{status} is too long");
        }
    }

    #[test]
    fn views_only_rely_on_written_statuses() {
        for view in [
            crate::schema::TABLE_HEALTH_VIEW,
            crate::schema::REPEAT_OFFENDERS_VIEW,
        ] {
            for part in view.select.split("status = '").skip(1) {
                let status = part.split('\'').next().unwrap_or_default();
                assert!([STATUS_SUCCESS, STATUS_ERROR, STATUS_CANCELLED].contains(&status));
            }
        }
    }
}

#[cfg(test)]
mod autovacuum_disabled_tests {
    use super::*;

    fn table(n_dead_tup: i64, xid_age: i64) -> AutovacuumDisabledTable {
        AutovacuumDisabledTable {
            schema_name: "s".into(),
            table_name: "t".into(),
            size_bytes: 0,
            n_live_tup: 1000,
            n_dead_tup,
            xid_age,
            last_vacuumed: None,
            scope: "table".into(),
        }
    }

    #[test]
    fn summary_counts_threshold_and_xid_age() {
        // Threshold is 50 + 0.2 * 1000 = 250.
        let tables = [table(251, 10), table(250, 150_000_001), table(0, 0)];
        assert_eq!(
            autovacuum_disabled_summary(&tables, 50, 0.2),
            "Autovacuum is disabled on 3 table(s) (1 over the needs-vacuum threshold, \
             1 with XID age above 150M)"
        );
        assert_eq!(
            autovacuum_disabled_summary(&[], 50, 0.2),
            "No tables have autovacuum disabled."
        );
    }
}
