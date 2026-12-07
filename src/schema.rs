//! Maintenance logbook schema creation and management.

use anyhow::{Context, Result};
use tokio_postgres::Client;

use crate::config::LOGBOOK_SCHEMA_NAME as LOGBOOK_SCHEMA;

const CREATE_SCHEMA_SQL: &str = "CREATE SCHEMA maintainer_logbook";

const CREATE_LOGBOOK_TABLE_SQL: &str = r#"
    CREATE TABLE IF NOT EXISTS maintainer_logbook.maintenance_logbook (
        id                 BIGSERIAL PRIMARY KEY,
        schema_name        VARCHAR(255) NOT NULL,
        table_name         VARCHAR(255) NOT NULL,
        operation          VARCHAR(32)  NOT NULL,
        mode               VARCHAR(32)  NOT NULL,
        status             VARCHAR(16)  NOT NULL,
        dead_tuples_before BIGINT,
        dead_tuples_removed BIGINT,
        duration_ms        BIGINT,
        error_message      TEXT,
        logged_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
        run_started_at     TIMESTAMPTZ NOT NULL
    )
"#;

const CREATE_INDEX_TABLE_SQL: &str = r#"
    CREATE INDEX IF NOT EXISTS idx_maintenance_logbook_table
        ON maintainer_logbook.maintenance_logbook (schema_name, table_name)
"#;

const CREATE_INDEX_TIME_SQL: &str = r#"
    CREATE INDEX IF NOT EXISTS idx_maintenance_logbook_logged_at
        ON maintainer_logbook.maintenance_logbook (logged_at)
"#;

const COMMENT_BEFORE_SQL: &str = "COMMENT ON COLUMN maintainer_logbook.maintenance_logbook.dead_tuples_before IS \
    'Approximate: pg_stat_user_tables.n_dead_tup read before the operation (a statistics estimate)'";

const COMMENT_REMOVED_SQL: &str = "COMMENT ON COLUMN maintainer_logbook.maintenance_logbook.dead_tuples_removed IS \
    'Approximate: decrease in the n_dead_tup estimate across the operation, not an exact count of removed tuples'";

const COMMENT_RUN_STARTED_SQL: &str = "COMMENT ON COLUMN maintainer_logbook.maintenance_logbook.run_started_at IS \
    'Start of the run that wrote the row. Rows written before 3.1.0 hold the insert time'";

const VIEW_COMMENT_PREFIX: &str = "pg-maintainer view v";

/// A logbook view. Bump `version` whenever `select` changes; `CREATE OR REPLACE
/// VIEW` can only add columns at the end.
pub struct LogbookView {
    pub name: &'static str,
    pub version: u32,
    pub select: &'static str,
}

pub const TABLE_HEALTH_VIEW: LogbookView = LogbookView {
    name: "v_table_health",
    version: 2,
    select: r#"
    WITH recent AS (
        SELECT *, row_number() OVER (PARTITION BY schema_name, table_name
                                     ORDER BY logged_at DESC, id DESC) AS rn
        FROM maintainer_logbook.maintenance_logbook
        WHERE logged_at > now() - interval '30 days'
          AND status <> 'policy_skip'
    )
    SELECT schema_name, table_name,
           count(*)                                            AS attempts,
           count(*) FILTER (WHERE status = 'success')          AS ok,
           count(*) FILTER (WHERE status = 'error')            AS errors,
           count(*) FILTER (WHERE status = 'cancelled')        AS cancelled,
           max(logged_at)                                      AS last_maintained_at,
           (array_agg(status ORDER BY logged_at DESC, id DESC))[1] AS last_status,
           round(avg(duration_ms) FILTER (WHERE rn <= 3))      AS avg_ms_last3,
           round(avg(duration_ms) FILTER (WHERE rn > 3))       AS avg_ms_before,
           round(avg(dead_tuples_before))                      AS avg_dead_before,
           count(*) FILTER (WHERE status = 'success'
                 AND coalesce(dead_tuples_before, 0) > 0
                 AND coalesce(dead_tuples_removed, 0) <= 0)    AS no_effect
    FROM recent
    GROUP BY schema_name, table_name
"#,
};

// Filters on `mode`: the `operation` column only holds the command (VACUUM, ...).
pub const REPEAT_OFFENDERS_VIEW: LogbookView = LogbookView {
    name: "v_repeat_offenders",
    version: 2,
    select: r#"
    SELECT schema_name, table_name,
           count(DISTINCT logged_at::date)             AS days_flagged,
           count(*)                                    AS times_selected,
           count(*) FILTER (WHERE status = 'error')    AS errors,
           count(*) FILTER (WHERE status = 'success'
                 AND coalesce(dead_tuples_before, 0) > 0
                 AND coalesce(dead_tuples_removed, 0) <= 0) AS no_effect,
           round(avg(dead_tuples_before))              AS avg_dead_before,
           max(logged_at)                              AS last_seen,
           CASE
             WHEN count(*) FILTER (WHERE status = 'error') * 2 >= count(*)
               THEN 'recurring failure'
             WHEN count(*) FILTER (WHERE status = 'success'
                    AND coalesce(dead_tuples_before, 0) > 0
                    AND coalesce(dead_tuples_removed, 0) <= 0) * 2 >= count(*)
               THEN 'vacuum not effective: check the xmin horizon'
             ELSE 'recurring bloat: candidate for per-table autovacuum tuning'
           END AS pattern
    FROM maintainer_logbook.maintenance_logbook
    WHERE logged_at > now() - interval '14 days'
      AND mode IN ('prevent-bloat', 'needs-vacuum')
      AND status <> 'policy_skip'
    GROUP BY schema_name, table_name
    HAVING count(DISTINCT logged_at::date) >= 5
"#,
};

/// Whether a view must be (re)created. `existing` is `None` when there is no
/// view, otherwise its comment. A view without our comment, or from a newer
/// release, is left alone.
fn view_is_outdated(existing: Option<Option<&str>>, version: u32) -> bool {
    match existing {
        None => true,
        Some(comment) => comment
            .and_then(|c| c.strip_prefix(VIEW_COMMENT_PREFIX))
            .and_then(|v| v.parse::<u32>().ok())
            .is_some_and(|v| v < version),
    }
}

async fn ensure_view(client: &Client, view: &LogbookView) -> Result<(), tokio_postgres::Error> {
    let qualified = format!("{LOGBOOK_SCHEMA}.{}", view.name);
    let row = client
        .query_one(
            "SELECT to_regclass($1::text) IS NOT NULL, \
                    obj_description(to_regclass($1::text), 'pg_class')",
            &[&qualified],
        )
        .await?;
    let comment: Option<String> = row.get(1);
    let existing = row.get::<_, bool>(0).then_some(comment.as_deref());
    if view_is_outdated(existing, view.version) {
        // One implicit transaction, so a view never exists without its comment.
        client
            .batch_execute(&format!(
                "CREATE OR REPLACE VIEW {qualified} AS {}; \
                 COMMENT ON VIEW {qualified} IS '{VIEW_COMMENT_PREFIX}{}'",
                view.select, view.version
            ))
            .await?;
    }
    Ok(())
}

/// Idempotent changes applied to the logbook after its objects exist. Add new
/// columns here with `ALTER TABLE ... ADD COLUMN IF NOT EXISTS`.
const MIGRATIONS: &[&str] = &[
    COMMENT_BEFORE_SQL,
    COMMENT_REMOVED_SQL,
    COMMENT_RUN_STARTED_SQL,
];

/// Best-effort: the logbook may be owned by another role, which must not fail the run.
async fn apply_migrations(client: &Client) {
    for statement in MIGRATIONS {
        let _ = client.execute(*statement, &[]).await;
    }
    for view in [&TABLE_HEALTH_VIEW, &REPEAT_OFFENDERS_VIEW] {
        let _ = ensure_view(client, view).await;
    }
}

/// Check if a schema exists in the target database.
async fn schema_exists(client: &Client, schema_name: &str) -> Result<bool> {
    let row = client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname = $1)",
            &[&schema_name],
        )
        .await
        .context("Failed to check if schema exists")?;
    Ok(row.get(0))
}

// Includes the tuning columns so later releases need no table change.
const CREATE_POLICY_TABLE_SQL: &str = r#"
    CREATE TABLE IF NOT EXISTS maintainer_logbook.table_policy (
        id                   bigserial PRIMARY KEY,
        schema_name          text NOT NULL,
        table_name           text NOT NULL,
        is_pattern           boolean NOT NULL DEFAULT false,
        skip                 boolean NOT NULL DEFAULT false,
        skip_until           timestamptz,
        skip_modes           text[],
        priority             int,
        bloat_threshold_pct  int,
        vacuum_cost_delay_ms int,
        vacuum_cost_limit    int,
        vacuum_parallel      int,
        lock_timeout_ms      int,
        owner_team           text,
        reason               text NOT NULL,
        created_by           text NOT NULL DEFAULT current_user,
        created_at           timestamptz NOT NULL DEFAULT now()
    )
"#;

/// Create the policy table. Called only when policy is enabled.
pub async fn ensure_policy_table(client: &Client) -> Result<(), tokio_postgres::Error> {
    client.execute(CREATE_POLICY_TABLE_SQL, &[]).await?;
    Ok(())
}

/// Create the maintainer_logbook schema and tables if they don't exist.
/// Returns true if the schema was created, false if it already existed.
pub async fn ensure_logbook_schema(client: &Client) -> Result<bool> {
    let exists = schema_exists(client, LOGBOOK_SCHEMA)
        .await
        .context("Failed to check logbook schema existence")?;

    if !exists {
        client
            .execute(CREATE_SCHEMA_SQL, &[])
            .await
            .context("Failed to create logbook schema")?;
    }

    client
        .execute(CREATE_LOGBOOK_TABLE_SQL, &[])
        .await
        .context("Failed to create logbook table")?;

    client
        .execute(CREATE_INDEX_TABLE_SQL, &[])
        .await
        .context("Failed to create logbook table index")?;

    client
        .execute(CREATE_INDEX_TIME_SQL, &[])
        .await
        .context("Failed to create logbook timestamp index")?;

    apply_migrations(client).await;

    Ok(!exists)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_logbook_schema_name() {
        assert_eq!(LOGBOOK_SCHEMA, "maintainer_logbook");
    }

    #[test]
    fn test_view_is_replaced_only_when_older() {
        assert!(view_is_outdated(None, 1));
        assert!(view_is_outdated(Some(Some("pg-maintainer view v1")), 2));
        assert!(!view_is_outdated(Some(Some("pg-maintainer view v2")), 2));
        assert!(!view_is_outdated(Some(Some("pg-maintainer view v3")), 2));
        assert!(!view_is_outdated(Some(Some("hand written")), 2));
        assert!(!view_is_outdated(Some(None), 2));
    }
}
