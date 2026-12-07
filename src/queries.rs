// Session setup
pub const SET_STATEMENT_TIMEOUT: &str = "SET statement_timeout TO 0";
pub const SET_IDLE_SESSION_TIMEOUT: &str = "SET idle_session_timeout TO 0";
pub const SET_APPLICATION_NAME: &str = "SET application_name TO 'pg-maintainer'";

// Shutdown handling — run on a separate control connection.
pub const GET_BACKEND_PID: &str = "SELECT pg_backend_pid()";

/// State of the maintenance backend ($1 = pid). Columns:
///   active              — state = 'active'
///   maintenance_running — active AND the statement is a VACUUM or ANALYZE, so a
///                         discovery query or logbook INSERT is never cancelled
///   query_start         — start of the current statement, as text, used to tell
///                         "still the same statement" apart from "a new one"
pub const GET_BACKEND_ACTIVITY: &str = r#"
SELECT coalesce(state = 'active', false) AS active,
       coalesce(state = 'active' AND query ~* '^\s*(vacuum|analyze)\y', false) AS maintenance_running,
       query_start::text AS query_start
FROM pg_stat_activity
WHERE pid = $1
"#;

pub const CANCEL_BACKEND: &str = "SELECT pg_cancel_backend($1)";
pub const TERMINATE_BACKEND: &str = "SELECT pg_terminate_backend($1)";

// Schema discovery — excludes system and tool-managed schemas
pub const GET_ALL_USER_SCHEMAS: &str = r#"
    SELECT nspname
    FROM pg_namespace
    WHERE nspname NOT IN (
        'pg_catalog', 'information_schema', 'pg_toast',
        'pg_temp_1', 'pg_toast_temp_1', 'maintainer_logbook'
    )
    AND nspname NOT LIKE 'pg_temp_%'
    AND nspname NOT LIKE 'pg_toast_temp_%'
    ORDER BY nspname;
"#;

/// Tables that have NEVER been vacuumed (neither manual nor autovacuum).
///
/// Default ordering: dead tuple count descending so the most bloated tables come first.
/// Excludes partitioned parent tables (relkind = 'p'). `last_maintained` is always
/// NULL for this mode by definition (candidacy requires both timestamps NULL) — it
/// is still returned so the shared row-mapping code in operations.rs works unchanged.
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = minimum table size in bytes (i64)
///   $3 = maximum table size in bytes (i64)
///   $4 = limit (i64, use i64::MAX for no limit)
pub const FIND_NEVER_VACUUMED: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1)  AS n_live_tup,
        COALESCE(t.n_dead_tup, -1)  AS n_dead_tup,
        pg_table_size(t.relid)      AS size_bytes,
        GREATEST(t.last_vacuum, t.last_autovacuum) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND c.relkind != 'p'
      AND t.last_vacuum     IS NULL
      AND t.last_autovacuum IS NULL
      AND pg_table_size(t.relid) BETWEEN $2 AND $3
    ORDER BY t.n_dead_tup DESC NULLS LAST,
             t.n_live_tup DESC NULLS LAST
    LIMIT $4;
"#;

/// Same as FIND_NEVER_VACUUMED, ordered by table size descending (largest first).
/// Parameters: same as FIND_NEVER_VACUUMED.
pub const FIND_NEVER_VACUUMED_BY_SIZE: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1)  AS n_live_tup,
        COALESCE(t.n_dead_tup, -1)  AS n_dead_tup,
        pg_table_size(t.relid)      AS size_bytes,
        GREATEST(t.last_vacuum, t.last_autovacuum) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND c.relkind != 'p'
      AND t.last_vacuum     IS NULL
      AND t.last_autovacuum IS NULL
      AND pg_table_size(t.relid) BETWEEN $2 AND $3
    ORDER BY size_bytes DESC
    LIMIT $4;
"#;

/// Same as FIND_NEVER_VACUUMED, ordered by last-maintained ascending (NULLS FIRST).
/// Every row is NULL for this mode by definition, so this ordering is a no-op tie —
/// still provided for API symmetry across all 5 modes.
/// Parameters: same as FIND_NEVER_VACUUMED.
pub const FIND_NEVER_VACUUMED_BY_LAST_MAINTAINED: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1)  AS n_live_tup,
        COALESCE(t.n_dead_tup, -1)  AS n_dead_tup,
        pg_table_size(t.relid)      AS size_bytes,
        GREATEST(t.last_vacuum, t.last_autovacuum) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND c.relkind != 'p'
      AND t.last_vacuum     IS NULL
      AND t.last_autovacuum IS NULL
      AND pg_table_size(t.relid) BETWEEN $2 AND $3
    ORDER BY last_maintained ASC NULLS FIRST
    LIMIT $4;
"#;

/// Same as FIND_NEVER_VACUUMED but scoped to a single table.
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = table name (text)
///   $3 = minimum table size in bytes (i64)
///   $4 = maximum table size in bytes (i64)
pub const FIND_NEVER_VACUUMED_TABLE: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1)  AS n_live_tup,
        COALESCE(t.n_dead_tup, -1)  AS n_dead_tup,
        pg_table_size(t.relid)      AS size_bytes,
        GREATEST(t.last_vacuum, t.last_autovacuum) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND t.relname = $2
      AND c.relkind != 'p'
      AND t.last_vacuum     IS NULL
      AND t.last_autovacuum IS NULL
      AND pg_table_size(t.relid) BETWEEN $3 AND $4
    ORDER BY t.n_dead_tup DESC NULLS LAST,
             t.n_live_tup DESC NULLS LAST;
"#;

/// Tables that have NEVER been analyzed (neither manual nor autoanalyze).
///
/// Default ordering: estimated live row count descending (largest tables first).
/// Excludes partitioned parent tables (relkind = 'p'). `last_maintained` is always
/// NULL for this mode by definition (candidacy requires both timestamps NULL) — it
/// is still returned so the shared row-mapping code in operations.rs works unchanged.
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = minimum table size in bytes (i64)
///   $3 = maximum table size in bytes (i64)
///   $4 = limit (i64, use i64::MAX for no limit)
pub const FIND_NEVER_ANALYZED: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1) AS n_live_tup,
        COALESCE(t.n_dead_tup, -1) AS n_dead_tup,
        pg_table_size(t.relid)     AS size_bytes,
        GREATEST(t.last_analyze, t.last_autoanalyze) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND c.relkind != 'p'
      AND t.last_analyze     IS NULL
      AND t.last_autoanalyze IS NULL
      AND pg_table_size(t.relid) BETWEEN $2 AND $3
    ORDER BY t.n_live_tup DESC NULLS LAST
    LIMIT $4;
"#;

/// Same as FIND_NEVER_ANALYZED, ordered by table size descending (largest first).
/// Parameters: same as FIND_NEVER_ANALYZED.
pub const FIND_NEVER_ANALYZED_BY_SIZE: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1) AS n_live_tup,
        COALESCE(t.n_dead_tup, -1) AS n_dead_tup,
        pg_table_size(t.relid)     AS size_bytes,
        GREATEST(t.last_analyze, t.last_autoanalyze) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND c.relkind != 'p'
      AND t.last_analyze     IS NULL
      AND t.last_autoanalyze IS NULL
      AND pg_table_size(t.relid) BETWEEN $2 AND $3
    ORDER BY size_bytes DESC
    LIMIT $4;
"#;

/// Same as FIND_NEVER_ANALYZED, ordered by last-maintained ascending (NULLS FIRST).
/// Every row is NULL for this mode by definition, so this ordering is a no-op tie —
/// still provided for API symmetry across all 5 modes.
/// Parameters: same as FIND_NEVER_ANALYZED.
pub const FIND_NEVER_ANALYZED_BY_LAST_MAINTAINED: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1) AS n_live_tup,
        COALESCE(t.n_dead_tup, -1) AS n_dead_tup,
        pg_table_size(t.relid)     AS size_bytes,
        GREATEST(t.last_analyze, t.last_autoanalyze) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND c.relkind != 'p'
      AND t.last_analyze     IS NULL
      AND t.last_autoanalyze IS NULL
      AND pg_table_size(t.relid) BETWEEN $2 AND $3
    ORDER BY last_maintained ASC NULLS FIRST
    LIMIT $4;
"#;

/// Same as FIND_NEVER_ANALYZED but scoped to a single table.
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = table name (text)
///   $3 = minimum table size in bytes (i64)
///   $4 = maximum table size in bytes (i64)
pub const FIND_NEVER_ANALYZED_TABLE: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1) AS n_live_tup,
        COALESCE(t.n_dead_tup, -1) AS n_dead_tup,
        pg_table_size(t.relid)     AS size_bytes,
        GREATEST(t.last_analyze, t.last_autoanalyze) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND t.relname = $2
      AND c.relkind != 'p'
      AND t.last_analyze     IS NULL
      AND t.last_autoanalyze IS NULL
      AND pg_table_size(t.relid) BETWEEN $3 AND $4
    ORDER BY t.n_live_tup DESC NULLS LAST;
"#;

/// Tables whose transaction age has exceeded autovacuum_freeze_max_age and therefore
/// need an aggressive VACUUM FREEZE to push back the wraparound horizon.
///
/// Includes regular tables ('r'), TOAST tables ('t'), and materialized views ('m').
/// System schemas (pg_catalog, information_schema, pg_toast) are excluded because
/// PostgreSQL manages freezing for those itself.
///
/// Default ordering: XID age descending (worst first). Uses pg_stat_all_tables (not
/// pg_stat_user_tables) for last_maintained because the candidate set includes TOAST
/// tables, which live outside pg_stat_user_tables's schema filter.
///
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = minimum XID age threshold (bigint) — defaults to autovacuum_freeze_max_age
///   $3 = minimum table size in bytes (i64)
///   $4 = maximum table size in bytes (i64)
///   $5 = limit (i64, use i64::MAX for no limit)
pub const FIND_WRAPAROUND_CANDIDATES: &str = r#"
    SELECT
        n.nspname                                               AS schema_name,
        c.relname                                               AS table_name,
        age(c.relfrozenxid)::bigint                             AS xid_age,
        current_setting('autovacuum_freeze_max_age')::bigint    AS freeze_max_age,
        pg_table_size(c.oid)                                    AS size_bytes,
        GREATEST(su.last_vacuum, su.last_autovacuum)            AS last_maintained
    FROM pg_class c
    JOIN pg_namespace n ON n.oid = c.relnamespace
    LEFT JOIN pg_stat_all_tables su ON su.relid = c.oid
    WHERE c.relkind IN ('r', 't', 'm')
      AND n.nspname = ANY($1::text[])
      AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
      AND age(c.relfrozenxid) > $2::bigint
      AND pg_table_size(c.oid) BETWEEN $3 AND $4
    ORDER BY age(c.relfrozenxid) DESC
    LIMIT $5;
"#;

/// Same as FIND_WRAPAROUND_CANDIDATES, ordered by table size descending (largest first).
/// Parameters: same as FIND_WRAPAROUND_CANDIDATES.
pub const FIND_WRAPAROUND_CANDIDATES_BY_SIZE: &str = r#"
    SELECT
        n.nspname                                               AS schema_name,
        c.relname                                               AS table_name,
        age(c.relfrozenxid)::bigint                             AS xid_age,
        current_setting('autovacuum_freeze_max_age')::bigint    AS freeze_max_age,
        pg_table_size(c.oid)                                    AS size_bytes,
        GREATEST(su.last_vacuum, su.last_autovacuum)            AS last_maintained
    FROM pg_class c
    JOIN pg_namespace n ON n.oid = c.relnamespace
    LEFT JOIN pg_stat_all_tables su ON su.relid = c.oid
    WHERE c.relkind IN ('r', 't', 'm')
      AND n.nspname = ANY($1::text[])
      AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
      AND age(c.relfrozenxid) > $2::bigint
      AND pg_table_size(c.oid) BETWEEN $3 AND $4
    ORDER BY size_bytes DESC
    LIMIT $5;
"#;

/// Same as FIND_WRAPAROUND_CANDIDATES, ordered by last-maintained ascending (oldest/never first).
/// Parameters: same as FIND_WRAPAROUND_CANDIDATES.
pub const FIND_WRAPAROUND_CANDIDATES_BY_LAST_MAINTAINED: &str = r#"
    SELECT
        n.nspname                                               AS schema_name,
        c.relname                                               AS table_name,
        age(c.relfrozenxid)::bigint                             AS xid_age,
        current_setting('autovacuum_freeze_max_age')::bigint    AS freeze_max_age,
        pg_table_size(c.oid)                                    AS size_bytes,
        GREATEST(su.last_vacuum, su.last_autovacuum)            AS last_maintained
    FROM pg_class c
    JOIN pg_namespace n ON n.oid = c.relnamespace
    LEFT JOIN pg_stat_all_tables su ON su.relid = c.oid
    WHERE c.relkind IN ('r', 't', 'm')
      AND n.nspname = ANY($1::text[])
      AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
      AND age(c.relfrozenxid) > $2::bigint
      AND pg_table_size(c.oid) BETWEEN $3 AND $4
    ORDER BY last_maintained ASC NULLS FIRST
    LIMIT $5;
"#;

/// Same as FIND_WRAPAROUND_CANDIDATES but scoped to a single table.
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = minimum XID age threshold (bigint)
///   $3 = table name (text)
///   $4 = minimum table size in bytes (i64)
///   $5 = maximum table size in bytes (i64)
pub const FIND_WRAPAROUND_CANDIDATES_TABLE: &str = r#"
    SELECT
        n.nspname                                               AS schema_name,
        c.relname                                               AS table_name,
        age(c.relfrozenxid)::bigint                             AS xid_age,
        current_setting('autovacuum_freeze_max_age')::bigint    AS freeze_max_age,
        pg_table_size(c.oid)                                    AS size_bytes,
        GREATEST(su.last_vacuum, su.last_autovacuum)            AS last_maintained
    FROM pg_class c
    JOIN pg_namespace n ON n.oid = c.relnamespace
    LEFT JOIN pg_stat_all_tables su ON su.relid = c.oid
    WHERE c.relkind IN ('r', 't', 'm')
      AND n.nspname = ANY($1::text[])
      AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
      AND age(c.relfrozenxid) > $2::bigint
      AND c.relname = $3
      AND pg_table_size(c.oid) BETWEEN $4 AND $5
    ORDER BY age(c.relfrozenxid) DESC;
"#;

/// The server's autovacuum_freeze_max_age setting in transactions.
/// Used to convert a wraparound-percentage threshold into an absolute XID age.
pub const GET_FREEZE_MAX_AGE: &str = "SELECT current_setting('autovacuum_freeze_max_age')::bigint";

/// The server's numeric version (server_version_num), e.g. 160003 for 16.3.
/// Used by connection::connect() to enforce the PostgreSQL 14 minimum.
pub const GET_SERVER_VERSION_NUM: &str = "SELECT current_setting('server_version_num')::int";

/// True if the server is in recovery (standby), false for primary.
/// Used by connection::connect() to refuse connections to standbys.
pub const GET_IS_IN_RECOVERY: &str = "SELECT pg_is_in_recovery()";

/// The server's autovacuum_analyze_threshold and autovacuum_analyze_scale_factor
/// settings. Used as the default needs-vacuum thresholds unless overridden by
/// --vacuum-threshold / --vacuum-scale-factor.
pub const GET_VACUUM_SETTINGS: &str = r#"
    SELECT
        current_setting('autovacuum_vacuum_threshold')::bigint    AS vacuum_threshold,
        current_setting('autovacuum_vacuum_scale_factor')::float8 AS vacuum_scale_factor
"#;

/// Tables with excessive dead tuples (bloat candidates).
///
/// Default ordering: bloat percentage descending (worst first).
/// Excludes partitioned parent tables (relkind = 'p').
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = bloat threshold percentage (float8)
///   $3 = minimum dead tuple count (i64)
///   $4 = minimum table size in bytes (i64)
///   $5 = maximum table size in bytes (i64)
///   $6 = limit (i64, use i64::MAX for no limit)
pub const FIND_BLOAT_CANDIDATES: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1)  AS n_live_tup,
        COALESCE(t.n_dead_tup, -1)  AS n_dead_tup,
        pg_table_size(t.relid)      AS size_bytes,
        GREATEST(t.last_vacuum, t.last_autovacuum) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND c.relkind != 'p'
      AND t.n_dead_tup >= $3
      AND pg_table_size(t.relid) BETWEEN $4 AND $5
      AND (100.0 * t.n_dead_tup / NULLIF(t.n_live_tup + t.n_dead_tup, 0)) >= $2::float8
    ORDER BY (100.0 * t.n_dead_tup / NULLIF(t.n_live_tup + t.n_dead_tup, 0)) DESC
    LIMIT $6;
"#;

/// Same as FIND_BLOAT_CANDIDATES, ordered by table size descending (largest first).
/// Parameters: same as FIND_BLOAT_CANDIDATES.
pub const FIND_BLOAT_CANDIDATES_BY_SIZE: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1)  AS n_live_tup,
        COALESCE(t.n_dead_tup, -1)  AS n_dead_tup,
        pg_table_size(t.relid)      AS size_bytes,
        GREATEST(t.last_vacuum, t.last_autovacuum) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND c.relkind != 'p'
      AND t.n_dead_tup >= $3
      AND pg_table_size(t.relid) BETWEEN $4 AND $5
      AND (100.0 * t.n_dead_tup / NULLIF(t.n_live_tup + t.n_dead_tup, 0)) >= $2::float8
    ORDER BY size_bytes DESC
    LIMIT $6;
"#;

/// Same as FIND_BLOAT_CANDIDATES, ordered by last-maintained ascending (oldest/never first).
/// Parameters: same as FIND_BLOAT_CANDIDATES.
pub const FIND_BLOAT_CANDIDATES_BY_LAST_MAINTAINED: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1)  AS n_live_tup,
        COALESCE(t.n_dead_tup, -1)  AS n_dead_tup,
        pg_table_size(t.relid)      AS size_bytes,
        GREATEST(t.last_vacuum, t.last_autovacuum) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND c.relkind != 'p'
      AND t.n_dead_tup >= $3
      AND pg_table_size(t.relid) BETWEEN $4 AND $5
      AND (100.0 * t.n_dead_tup / NULLIF(t.n_live_tup + t.n_dead_tup, 0)) >= $2::float8
    ORDER BY last_maintained ASC NULLS FIRST
    LIMIT $6;
"#;

/// Same as FIND_BLOAT_CANDIDATES but scoped to a single table.
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = table name (text)
///   $3 = bloat threshold percentage (float8)
///   $4 = minimum dead tuple count (i64)
///   $5 = minimum table size in bytes (i64)
///   $6 = maximum table size in bytes (i64)
pub const FIND_BLOAT_CANDIDATES_TABLE: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1)  AS n_live_tup,
        COALESCE(t.n_dead_tup, -1)  AS n_dead_tup,
        pg_table_size(t.relid)      AS size_bytes,
        GREATEST(t.last_vacuum, t.last_autovacuum) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND t.relname = $2
      AND c.relkind != 'p'
      AND t.n_dead_tup >= $4
      AND pg_table_size(t.relid) BETWEEN $5 AND $6
      AND (100.0 * t.n_dead_tup / NULLIF(t.n_live_tup + t.n_dead_tup, 0)) >= $3::float8
    ORDER BY (100.0 * t.n_dead_tup / NULLIF(t.n_live_tup + t.n_dead_tup, 0)) DESC;
"#;

/// PIDs of active VACUUM or autovacuum workers currently operating on a specific table.
///
/// Joins pg_stat_progress_vacuum to pg_stat_activity, pg_class, and pg_namespace
/// to identify the exact table. Returns both the PID and backend_type so the caller
/// can distinguish autovacuum workers from manual VACUUM sessions.
/// Parameters:
///   $1 = schema name (text)
///   $2 = table name (text)
pub const FIND_ACTIVE_VACUUMS_ON_TABLE: &str = r#"
    SELECT psa.pid, psa.backend_type
    FROM pg_stat_progress_vacuum ppv
    JOIN pg_stat_activity psa ON psa.pid  = ppv.pid
    JOIN pg_class         pc  ON pc.oid   = ppv.relid
    JOIN pg_namespace     pn  ON pn.oid   = pc.relnamespace
    WHERE pn.nspname = $1
      AND pc.relname = $2
"#;

/// Tables where dead tuples exceed the autovacuum threshold formula
/// (vacuum_threshold + vacuum_scale_factor * n_live_tup).
///
/// Default ordering: n_dead_tup descending (most bloat first).
/// Excludes partitioned parent tables (relkind = 'p').
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = flat dead-tuple floor (bigint)
///   $3 = scale factor applied to live row count (float8)
///   $4 = minimum table size in bytes (i64)
///   $5 = maximum table size in bytes (i64)
///   $6 = limit (i64, use i64::MAX for no limit)
pub const FIND_NEEDS_VACUUM: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1)  AS n_live_tup,
        COALESCE(t.n_dead_tup, -1)  AS n_dead_tup,
        pg_table_size(t.relid)      AS size_bytes,
        GREATEST(t.last_vacuum, t.last_autovacuum) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND c.relkind != 'p'
      AND pg_table_size(t.relid) BETWEEN $4 AND $5
      AND t.n_dead_tup > ($2::bigint + $3::float8 * COALESCE(t.n_live_tup, 0))
    ORDER BY t.n_dead_tup DESC NULLS LAST
    LIMIT $6;
"#;

/// Same as FIND_NEEDS_VACUUM, ordered by table size descending (largest first).
/// Parameters: same as FIND_NEEDS_VACUUM.
pub const FIND_NEEDS_VACUUM_BY_SIZE: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1)  AS n_live_tup,
        COALESCE(t.n_dead_tup, -1)  AS n_dead_tup,
        pg_table_size(t.relid)      AS size_bytes,
        GREATEST(t.last_vacuum, t.last_autovacuum) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND c.relkind != 'p'
      AND pg_table_size(t.relid) BETWEEN $4 AND $5
      AND t.n_dead_tup > ($2::bigint + $3::float8 * COALESCE(t.n_live_tup, 0))
    ORDER BY size_bytes DESC
    LIMIT $6;
"#;

/// Same as FIND_NEEDS_VACUUM, ordered by last-maintained ascending (oldest first).
/// Parameters: same as FIND_NEEDS_VACUUM.
pub const FIND_NEEDS_VACUUM_BY_LAST_MAINTAINED: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1)  AS n_live_tup,
        COALESCE(t.n_dead_tup, -1)  AS n_dead_tup,
        pg_table_size(t.relid)      AS size_bytes,
        GREATEST(t.last_vacuum, t.last_autovacuum) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND c.relkind != 'p'
      AND pg_table_size(t.relid) BETWEEN $4 AND $5
      AND t.n_dead_tup > ($2::bigint + $3::float8 * COALESCE(t.n_live_tup, 0))
    ORDER BY last_maintained ASC NULLS FIRST
    LIMIT $6;
"#;

/// Same as FIND_NEEDS_VACUUM but scoped to a single table.
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = table name (text)
///   $3 = flat dead-tuple floor (bigint)
///   $4 = scale factor applied to live row count (float8)
///   $5 = minimum table size in bytes (i64)
///   $6 = maximum table size in bytes (i64)
pub const FIND_NEEDS_VACUUM_TABLE: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1)  AS n_live_tup,
        COALESCE(t.n_dead_tup, -1)  AS n_dead_tup,
        pg_table_size(t.relid)      AS size_bytes,
        GREATEST(t.last_vacuum, t.last_autovacuum) AS last_maintained
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND t.relname = $2
      AND c.relkind != 'p'
      AND pg_table_size(t.relid) BETWEEN $5 AND $6
      AND t.n_dead_tup > ($3::bigint + $4::float8 * COALESCE(t.n_live_tup, 0))
    ORDER BY t.n_dead_tup DESC NULLS LAST;
"#;

/// The server's autovacuum_vacuum_max_threshold (PostgreSQL 18+ only — the GUC
/// does not exist on older servers, so callers must check the version first).
pub const GET_VACUUM_MAX_THRESHOLD: &str =
    "SELECT current_setting('autovacuum_vacuum_max_threshold')::bigint";

/// Shared body of the max-threshold-aware needs-vacuum discovery query.
/// `$frozen_expr` is the fraction of pages that are all-frozen: `relallfrozen`
/// exists on PostgreSQL 18+ only, so older servers pass a constant instead.
macro_rules! needs_vacuum_max_thr_sql {
    ($frozen_expr:literal) => {
        concat!(
            r#"
    WITH g AS (
      SELECT current_setting('autovacuum_vacuum_threshold')::float8           AS thr,
             current_setting('autovacuum_vacuum_scale_factor')::float8        AS sf,
             current_setting('autovacuum_vacuum_insert_threshold')::float8    AS ins_thr,
             current_setting('autovacuum_vacuum_insert_scale_factor')::float8 AS ins_sf
    ), t AS (
      SELECT s.relid, s.schemaname, s.relname, s.n_live_tup, s.n_dead_tup, s.n_ins_since_vacuum,
             GREATEST(s.last_autovacuum, s.last_vacuum) AS last_maintained,
             GREATEST(c.reltuples, 0) AS reltuples,
             "#,
            $frozen_expr,
            r#" AS frozen_frac,
             COALESCE(o.thr, g.thr) AS thr, COALESCE(o.sf, g.sf) AS sf,
             COALESCE(o.max_thr, $2::float8) AS max_thr,
             COALESCE(o.ins_thr, g.ins_thr) AS ins_thr, COALESCE(o.ins_sf, g.ins_sf) AS ins_sf
      FROM pg_stat_user_tables s
      JOIN pg_class c ON c.oid = s.relid
      CROSS JOIN g
      LEFT JOIN LATERAL (
        SELECT max(option_value) FILTER (WHERE option_name = 'autovacuum_vacuum_threshold')::float8           AS thr,
               max(option_value) FILTER (WHERE option_name = 'autovacuum_vacuum_scale_factor')::float8        AS sf,
               max(option_value) FILTER (WHERE option_name = 'autovacuum_vacuum_max_threshold')::float8       AS max_thr,
               max(option_value) FILTER (WHERE option_name = 'autovacuum_vacuum_insert_threshold')::float8    AS ins_thr,
               max(option_value) FILTER (WHERE option_name = 'autovacuum_vacuum_insert_scale_factor')::float8 AS ins_sf
        FROM pg_options_to_table(c.reloptions)
      ) o ON true
      WHERE s.schemaname = ANY($1::text[])
        AND c.relkind != 'p'
        AND pg_table_size(s.relid) BETWEEN $3 AND $4
        AND ($5::text IS NULL OR s.relname = $5::text)
    ), x AS (
      SELECT t.*,
             CASE WHEN max_thr >= 0 THEN LEAST(thr + sf * reltuples, max_thr)
                  ELSE thr + sf * reltuples END AS vac_thr,
             ins_thr + ins_sf * reltuples * frozen_frac AS ins_thr_eff
      FROM t
    )
    SELECT schemaname,
           relname AS tablename,
           COALESCE(n_live_tup, -1) AS n_live_tup,
           COALESCE(n_dead_tup, -1) AS n_dead_tup,
           pg_table_size(relid)     AS size_bytes,
           last_maintained
    FROM x
    WHERE n_dead_tup > vac_thr
       OR (ins_thr >= 0 AND n_ins_since_vacuum > ins_thr_eff)
    ORDER BY n_dead_tup DESC NULLS LAST
"#
        )
    };
}

/// Needs-vacuum discovery that mirrors autovacuum's real trigger on PostgreSQL 18+:
/// per-table reloptions, the autovacuum_vacuum_max_threshold cap, and the
/// insert-threshold trigger (accounting for all-frozen pages via relallfrozen).
/// Excludes partitioned parent tables. Ordering/limit are applied after merging
/// with the classic needs-vacuum candidates, so there is no LIMIT here.
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = max-threshold cap in dead tuples (float8; negative = no cap)
///   $3 = minimum table size in bytes (i64)
///   $4 = maximum table size in bytes (i64)
///   $5 = table name filter (text, NULL for all tables)
pub const FIND_NEEDS_VACUUM_MAX_THR: &str =
    needs_vacuum_max_thr_sql!("COALESCE(1 - c.relallfrozen::float8 / NULLIF(c.relpages, 0), 1)");

/// Same as FIND_NEEDS_VACUUM_MAX_THR for PostgreSQL 14–17, where `relallfrozen`
/// does not exist (the insert threshold is not reduced for frozen pages).
/// Parameters: same as FIND_NEEDS_VACUUM_MAX_THR.
pub const FIND_NEEDS_VACUUM_MAX_THR_PRE18: &str = needs_vacuum_max_thr_sql!("1::float8");

/// Tables whose most recent VACUUM (manual or auto) is older than the configured
/// number of days. Never-vacuumed tables are excluded (GREATEST returns NULL when
/// both inputs are NULL).
///
/// Ordered by age ascending (oldest first).
/// Excludes partitioned parent tables (relkind = 'p').
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = number of days (int)
///   $3 = minimum table size in bytes (i64)
///   $4 = maximum table size in bytes (i64)
///   $5 = limit (i64, use i64::MAX for no limit)
pub const FIND_VACUUM_OVERDUE: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1) AS n_live_tup,
        COALESCE(t.n_dead_tup, -1) AS n_dead_tup,
        EXTRACT(EPOCH FROM now() - GREATEST(t.last_vacuum, t.last_autovacuum))::float8
            / 86400.0 AS days_since_vacuum
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND c.relkind != 'p'
      AND GREATEST(t.last_vacuum, t.last_autovacuum) < now() - make_interval(days => $2::int)
      AND pg_table_size(t.relid) BETWEEN $3 AND $4
    ORDER BY GREATEST(t.last_vacuum, t.last_autovacuum) ASC
    LIMIT $5;
"#;

/// Same as FIND_VACUUM_OVERDUE but scoped to a single table.
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = table name (text)
///   $3 = number of days (int)
///   $4 = minimum table size in bytes (i64)
///   $5 = maximum table size in bytes (i64)
pub const FIND_VACUUM_OVERDUE_TABLE: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1) AS n_live_tup,
        COALESCE(t.n_dead_tup, -1) AS n_dead_tup,
        EXTRACT(EPOCH FROM now() - GREATEST(t.last_vacuum, t.last_autovacuum))::float8
            / 86400.0 AS days_since_vacuum
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND t.relname = $2
      AND c.relkind != 'p'
      AND GREATEST(t.last_vacuum, t.last_autovacuum) < now() - make_interval(days => $3::int)
      AND pg_table_size(t.relid) BETWEEN $4 AND $5
    ORDER BY GREATEST(t.last_vacuum, t.last_autovacuum) ASC;
"#;

/// Tables whose most recent ANALYZE (manual or auto) is older than the configured
/// number of days. Never-analyzed tables are excluded (GREATEST returns NULL when
/// both inputs are NULL).
///
/// Ordered by age ascending (oldest first).
/// Excludes partitioned parent tables (relkind = 'p').
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = number of days (int)
///   $3 = minimum table size in bytes (i64)
///   $4 = maximum table size in bytes (i64)
///   $5 = limit (i64, use i64::MAX for no limit)
pub const FIND_ANALYZE_OVERDUE: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1)          AS n_live_tup,
        COALESCE(t.n_mod_since_analyze, -1) AS n_mod_since_analyze,
        EXTRACT(EPOCH FROM now() - GREATEST(t.last_analyze, t.last_autoanalyze))::float8
            / 86400.0 AS days_since_analyze
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND c.relkind != 'p'
      AND GREATEST(t.last_analyze, t.last_autoanalyze) < now() - make_interval(days => $2::int)
      AND pg_table_size(t.relid) BETWEEN $3 AND $4
    ORDER BY GREATEST(t.last_analyze, t.last_autoanalyze) ASC
    LIMIT $5;
"#;

/// Same as FIND_ANALYZE_OVERDUE but scoped to a single table.
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = table name (text)
///   $3 = number of days (int)
///   $4 = minimum table size in bytes (i64)
///   $5 = maximum table size in bytes (i64)
pub const FIND_ANALYZE_OVERDUE_TABLE: &str = r#"
    SELECT
        t.schemaname,
        t.relname AS tablename,
        COALESCE(t.n_live_tup, -1)          AS n_live_tup,
        COALESCE(t.n_mod_since_analyze, -1) AS n_mod_since_analyze,
        EXTRACT(EPOCH FROM now() - GREATEST(t.last_analyze, t.last_autoanalyze))::float8
            / 86400.0 AS days_since_analyze
    FROM pg_stat_user_tables t
    JOIN pg_class c ON c.oid = t.relid
    WHERE t.schemaname = ANY($1::text[])
      AND t.relname = $2
      AND c.relkind != 'p'
      AND GREATEST(t.last_analyze, t.last_autoanalyze) < now() - make_interval(days => $3::int)
      AND pg_table_size(t.relid) BETWEEN $4 AND $5
    ORDER BY GREATEST(t.last_analyze, t.last_autoanalyze) ASC;
"#;

/// Get the dead tuple count for a specific table.
/// Parameters:
///   $1 = schema name (text)
///   $2 = table name (text)
pub const GET_DEAD_TUPLE_COUNT: &str = r#"
    SELECT COALESCE(n_dead_tup, 0) AS n_dead_tup
    FROM pg_stat_user_tables
    WHERE schemaname = $1 AND relname = $2;
"#;

/// Insert a maintenance operation log entry into maintainer_logbook.
/// Parameters:
///   $1 = schema_name (text)
///   $2 = table_name (text)
///   $3 = operation (text) — "VACUUM", "ANALYZE", or "FREEZE"
///   $4 = mode (text) — "never-vacuumed", "prevent-bloat", "prevent-wraparound", "never-analyzed", or "needs-vacuum"
///   $5 = status (text) — "success" or "error"
///   $6 = dead_tuples_before (bigint, nullable)
///   $7 = dead_tuples_removed (bigint, nullable; approximate decrease in n_dead_tup)
///   $8 = duration_ms (bigint)
///   $9 = error_message (text, nullable)
pub const INSERT_MAINTENANCE_LOG: &str = r#"
    INSERT INTO maintainer_logbook.maintenance_logbook
      (schema_name, table_name, operation, mode, status,
       dead_tuples_before, dead_tuples_removed, duration_ms, error_message, run_started_at)
    VALUES
      ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
"#;

/// Every standby currently streaming from this primary, with its replay lag.
///
/// `replay_lag` is the round trip the primary observes: from flushing WAL locally
/// to the standby confirming it has replayed it. It is NULL when the standby is
/// caught up and there is no recent WAL to measure against, which the caller
/// treats as zero rather than as unknown.
///
/// An empty result means either "no replicas" or "this role cannot see the view";
/// pair it with GET_CAN_READ_REPLICATION_STATS to tell those apart.
///
/// Parameters: none
pub const GET_REPLICATION_LAG: &str = r#"
    SELECT
        COALESCE(application_name, '')          AS application_name,
        COALESCE(state, '')                     AS state,
        COALESCE(sync_state, '')                AS sync_state,
        EXTRACT(EPOCH FROM replay_lag)::float8  AS replay_lag_seconds
    FROM pg_stat_replication
    ORDER BY replay_lag DESC NULLS LAST;
"#;

/// Whether the connected role may read pg_stat_replication's contents.
///
/// Without membership of pg_read_all_stats (which pg_monitor and superuser both
/// confer) the view comes back empty, indistinguishable from a cluster with no
/// replicas at all.
///
/// Parameters: none
pub const GET_CAN_READ_REPLICATION_STATS: &str = r#"
    SELECT pg_has_role(current_user, 'pg_read_all_stats', 'USAGE') AS can_read;
"#;

/// Whether the connected role may read activity/slot/prepared-xact information needed
/// for xmin horizon diagnosis.
///
/// Without membership of pg_read_all_stats (which pg_monitor and superuser both
/// confer) the role only sees its own backend, which would look identical to
/// "no blockers" and mask the real problem.
///
/// Parameters: none
pub const GET_CAN_READ_ACTIVITY_XMIN: &str = r#"
    SELECT pg_has_role(current_user, 'pg_read_all_stats', 'USAGE') AS can_read;
"#;

/// Transactions/processes currently holding back the cluster's vacuum (xmin) horizon.
/// Returns all three types of blockers (backends with open transactions, replication
/// slots, and prepared transactions), ordered by XID age descending.
///
/// Parameters: none
pub const FIND_XMIN_HORIZON_BLOCKERS: &str = r#"
    SELECT 'backend'::text AS holder_type,
           pid::text AS identifier,
           usename AS detail,
           state AS status,
           age(backend_xmin)::bigint AS xid_age,
           EXTRACT(EPOCH FROM (now() - xact_start))::bigint AS xact_duration_secs,
           EXTRACT(EPOCH FROM (now() - query_start))::bigint AS query_duration_secs,
           left(query, 200) AS query_snippet
    FROM pg_stat_activity
    WHERE backend_xmin IS NOT NULL
      AND pid <> pg_backend_pid()

    UNION ALL

    SELECT 'replication_slot', slot_name, slot_type, active::text,
           GREATEST(age(COALESCE(xmin, '0'::xid)),
                    age(COALESCE(catalog_xmin, '0'::xid))), NULL, NULL, NULL
    FROM pg_replication_slots
    WHERE xmin IS NOT NULL OR catalog_xmin IS NOT NULL

    UNION ALL

    SELECT 'prepared_xact', gid, owner, NULL,
           age(transaction), EXTRACT(EPOCH FROM (now() - prepared))::bigint, NULL, NULL
    FROM pg_prepared_xacts

    ORDER BY xid_age DESC NULLS LAST;
"#;

/// Which of the explicitly requested schema/table pairs actually exist.
///
/// Takes the request as two parallel arrays so the whole --also-tables list costs
/// one round trip. Anything requested but not returned does not exist and is
/// reported to the operator.
///
/// Accepts ordinary tables, materialized views and partitioned parents. Discovery
/// excludes partitioned parents because their partitions are found individually,
/// but an explicitly named parent is a deliberate request and VACUUM cascades.
///
/// Parameters:
///   $1 = requested schema names (text[])
///   $2 = requested table names, positionally paired with $1 (text[])
pub const FIND_EXPLICIT_TABLES: &str = r#"
    SELECT n.nspname AS schema_name,
           c.relname AS table_name
    FROM unnest($1::text[], $2::text[]) AS req(schema_name, table_name)
    JOIN pg_namespace n ON n.nspname = req.schema_name
    JOIN pg_class     c ON c.relnamespace = n.oid AND c.relname = req.table_name
    WHERE c.relkind IN ('r', 'm', 'p');
"#;

/// Tables with autovacuum disabled on the table, its TOAST table, or both.
/// Reloptions are stored as typed (`false`, `off`, `0`), hence the boolean cast.
/// Parameters:
///   $1 = array of schema names (text[])
///   $2 = table name, or NULL for all tables (text)
pub const FIND_AUTOVACUUM_DISABLED_TABLES: &str = r#"
    SELECT schemaname, tablename, size_bytes, n_live_tup, n_dead_tup, xid_age, last_vacuumed,
           CASE WHEN on_table AND on_toast THEN 'both'
                WHEN on_table THEN 'table'
                ELSE 'toast' END AS scope
    FROM (
        SELECT t.schemaname,
               t.relname AS tablename,
               pg_table_size(t.relid) AS size_bytes,
               COALESCE(t.n_live_tup, 0) AS n_live_tup,
               COALESCE(t.n_dead_tup, 0) AS n_dead_tup,
               age(c.relfrozenxid)::bigint AS xid_age,
               GREATEST(t.last_vacuum, t.last_autovacuum)::text AS last_vacuumed,
               EXISTS (SELECT 1 FROM pg_options_to_table(c.reloptions)
                       WHERE option_name = 'autovacuum_enabled'
                         AND option_value::boolean IS FALSE) AS on_table,
               EXISTS (SELECT 1 FROM pg_options_to_table(tc.reloptions)
                       WHERE option_name = 'autovacuum_enabled'
                         AND option_value::boolean IS FALSE) AS on_toast
        FROM pg_stat_user_tables t
        JOIN pg_class c ON c.oid = t.relid
        LEFT JOIN pg_class tc ON tc.oid = c.reltoastrelid
        WHERE t.schemaname = ANY($1::text[])
          AND ($2::text IS NULL OR t.relname = $2)
          AND c.relkind != 'p'
    ) s
    WHERE on_table OR on_toast
    ORDER BY xid_age DESC, schemaname, tablename;
"#;

/// Whether the policy table can be read: NULL if it does not exist.
pub const GET_CAN_READ_TABLE_POLICY: &str = r#"
    SELECT has_table_privilege(to_regclass('maintainer_logbook.table_policy'), 'SELECT') AS can_read
"#;

/// Unexpired policy rows. A skip lapses `$1` days (int) after the row was created.
pub const FIND_TABLE_POLICIES: &str = r#"
    SELECT id, schema_name, table_name, is_pattern,
           skip AND now() < created_at + make_interval(days => $1::int) AS skip,
           CASE WHEN skip THEN
               to_char(LEAST(skip_until, created_at + make_interval(days => $1::int)), 'YYYY-MM-DD')
           END AS skip_ends,
           skip_modes, priority, bloat_threshold_pct, vacuum_cost_delay_ms, vacuum_cost_limit,
           vacuum_parallel, lock_timeout_ms, owner_team, reason
    FROM maintainer_logbook.table_policy
    WHERE skip_until IS NULL OR skip_until > now()
"#;

/// The session settings that per-table overrides change, in their base units.
pub const GET_TUNABLE_SETTINGS: &str = r#"
    SELECT
        (SELECT setting::float8 FROM pg_settings WHERE name = 'vacuum_cost_delay') AS cost_delay_ms,
        (SELECT setting::bigint FROM pg_settings WHERE name = 'vacuum_cost_limit') AS cost_limit,
        (SELECT setting::bigint FROM pg_settings
          WHERE name = 'max_parallel_maintenance_workers') AS parallel_workers,
        (SELECT setting::bigint FROM pg_settings WHERE name = 'lock_timeout') AS lock_timeout_ms
"#;

pub const SET_SESSION_SETTING: &str = "SELECT set_config($1, $2, false)";
