# pg-maintainer

A single-threaded PostgreSQL table maintenance tool written in Rust. It runs up to eight sequential phases (seven opt-in modes, plus an optional explicit table list) against one or more schemas, targeting only the tables that actually need work. **Requires PostgreSQL 14+.**

![pg-maintainer dry-run demo](docs/pg-maintainer-demo.gif)

## Why pg-maintainer?

- **No extensions required** — vacuum/analyze/freeze use only standard `pg_catalog` views; bloat detection is statistics-based (`pg_stat_user_tables`), not `pgstattuple` or `pg_repack`. Works on any standard PostgreSQL installation, including managed services where you can't install extensions.
- **Targets only what needs work** — each mode discovers real candidates (never vacuumed, never analyzed, wraparound risk, or bloat above threshold) instead of blindly running maintenance across every table.
- **Safe by default** — active-vacuum detection skips conflicting tables (or terminates them with `--force`); a short `lock_timeout` (10ms by default, configurable with `--lock-timeout-ms`) makes runs fail fast instead of blocking production traffic (optionally with a few retries via `--lock-timeout-retries`); `--dry-run` previews every action before anything executes.
- **Size-aware** — `--min-table-size-gb`/`--max-table-size-gb` exclude tiny or oversized tables from any mode.
- **Flexible credentials** — `PG_PASSWORD` env var, `PG_PASSWORD_FILE` (Docker/Kubernetes secrets), `.pgpass`, or CLI flag (with an insecurity warning). No plaintext passwords required in scripts.
- **Container-ready** — ships as a Docker image; all connection config comes from environment variables or mounted secrets, so it drops straight into a Kubernetes `CronJob` or a docker-compose one-off job.
- **Single connection, sequential execution** — no thread pool, no partial state to reconcile; straightforward to reason about and safe to re-run.

## Who Is This For?

- **DBAs and SREs** who want scheduled vacuum/analyze/freeze/bloat maintenance without hand-rolling SQL scripts.
- **Teams on managed PostgreSQL** (RDS, Aurora, Cloud SQL, Supabase, Neon, etc.) where extension-based tools like `pgstattuple` or `pg_repack` aren't installable — pg-maintainer only reads standard catalog views and statistics.
- **Infrastructure/platform engineers** who want a single container or binary to drop into a cron job, Kubernetes `CronJob`, or CI pipeline step.
- **Small teams without a dedicated DBA** who need "find the tables that actually need vacuum/analyze/freeze/bloat cleanup and handle only those" without building that logic themselves.

## Table of Contents

- [Maintenance Modes](#maintenance-modes)
- [Installation](#installation)
- [Usage](#usage)
- [CLI reference](#cli-reference)
- [Environment Variables](#environment-variables)
- [Config File](#config-file)
- [License](#license)

## Maintenance Modes

| # | Mode | Operation | Targets |
|---|---|---|---|
| 1 | `never-vacuumed` | `VACUUM (VERBOSE)` | Tables where neither manual nor autovacuum has ever run |
| 2 | `never-analyzed` | `ANALYZE` | Tables where neither manual nor autoanalyze has ever run |
| 3 | `prevent-wraparound` | `VACUUM (VERBOSE, FREEZE, INDEX_CLEANUP FALSE)` | Tables whose XID age exceeds the wraparound threshold |
| 4 | `prevent-bloat` | `VACUUM (VERBOSE)` | Tables with excessive dead tuples (bloat > threshold, default 80%) |
| 5 | `needs-vacuum` | `VACUUM (VERBOSE)` | Tables where dead tuples exceed the autovacuum threshold formula, plus tables autovacuum itself would pick (per-table reloptions, `autovacuum_vacuum_max_threshold` cap reduced by 20% on PG 18+ / 100M assumed on older servers, insert threshold); the two lists are merged without duplicates |
| 6 | `vacuum-overdue` | `VACUUM (VERBOSE)` | Tables not vacuumed in N days (requires `--vacuum-older-than-days`) |
| 7 | `analyze-overdue` | `ANALYZE` | Tables not analyzed in M days (requires `--analyze-older-than-days`) |

Every mode is opt-in — none run unless selected. `--mode` is required (via the flag or the `mode` key in a TOML config file); pass the modes you want as a comma-separated list, e.g. `--mode never-vacuumed,never-analyzed,prevent-wraparound,prevent-bloat`. Modes run in sequence on a single connection. Partitioned parent tables (declarative partitioning) are automatically excluded from discovery — their partitions are maintained individually. A table matched by an earlier mode in the same run is not reprocessed by a later mode.

### Vacuum-Horizon Diagnostics

VACUUM can only reclaim dead tuples older than every transaction that might still need them — that boundary is the xmin horizon. If something pins the horizon back (a long-running transaction, an inactive replication slot, or an unresolved prepared transaction), VACUUM cannot reduce the dead-tuple count even on heavily bloated tables.

Before any phases run, pg-maintainer checks for horizon blockers and logs them:

```
[INFO] Vacuum horizon check: no long-running transactions, slots, or prepared transactions found.
[WARNING] Vacuum horizon may be pinned: backend PID 1822 (app_worker), idle in transaction 6h12m (oldest XID age: 2,547,821)
```

Per-table, when the estimated dead-tuple count does not decrease after a VACUUM, the log enriches the warning with the actual blocker:

```
[WARNING] VACUUM on "public"."huge_table": estimated dead tuples did not decrease (approx., based on pg_stat_user_tables.n_dead_tup before/after; …) — blocked by: replication slot 'logical_slot' (logical, active: f), XID age 2.5M
```

Use `--skip-xmin-horizon-check` to disable the check entirely, or `--xmin-horizon-warn-age` to tune the threshold above which horizon blockers are logged as a warning (default: 1M XIDs).

### Reading the dead-tuple numbers

The dead-tuple figure in the logs is **approximate**. It is the difference between two reads of `pg_stat_user_tables.n_dead_tup`, taken before and after the VACUUM. That column is a statistics estimate, not a count of tuples VACUUM physically removed, so the figure can be off because:

- `n_dead_tup` is itself an estimate, and statistics are updated asynchronously.
- Concurrent INSERT/UPDATE/DELETE during the VACUUM add new dead tuples, so the figure understates what was cleaned.
- Autovacuum or another session may clean the table between the two reads, so work is misattributed to this run.
- If the table had no dead tuples before, no figure is reported at all, which is not the same as "zero reduced".

The `maintainer_logbook.maintenance_logbook` columns `dead_tuples_before` and `dead_tuples_removed` keep their names (renaming would break existing queries) but hold these approximate values; the column comments say so.

### Tables with autovacuum disabled

A table with `autovacuum_enabled = false` is maintained only if something else remembers it. When `needs-vacuum`, `prevent-bloat` or `prevent-wraparound` is selected, pg-maintainer lists these tables before the phases run:

```
[INFO] Autovacuum is disabled on 7 table(s) (2 over the needs-vacuum threshold, 1 with XID age above 150M)
[WARN] Autovacuum disabled (table): "public"."events" size_bytes=... live=... dead=... xid_age=... last_vacuum=never
```

- The scope is `table`, `toast` (`toast.autovacuum_enabled`) or `both`. At most 20 tables are listed.
- `needs-vacuum` candidates among them are labelled in the log and dry-run output (`"autovacuum_disabled": true` in JSON logs).
- They use the same thresholds as other tables and are not vacuumed unconditionally. For a time-based sweep use `vacuum-overdue` and `analyze-overdue`.
- Disabling autovacuum on a table also disables autoanalyze. Anti-wraparound autovacuum still runs at `autovacuum_freeze_max_age`.
- `--skip-autovacuum-disabled-check` turns the report and the labels off.

### Per-table policy

Rows in `maintainer_logbook.table_policy` can skip or prioritise individual tables. The table is created when `--policy-mode` is `read` or `enforce`. Start with `read`, which only logs what would happen.

```sql
-- Leave a table alone during a backfill
INSERT INTO maintainer_logbook.table_policy (schema_name, table_name, skip, skip_until, reason)
VALUES ('billing', 'ledger_entries', true, now() + interval '3 days', 'backfill');

-- Handle outbox tables first
INSERT INTO maintainer_logbook.table_policy (schema_name, table_name, is_pattern, priority, reason)
VALUES ('public', 'outbox%', true, 10, 'hot queue tables');
```

- The most specific row wins: exact name, then a `LIKE` pattern, then `%`. Among equals, the newest.
- `skip_modes` (for example `'{needs-vacuum}'`) limits a skip to those modes. NULL means all.
- Rows past `skip_until` are ignored. A skip also lapses `--policy-max-skip-days` after `created_at`.
- Higher `priority` runs first within a phase. `--limit` is applied before policy.
- A skip is ignored for `prevent-wraparound` once the table's XID age reaches 90% of `autovacuum_freeze_max_age`.
- Tables in `--also-tables` run anyway, with a warning.
- Enforced skips are logged with status `policy_skip`; the logbook views do not count them.
- If the table cannot be read, a warning is logged and global settings apply.
- Tuning columns (below) are set around that table's statement and restored afterwards.

| Column | Without `--policy-allow-escalation`, a row may only |
|---|---|
| `bloat_threshold_pct` | raise it (`prevent-bloat` only) |
| `vacuum_cost_delay_ms` | raise it |
| `vacuum_cost_limit` | lower it |
| `lock_timeout_ms` | lower it |
| `vacuum_parallel` | lower it (never raised, even with escalation) |

Tables at the wraparound ceiling get no overrides.
- Anyone with write access to the table can influence maintenance, so grant it deliberately.

### Reading the logbook

Two views in `maintainer_logbook` summarise the history. They are created when pg-maintainer prepares the logbook.

| View | One row per | Columns |
|---|---|---|
| `v_table_health` | table with an attempt in the last 30 days | `attempts`, `ok`, `errors`, `cancelled`, `last_maintained_at`, `last_status`, `avg_ms_last3`, `avg_ms_before`, `avg_dead_before`, `no_effect` |
| `v_repeat_offenders` | table picked by `prevent-bloat` or `needs-vacuum` on 5 or more days of the last 14 | `days_flagged`, `times_selected`, `errors`, `no_effect`, `avg_dead_before`, `last_seen`, `pattern` |

```sql
SELECT schema_name, table_name, days_flagged, pattern
FROM maintainer_logbook.v_repeat_offenders
ORDER BY days_flagged DESC;
```

`pattern` is `recurring failure`, `vacuum not effective: check the xmin horizon`, or `recurring bloat: candidate for per-table autovacuum tuning`.

No grants are made automatically. For reporting roles:

```sql
GRANT USAGE ON SCHEMA maintainer_logbook TO reporting;
GRANT SELECT ON maintainer_logbook.v_table_health, maintainer_logbook.v_repeat_offenders TO reporting;
```

- Dead-tuple numbers are estimates, so `no_effect` is a hint.
- Only attempted tables are logged (not lock-timeout skips), so a table missing from the views is not necessarily healthy.
- Rows written before 3.1.0 have their insert time in `run_started_at`.
- The logbook has no retention and keeps growing.

### Connection loss

If the connection to the server dies mid-run (the backend is terminated, the server restarts or crashes, the network drops), pg-maintainer stops immediately instead of counting a failure for every remaining table. It logs one error naming the operation, table and position, flushes the log file, and exits with code 3:

```
[ERROR] Database connection lost during VACUUM on "public"."big" (table 2/5): connection closed. Remaining tables and phases were NOT processed. The advisory lock was released with the session; re-running is safe (candidates are re-discovered).
```

Detection covers SQLSTATE class 08 and `57P01`/`57P02`/`57P03`/`57P05`, closed or reset sockets, and a closed client checked before each table. A statement timeout or lock timeout is **not** a lost connection. TCP keepalives (30s idle, 10s interval, 3 retries) are enabled so a silently dropped peer is noticed too.

Not done: pg-maintainer does not reconnect or resume. Re-run it; candidates are discovered again.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Completed, no failures |
| 1 | One or more tables failed, or any other fatal error |
| 2 | Command-line usage error (clap) |
| 3 | Database connection lost; run aborted |
| 4 | Stopped at the deadline with work left (only with `--fail-on-deadline`) |
| 130 | Stopped by SIGINT/SIGTERM |

### Maintenance windows

```bash
pg-maintainer -d mydb -s public --mode needs-vacuum --max-runtime-minutes 90
pg-maintainer -d mydb -s public --mode needs-vacuum --stop-at 05:30
```

- Once the deadline passes, no new table is started. Lock-timeout retries and replica-lag waits end at the deadline.
- `--max-runtime-minutes` counts from launch. `--stop-at HH:MM` is the next occurrence in the host's local time. With both, the earlier one wins.
- The exit code is 0 unless `--fail-on-deadline` is set. Failed tables still exit 1.
- The summary reports tables left in discovered lists and phases that never started.
- With the default `--deadline-mode soft` the running statement is not interrupted, so a VACUUM on a very large table can overrun the window.
- `--deadline-mode hard` stops it at the deadline as `--shutdown-mode` does on a signal (cancel, then terminate after `--shutdown-grace-seconds`). The logbook records `cancelled` / `cancelled by deadline`, and the exit code is 0 or 4, not 130. It cannot be combined with `--shutdown-mode finish`.
- Phases run in a fixed order, so an early phase can use the whole window. Run `prevent-wraparound` as its own invocation without a deadline.
- In Kubernetes, `activeDeadlineSeconds` must be larger than the runtime budget plus the shutdown grace in hard mode, and leave room for the running statement in soft mode.

### Signals and shutdown

On SIGTERM or SIGINT the run stops before the next table. What happens to the statement that is already running is set by `--shutdown-mode`:

| Mode | Behavior |
|---|---|
| `cancel` (default) | `pg_cancel_backend` on the running VACUUM/ANALYZE; if the same statement is still running after `--shutdown-grace-seconds` (default 10, range 1-300), `pg_terminate_backend` |
| `terminate` | `pg_terminate_backend` immediately |
| `finish` | Legacy behavior: let the current statement complete, then stop |

```
[WARN] Shutdown requested (SIGTERM): cancelling running statement on backend PID 4121 via pg_cancel_backend; will pg_terminate_backend after 10s. Send the signal again to terminate immediately.
```

- **Send the signal twice** to skip the grace period and terminate at once.
- Only a running VACUUM or ANALYZE is acted on. If the session is idle (between tables, or waiting on replica lag) nothing is cancelled and the run just stops, so the logbook and the summary still complete.
- The cancel and terminate calls are issued over a short-lived second connection (5s connect timeout) using the same connection settings, so one extra connection slot is needed during shutdown. If it cannot be opened, a warning is logged and the run falls back to `finish`.
- The role needs no extra privileges: a role can cancel and terminate its own backends.
- An interrupted table is counted as skipped and recorded in the logbook with status `cancelled` (when the session survived). A cancelled VACUUM is safe to re-run; it loses only the work in progress.
- Remaining phases are skipped, and the exit code is 130, not 3, even though the session was cancelled or terminated.
- **Kubernetes:** set `terminationGracePeriodSeconds` larger than `--shutdown-grace-seconds`, otherwise the pod is SIGKILLed before the escalation.

## Installation

### From source

```bash
cargo build --release
# binary at: target/release/pg-maintainer
```

### Docker image

Build and run the container image (debian-slim based, ~113MB):

```bash
docker build -t pg-maintainer:latest .

# Run a maintenance task
docker run --rm \
  -e PG_HOST=db.internal -e PG_PORT=5432 -e PG_DATABASE=mydb \
  -e PG_USER=maintainer -e PG_PASSWORD=secret \
  pg-maintainer:latest --discover-all-schemas --mode never-vacuumed,never-analyzed

# Use a secret file for the password (recommended)
docker run --rm \
  -e PG_HOST=db.internal -e PG_PORT=5432 -e PG_DATABASE=mydb \
  -e PG_USER=maintainer -e PG_PASSWORD_FILE=/run/secrets/pg_password \
  -v pg_secret:/run/secrets/pg_password:ro \
  pg-maintainer:latest --discover-all-schemas \
  --mode never-vacuumed,never-analyzed,prevent-wraparound,prevent-bloat
```

For Kubernetes `CronJob` deployments, mount the password secret as a file:

```yaml
spec:
  containers:
  - name: pg-maintainer
    image: pg-maintainer:latest
    env:
    - name: PG_HOST
      value: postgres.default.svc.cluster.local
    - name: PG_PASSWORD_FILE
      value: /run/secrets/pg_password
    volumeMounts:
    - name: pg-secret
      mountPath: /run/secrets
      readOnly: true
    args:
    - --discover-all-schemas
    - --mode
    - never-vacuumed,never-analyzed,prevent-wraparound
  volumes:
  - name: pg-secret
    secret:
      secretName: pg-password
      items:
      - key: password
        path: pg_password
        mode: 0400
```

## Usage

```bash
# Maintain all schemas with the core four modes
pg-maintainer -d mydb --discover-all-schemas \
  --mode never-vacuumed,never-analyzed,prevent-wraparound,prevent-bloat

# Maintain specific schemas
pg-maintainer -d mydb -s public,analytics \
  --mode never-vacuumed,never-analyzed,prevent-wraparound,prevent-bloat

# Run only specific modes
pg-maintainer -d mydb -s public --mode never-vacuumed,prevent-bloat

# Time-based maintenance
pg-maintainer -d mydb -s public --mode vacuum-overdue,analyze-overdue \
  --vacuum-older-than-days 30 --analyze-older-than-days 7

# Preview actions before running
pg-maintainer -d mydb -s public --mode prevent-bloat --dry-run

# Run gently on busy servers
pg-maintainer -d mydb -s public --mode prevent-bloat --gentle

# Retry a table up to 3 times (100ms, 200ms, 400ms) if it can't get its lock
# within lock_timeout, instead of skipping it on the first miss
pg-maintainer -d mydb -s public --mode prevent-bloat --lock-timeout-retries 3 --lock-timeout-retry-delay-ms 100

# Wait up to 250ms for a table's lock (instead of the default 10ms), and retry twice
# on a miss. VACUUM/ANALYZE take SHARE UPDATE EXCLUSIVE: a longer timeout lets the tool
# queue behind conflicting locks, and later conflicting requests (e.g. DDL) queue
# behind that waiting request, so raise it gradually.
pg-maintainer -d mydb -s public --mode prevent-bloat --lock-timeout-ms 250 --lock-timeout-retries 2

# Rotate the log file daily (maintainer.log -> maintainer-2026-09-13.log);
# old dated files are never deleted automatically — pair with logrotate or a cleanup cron
pg-maintainer -d mydb -s public --mode prevent-bloat --log-rotation daily

# Use a connection string and config file (config.toml can set `mode` instead of passing --mode)
pg-maintainer --dsn "postgres://user@host:5432/mydb" -C config.toml
```

### Parallel VACUUM

By default PostgreSQL decides how many parallel workers a VACUUM uses, up to the session's `max_parallel_maintenance_workers` (which pg-maintainer sets to the server's `max_parallel_workers`). `--vacuum-parallel N` adds an explicit `PARALLEL N` to every VACUUM the tool issues and caps `max_parallel_maintenance_workers` at `min(N, max_parallel_workers)`:

```bash
pg-maintainer -d mydb -s public --mode needs-vacuum --vacuum-parallel 4
```

What `PARALLEL` does and does not do:

- It parallelizes only the index vacuum and index cleanup phases. The heap scan is not parallelized.
- An index is processed by one process and the leader takes one itself, so helper workers are bounded by (eligible indexes − 1). A table with 3 eligible indexes uses at most 2 helpers regardless of `PARALLEL 8`.
- Only indexes at least `min_parallel_index_scan_size` and whose access method supports parallel vacuum are eligible.
- Workers come out of the `max_parallel_workers` / `max_worker_processes` pool that query parallelism also uses; on a busy primary this is the real cost, which is why the clause is opt-in.
- `PARALLEL 0` disables parallel vacuum.
- It has no effect when `INDEX_CLEANUP FALSE`, which `prevent-wraparound` uses by default; combine with `--vacuum-index-cleanup true` if you want it there.
- Expect a benefit on large tables with many indexes, not on heap-dominated tables with 0 or 1 indexes.

Cost-based throttling (`--gentle`, `--vacuum-cost-delay-ms`) shares one budget across all workers, so extra workers do not speed up a throttled run.

### Replica-lag gating

`--max-replica-lag-seconds` holds maintenance while a streaming standby is behind:

```bash
pg-maintainer -d mydb -s public --mode needs-vacuum --max-replica-lag-seconds 30
```

- Lag is each standby's replay lag from `pg_stat_replication`, checked before each table.
- While the lag is above the threshold the table waits, for at most `--max-replica-lag-wait-seconds` (default 300). Then it is skipped. `0` skips immediately.
- The role needs `pg_read_all_stats` (granted by `pg_monitor`). Without it, a warning is logged and gating is disabled for the run.
- With no streaming replicas, gating is disabled for the run.
- `--dry-run` reports that it would wait, without waiting.

### Explicit tables (`--also-tables`)

`--also-tables` runs `VACUUM (VERBOSE, ANALYZE)` on the listed tables after the selected modes:

```bash
pg-maintainer -d mydb -s public --mode needs-vacuum --also-tables public.orders,public.customers
```

- Names must be schema-qualified. No discovery thresholds apply.
- `--mode` is still required.
- A table already handled by an earlier phase is skipped.
- Active-vacuum handling, replica-lag gating, lock timeout and `--dry-run` apply as in the modes.

## CLI reference

Every option except `--config` has a TOML key of the same name.

| Option | Purpose | Default | TOML key |
|---|---|---|---|
| `--dsn` | Connection string (URI or libpq keywords) | `PG_DSN` | `dsn` |
| `--host` | Server host (`-H`) | `PG_HOST`, else `localhost` | `host` |
| `--port` | Server port (`-p`) | `PG_PORT`, else `5432` | `port` |
| `--database` | Database name (`-d`) | `PG_DATABASE`, else `postgres` | `database` |
| `--username` | Role name (`-U`) | `PG_USER`, else `postgres` | `username` |
| `--password` | Password (`-P`); visible in process lists | see [Environment Variables](#environment-variables) | `password` |
| `--schema` | Comma-separated schemas (`-s`) | none | `schema` |
| `--discover-all-schemas` | Maintain every user schema | `false` | `discover-all-schemas` |
| `--table` | Limit maintenance to one table name (`-t`) | none | `table` |
| `--dry-run` | Show actions without executing them (`-f`) | `false` | `dry-run` |
| `--mode` | Modes to run, comma-separated | required | `mode` |
| `--force` | Terminate a conflicting manual VACUUM | `false` | `force` |
| `--skip-active-vacuum` | Never terminate a conflicting VACUUM; skip the table | `false` | `skip-active-vacuum` |
| `--limit` | Top N candidate tables per mode | no limit | `limit` |
| `--order-by` | Candidate order: `size`, `last-maintained` | severity-based | `order-by` |
| `--vacuum-older-than-days` | Age for `vacuum-overdue` | none (required by the mode) | `vacuum-older-than-days` |
| `--analyze-older-than-days` | Age for `analyze-overdue` | none (required by the mode) | `analyze-older-than-days` |
| `--bloat-threshold-pct` | Dead-tuple percentage for `prevent-bloat` | `80` | `bloat-threshold-pct` |
| `--vacuum-threshold` | Dead-tuple floor for `needs-vacuum` | server setting | `vacuum-threshold` |
| `--vacuum-scale-factor` | Scale factor for `needs-vacuum` | server setting | `vacuum-scale-factor` |
| `--min-table-size-gb` | Exclude smaller tables | no floor | `min-table-size-gb` |
| `--max-table-size-gb` | Exclude larger tables | no ceiling | `max-table-size-gb` |
| `--wraparound-min-age` | XID age for `prevent-wraparound` | `200000000` | `wraparound-min-age` |
| `--wraparound-pct` | Same threshold as % of `autovacuum_freeze_max_age`; overrides the age | none | `wraparound-pct` |
| `--maintenance-work-mem-gb` | Session `maintenance_work_mem` (`-w`), max 32 | `1` | `maintenance-work-mem-gb` |
| `--vacuum-cost-delay-ms` | Session `vacuum_cost_delay`, 0-100 | server setting | `vacuum-cost-delay-ms` |
| `--vacuum-cost-limit` | Session `vacuum_cost_limit`, 1-10000 | server setting | `vacuum-cost-limit` |
| `--gentle` | Throttle preset: delay 10ms, limit 200 | `false` | `gentle` |
| `--lock-timeout-ms` | Session `lock_timeout`, 1-60000 | `10` | `lock-timeout-ms` |
| `--lock-timeout-retries` | Retries after a lock timeout | `0` | `lock-timeout-retries` |
| `--lock-timeout-retry-delay-ms` | First retry delay; doubles each time | `50` | `lock-timeout-retry-delay-ms` |
| `--shutdown-mode` | `finish`, `cancel` or `terminate` on a signal | `cancel` | `shutdown-mode` |
| `--shutdown-grace-seconds` | Wait between cancel and terminate, 1-300 | `10` | `shutdown-grace-seconds` |
| `--max-runtime-minutes` | Start no new table after this many minutes, 1-1440 | no limit | `max-runtime-minutes` |
| `--stop-at` | Start no new table after `HH:MM` or an RFC 3339 time | no limit | `stop-at` |
| `--deadline-mode` | `soft` finishes the running statement, `hard` stops it | `soft` | `deadline-mode` |
| `--fail-on-deadline` | Exit 4 if the deadline left work undone | `false` | `fail-on-deadline` |
| `--max-replica-lag-seconds` | Replay lag above which tables are held | no gating | `max-replica-lag-seconds` |
| `--max-replica-lag-wait-seconds` | Per-table wait budget; 0 skips at once | `300` | `max-replica-lag-wait-seconds` |
| `--skip-xmin-horizon-check` | Disable the vacuum-horizon check | `false` | `skip-xmin-horizon-check` |
| `--xmin-horizon-warn-age` | XID age at which horizon blockers warn | `1000000` | `xmin-horizon-warn-age` |
| `--skip-autovacuum-disabled-check` | Disable the autovacuum-disabled report | `false` | `skip-autovacuum-disabled-check` |
| `--policy-mode` | Per-table policy: `off`, `read`, `enforce` | `off` | `policy-mode` |
| `--policy-max-skip-days` | Longest a policy row can skip a table | `14` | `policy-max-skip-days` |
| `--policy-allow-escalation` | Let policy rows be more aggressive than the run | `false` | `policy-allow-escalation` |
| `--also-tables` | `schema.table` list to `VACUUM (ANALYZE)` | none | `also-tables` |
| `--sslmode` | `disable`, `require`, `verify-ca`, `verify-full` | `disable` | `sslmode` |
| `--ssl-ca-cert` | CA certificate (PEM) | none | `ssl-ca-cert` |
| `--ssl-client-cert` | Client certificate (PEM); needs the key | none | `ssl-client-cert` |
| `--ssl-client-key` | Client private key (PEM); needs the certificate | none | `ssl-client-key` |
| `--log-file` | Log file path (`-l`) | `maintainer.log` | `log-file` |
| `--log-format` | `text` or `json` | `text` | `log-format` |
| `--log-rotation` | `none` or `daily` | `none` | `log-rotation` |
| `--silence-mode` | No terminal output; the log file is still written | `false` | `silence-mode` |
| `--statement-timeout-seconds` | Timeout per VACUUM/ANALYZE; 0 is unbounded | `0` | `statement-timeout-seconds` |
| `--connect-timeout-seconds` | TCP connect timeout | `10` | `connect-timeout-seconds` |
| `--vacuum-truncate` | `true`/`false`: truncate empty trailing pages | `true` | `vacuum-truncate` |
| `--vacuum-disable-page-skipping` | Add `DISABLE_PAGE_SKIPPING` | `false` | `vacuum-disable-page-skipping` |
| `--vacuum-skip-locked` | Add `SKIP_LOCKED` | `false` | `vacuum-skip-locked` |
| `--vacuum-index-cleanup` | `true`/`false`: force `INDEX_CLEANUP` | PostgreSQL decides | `vacuum-index-cleanup` |
| `--vacuum-parallel` | Add `PARALLEL N`, 0-1024 | omitted | `vacuum-parallel` |
| `--config` | TOML config file (`-C`) | none | — |
| `--help` | Print help (`-h`) | — | — |
| `--version` | Print version (`-V`) | — | — |

## Environment Variables

```bash
export PG_DSN="postgres://maintainer@db.internal:5432/mydb"  # or the individual vars below
export PG_HOST=localhost
export PG_PORT=5432
export PG_DATABASE=mydb
export PG_USER=postgres
export PG_PASSWORD=mypassword

# Or read the password from a file (Docker/Kubernetes secrets)
export PG_PASSWORD_FILE=/run/secrets/pg_password

# Or via .pgpass (must be mode 0600)
export PGPASSFILE=/path/to/.pgpass
```

Password resolution order: `--password` (CLI, emits an insecurity warning) → a password inside `--dsn`/`PG_DSN` (same warning) → `PG_PASSWORD` → `PG_PASSWORD_FILE` → `.pgpass`/`$PGPASSFILE` → none.

Overall configuration precedence: CLI arguments → TOML config file (`-C`) → connection string (`--dsn`) → environment variables → defaults.

A connection string sits below individually-named settings, so an explicit `--database` always beats the `dbname` bundled in a DSN.

## Config File

Copy `config.example.toml` and adjust:

```toml
host     = "localhost"
database = "mydb"
username = "postgres"
password = "${PG_PASSWORD}"   # env-var interpolation supported

discover-all-schemas = true
dry-run = false
mode = ["never-vacuumed", "never-analyzed", "prevent-wraparound", "prevent-bloat"]   # required — every mode is opt-in
maintenance-work-mem-gb = 2
```

See `config.example.toml` in the repository for the complete reference, including bloat, size-filter, and wraparound settings.

## License

MIT — see [LICENSE](LICENSE).
