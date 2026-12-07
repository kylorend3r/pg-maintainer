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

/// Idempotent changes applied to the logbook after its objects exist. Add new
/// columns here with `ALTER TABLE ... ADD COLUMN IF NOT EXISTS`.
const MIGRATIONS: &[&str] = &[COMMENT_BEFORE_SQL, COMMENT_REMOVED_SQL];

/// Best-effort: the logbook may be owned by another role, which must not fail the run.
async fn apply_migrations(client: &Client) {
    for statement in MIGRATIONS {
        let _ = client.execute(*statement, &[]).await;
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
}
