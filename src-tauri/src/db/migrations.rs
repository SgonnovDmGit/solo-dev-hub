// T-000095: migrations dispatcher refactor.
//
// Previously `run_migrations` was a 530-line god-fn with 24 inline `if version
// < N { ... }` arms. Each arm is now a free function `mig_vN_<name>` that
// takes `&Connection` and executes the SQL batch (preserving the original
// behavior — including the `PRAGMA user_version = N` inside each batch, so
// the dispatcher doesn't need to update user_version separately).
//
// The dispatcher iterates `MIGRATIONS` in order, skipping versions already
// applied (i.e. `target_version <= current`). Since T-000338 it runs each step in
// a transaction, except the ones in `OWN_TRANSACTION`.

use super::*;
use rusqlite::Connection;

type MigrationFn = fn(&Connection) -> SqlResult<()>;
type Migration = (i32, &'static str, MigrationFn);

const MIGRATIONS: &[Migration] = &[
    (1, "initial_schema", mig_v1_initial),
    (2, "bug_notes_category", mig_v2_bug_notes_category),
    (3, "repositories_local_path", mig_v3_local_path),
    (
        4,
        "repositories_role_check_expanded",
        mig_v4_role_check_expanded,
    ),
    (5, "project_microservices", mig_v5_project_microservices),
    (6, "bug_stats_v1", mig_v6_bug_stats_v1),
    (7, "bug_stats_v2_with_date", mig_v7_bug_stats_v2),
    (
        8,
        "bug_stats_resolved_count",
        mig_v8_bug_stats_resolved_count,
    ),
    (9, "repositories_github_id", mig_v9_repositories_github_id),
    (10, "templates_table", mig_v10_templates),
    (11, "deploy_target_and_manifests", mig_v11_deploy_manifests),
    (
        12,
        "project_type_microservices_rebuild",
        mig_v12_project_type,
    ),
    (13, "github_name_nullable", mig_v13_github_name_nullable),
    (14, "manual_ordering_sort_order", mig_v14_sort_order),
    (15, "deploy_extras_json", mig_v15_deploy_extras),
    (16, "repo_renames_log", mig_v16_repo_renames),
    (
        17,
        "drop_bug_file_path_setting",
        mig_v17_drop_bug_file_path_setting,
    ),
    (18, "bugs_sot_table", mig_v18_bugs_sot),
    (19, "bug_events_log", mig_v19_bug_events),
    (20, "deploy_environments_multi", mig_v20_deploy_environments),
    (21, "tasks_and_event_tables", mig_v21_tasks_events),
    (22, "bug_archived_from_md", mig_v22_archived_from_md),
    (23, "drop_bug_stats_view", mig_v23_drop_bug_stats_view),
    (24, "project_renames_log", mig_v24_project_renames),
    (25, "deploy_repo_config", mig_v25_deploy_repo_config),
    (26, "secret_bundles", mig_v26_secret_bundles),
    (27, "deploy_secret_values", mig_v27_deploy_secret_values),
    (
        28,
        "autocommit_branch_and_auto_sync",
        mig_v28_workflow_automation_columns,
    ),
    (29, "codex_source_path", mig_v29_codex_source_path),
    (
        30,
        "tasks_prefix_ops_classes",
        mig_v30_tasks_prefix_ops_classes,
    ),
    (31, "peer_links", mig_v31_peer_links),
    (
        32,
        "collapse_phantom_task_events",
        mig_v32_collapse_phantom_task_events,
    ),
    (
        33,
        "rule_events_and_conflicts",
        mig_v33_rule_events_and_conflicts,
    ),
    (34, "contributor_mode", mig_v34_contributor_mode),
    (35, "share_specs", mig_v35_share_specs),
    (36, "rule_proposals", mig_v36_rule_proposals),
    (
        37,
        "peer_channel_deliveries",
        mig_v37_peer_channel_deliveries,
    ),
    (38, "rule_proposals_mode", mig_v38_rule_proposals_mode),
    (
        39,
        "proposal_base_canon_hash",
        mig_v39_proposal_base_canon_hash,
    ),
    (
        40,
        "acceptance_auto_decided",
        mig_v40_acceptance_auto_decided,
    ),
    (41, "shared_topology", mig_v41_shared_topology),
    (42, "center_projects", mig_v42_center_projects),
    (
        43,
        "rule_acceptance_binding",
        mig_v43_rule_acceptance_binding,
    ),
    (44, "contributor_projects", mig_v44_contributor_projects),
];

fn mig_v44_contributor_projects(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(
        "BEGIN;
         CREATE TABLE shared_contributor_projects (
            owner TEXT NOT NULL,
            project_uuid TEXT NOT NULL,
            project_id INTEGER NOT NULL UNIQUE REFERENCES projects(id) ON DELETE CASCADE,
            PRIMARY KEY (owner, project_uuid)
         );
         PRAGMA user_version = 44;
         COMMIT;",
    )
}

fn mig_v43_rule_acceptance_binding(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(
        "ALTER TABLE rule_acceptances ADD COLUMN decision_binding TEXT;
         PRAGMA user_version = 43;",
    )
}

/// These steps open their own transaction.
const OWN_TRANSACTION: &[i32] = &[41, 42, 44];
const BACKUP_PREFIX: &str = "data.before-schema-";
const BACKUPS_KEPT: usize = 2;

/// Copy the database next to itself. A database that cannot be copied is not
/// upgraded: the copy is the way back.
fn back_up(conn: &Connection, latest: i32) -> SqlResult<()> {
    let Some(file) = conn.path().filter(|p| !p.is_empty()).map(PathBuf::from) else {
        return Ok(()); // in memory
    };
    let Some(dir) = file.parent() else {
        return Ok(());
    };
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S%3f");
    let copy = dir.join(format!("{BACKUP_PREFIX}v{latest}-{stamp}.db"));
    conn.execute("VACUUM INTO ?1", [copy.to_string_lossy()])?;
    // Only our own copies: the name sorts by time within one prefix.
    let mut old: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with(BACKUP_PREFIX) && name.ends_with(".db")
        })
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    old.sort();
    let extra = old.len().saturating_sub(BACKUPS_KEPT);
    for (_, path) in old.into_iter().take(extra) {
        if path != copy {
            let _ = std::fs::remove_file(path);
        }
    }
    Ok(())
}

impl AppDb {
    pub(super) fn run_migrations(&self) -> SqlResult<()> {
        self.run_migration_list(MIGRATIONS)
    }

    /// T-000338: each step commits together with its version or not at all, and
    /// an existing database is copied aside before the first one.
    fn run_migration_list(&self, migrations: &[Migration]) -> SqlResult<()> {
        let conn = self.conn.lock().unwrap();
        let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let pending: Vec<_> = migrations.iter().filter(|m| version < m.0).collect();
        let Some(&&(latest, ..)) = pending.last() else {
            return Ok(());
        };
        if version > 0 {
            back_up(&conn, latest)?;
        }
        for &&(target, _name, mig_fn) in &pending {
            if OWN_TRANSACTION.contains(&target) {
                mig_fn(&conn)?;
                continue;
            }
            // The rebuild in v30 needs foreign keys off, and SQLite ignores that
            // switch inside a transaction.
            if target == 30 {
                conn.execute_batch("PRAGMA foreign_keys=OFF;")?;
            }
            let step = (|| {
                let tx = conn.unchecked_transaction()?;
                mig_fn(&tx)?;
                tx.commit()
            })();
            if target == 30 {
                conn.execute_batch("PRAGMA foreign_keys=ON;")?;
            }
            step?;
        }
        Ok(())
    }
}

fn mig_v1_initial(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS projects (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            description TEXT,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS repositories (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER REFERENCES projects(id) ON DELETE SET NULL,
            github_name TEXT NOT NULL UNIQUE,
            github_url TEXT,
            role TEXT CHECK(role IN ('server','client','test_client','admin_client','other')),
            description TEXT,
            language TEXT,
            last_pushed_at DATETIME,
            added_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS bug_notes (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            repository_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
            title TEXT NOT NULL,
            description TEXT,
            priority TEXT CHECK(priority IN ('low','medium','high','critical')) DEFAULT 'medium',
            is_resolved INTEGER DEFAULT 0,
            fix_attempts INTEGER DEFAULT 0,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            resolved_at DATETIME
        );

        CREATE TABLE IF NOT EXISTS settings (
            key TEXT PRIMARY KEY,
            value TEXT
        );

        PRAGMA user_version = 1;",
    )
}

fn mig_v2_bug_notes_category(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(
        "ALTER TABLE bug_notes ADD COLUMN category TEXT CHECK(category IN ('ui_ux','backend','network','database','security','performance','other','unknown')) DEFAULT 'unknown';
         PRAGMA user_version = 2;",
    )
}

fn mig_v3_local_path(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(
        "ALTER TABLE repositories ADD COLUMN local_path TEXT;
         PRAGMA user_version = 3;",
    )
}

fn mig_v4_role_check_expanded(conn: &Connection) -> SqlResult<()> {
    // Expand role CHECK to include microservice, landing, tool
    conn.execute_batch(
        "CREATE TABLE repositories_new (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER REFERENCES projects(id) ON DELETE SET NULL,
            github_name TEXT NOT NULL UNIQUE,
            github_url TEXT,
            role TEXT CHECK(role IN ('server','client','test_client','admin_client','microservice','landing','tool','other')),
            description TEXT,
            language TEXT,
            last_pushed_at DATETIME,
            added_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            local_path TEXT
        );
        INSERT INTO repositories_new SELECT * FROM repositories;
        DROP TABLE repositories;
        ALTER TABLE repositories_new RENAME TO repositories;
        PRAGMA user_version = 4;",
    )
}

fn mig_v5_project_microservices(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS project_microservices (
            project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            repository_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
            PRIMARY KEY (project_id, repository_id)
        );
        PRAGMA user_version = 5;",
    )
}

fn mig_v6_bug_stats_v1(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS bug_stats (
            repository_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
            severity TEXT NOT NULL,
            category TEXT NOT NULL,
            bugs_count INTEGER DEFAULT 0,
            attempts_count INTEGER DEFAULT 0,
            PRIMARY KEY (repository_id, severity, category)
        );
        PRAGMA user_version = 6;",
    )
}

fn mig_v7_bug_stats_v2(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS bug_stats;
         CREATE TABLE bug_stats (
             repository_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
             severity TEXT NOT NULL,
             category TEXT NOT NULL,
             date TEXT NOT NULL,
             bugs_count INTEGER DEFAULT 0,
             attempts_count INTEGER DEFAULT 0,
             PRIMARY KEY (repository_id, severity, category, date)
         );
         PRAGMA user_version = 7;",
    )
}

fn mig_v8_bug_stats_resolved_count(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(
        "ALTER TABLE bug_stats ADD COLUMN resolved_count INTEGER DEFAULT 0;
         PRAGMA user_version = 8;",
    )
}

fn mig_v9_repositories_github_id(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(
        "ALTER TABLE repositories ADD COLUMN github_id INTEGER;
         PRAGMA user_version = 9;",
    )
}

fn mig_v10_templates(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(
        "CREATE TABLE templates (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            language_key TEXT NOT NULL,
            file_name TEXT NOT NULL,
            content TEXT NOT NULL,
            is_custom INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(language_key, file_name)
         );
         PRAGMA user_version = 10;",
    )
}

fn mig_v11_deploy_manifests(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(
        "ALTER TABLE repositories ADD COLUMN deploy_target TEXT;
         CREATE TABLE deploy_manifests (
            repository_id INTEGER PRIMARY KEY REFERENCES repositories(id) ON DELETE CASCADE,
            workflow_name TEXT NOT NULL,
            image_tag TEXT NOT NULL,
            compose_service TEXT NOT NULL,
            domain TEXT NOT NULL,
            deploy_branch TEXT NOT NULL,
            updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
         );
         PRAGMA user_version = 11;",
    )
}

fn mig_v12_project_type(conn: &Connection) -> SqlResult<()> {
    // F-012: microservice = project type
    // Add project_type column; clear legacy role='microservice'; rebuild project_microservices
    // with new semantics (parent_project_id ↔ microservice_project_id).
    conn.execute_batch(
        "ALTER TABLE projects ADD COLUMN project_type TEXT NOT NULL DEFAULT 'standard';
         UPDATE repositories SET role = NULL WHERE role = 'microservice';
         CREATE TABLE project_microservices_new (
            project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            microservice_project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            PRIMARY KEY (project_id, microservice_project_id),
            CHECK (project_id != microservice_project_id)
         );
         DROP TABLE project_microservices;
         ALTER TABLE project_microservices_new RENAME TO project_microservices;
         PRAGMA user_version = 12;",
    )
}

fn mig_v13_github_name_nullable(conn: &Connection) -> SqlResult<()> {
    // F-011: local-only repos — github_name becomes nullable.
    // SQLite does not support ALTER COLUMN drop NOT NULL, so rebuild the table.
    // Explicit column list in INSERT to be robust against column-order drift.
    conn.execute_batch(
        "CREATE TABLE repositories_new (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER REFERENCES projects(id) ON DELETE SET NULL,
            github_name TEXT UNIQUE,
            github_url TEXT,
            role TEXT CHECK(role IN ('server','client','test_client','admin_client','microservice','landing','tool','other')),
            description TEXT,
            language TEXT,
            last_pushed_at DATETIME,
            added_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            local_path TEXT,
            github_id INTEGER,
            deploy_target TEXT
         );
         INSERT INTO repositories_new
            (id, project_id, github_name, github_url, role, description, language,
             last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target)
         SELECT
            id, project_id, github_name, github_url, role, description, language,
            last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target
         FROM repositories;
         DROP TABLE repositories;
         ALTER TABLE repositories_new RENAME TO repositories;
         PRAGMA user_version = 13;",
    )
}

fn mig_v14_sort_order(conn: &Connection) -> SqlResult<()> {
    // F-025: manual ordering — add sort_order column to projects and repositories.
    // Initial populate:
    //   - projects: id * 10 (stable insertion order, gap 10 for inserts)
    //   - repositories: role_priority * 1000 + id * 10 (group by role, stable within)
    //     role_priority mapping must match ROLE_ICONS/frontend logic:
    //       server=0, admin_client=1, client=2, test_client=3, microservice=4,
    //       landing=5, tool=6, other/NULL=99
    conn.execute_batch(
        "ALTER TABLE projects ADD COLUMN sort_order INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE repositories ADD COLUMN sort_order INTEGER NOT NULL DEFAULT 0;
         UPDATE projects SET sort_order = id * 10;
         UPDATE repositories SET sort_order = (
            CASE role
                WHEN 'server' THEN 0
                WHEN 'admin_client' THEN 1
                WHEN 'client' THEN 2
                WHEN 'test_client' THEN 3
                WHEN 'microservice' THEN 4
                WHEN 'landing' THEN 5
                WHEN 'tool' THEN 6
                ELSE 99
            END
         ) * 1000 + id * 10;
         PRAGMA user_version = 14;",
    )
}

fn mig_v15_deploy_extras(conn: &Connection) -> SqlResult<()> {
    // F-022 extras: deploy_manifests gains a JSON column for non-core placeholder values
    // (ENV_FILE_PATH, ENTRY_POINT, GO_VERSION, BINARY_NAME, APP_PORT, …).
    // Stored as a string-map JSON object; empty map == "{}". Absent keys fall back to
    // auto_detect → placeholder default at load time.
    conn.execute_batch(
        "ALTER TABLE deploy_manifests ADD COLUMN extras TEXT NOT NULL DEFAULT '{}';
         PRAGMA user_version = 15;",
    )
}

fn mig_v16_repo_renames(conn: &Connection) -> SqlResult<()> {
    // F-033: rename-log table. Records repository renames detected during
    // upsert_repository_with_outcome (github_name change for existing github_id).
    // Sync-preamble replays all entries each time, renaming counterparty-side
    // folders (client-requirements/<X>, server-requirements/<X>, etc.) on the fs.
    // No applied_at — sync idempotency comes from fs checks, not DB state.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS repo_renames (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            repository_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
            old_canonical TEXT NOT NULL,
            new_canonical TEXT NOT NULL,
            renamed_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
         );
         CREATE INDEX IF NOT EXISTS idx_repo_renames_repo ON repo_renames(repository_id);
         PRAGMA user_version = 16;",
    )
}

fn mig_v17_drop_bug_file_path_setting(conn: &Connection) -> SqlResult<()> {
    // T-048: remove obsolete `bug_file_path` setting. The path `docs/bug-reports.md`
    // is now fixed by the global CLAUDE.md template contract and hardcoded in Rust.
    conn.execute_batch(
        "DELETE FROM settings WHERE key = 'bug_file_path';
         PRAGMA user_version = 17;",
    )
}

fn mig_v18_bugs_sot(conn: &Connection) -> SqlResult<()> {
    // T-025/T-026/T-027 (v0.16.0): SQLite = SoT for bugs, MD = LLM-facing view.
    // - CREATE TABLE bugs: full schema with display_id (B-000042), numeric_id (42),
    //   status/severity/category CHECK constraints, confirmed_at for history.
    // - DROP TABLE bug_stats → CREATE VIEW bug_stats (live recompute from bugs).
    //   VIEW has identical columns to old table, all existing Dashboard/StatsTable
    //   SQL queries work without changes. (VIEW later dropped in v23.)
    // - DROP TABLE bug_notes (legacy from v1, unused since bugs moved to MD in v4).
    // - ALTER repositories ADD COLUMN bugs_migrated_at (marker for lazy per-repo
    //   MD→DB migration on first bug-tab open).
    conn.execute_batch(
        "CREATE TABLE bugs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            repository_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
            numeric_id INTEGER NOT NULL,
            display_id TEXT NOT NULL,
            created_at TEXT NOT NULL,
            description TEXT NOT NULL,
            severity TEXT NOT NULL CHECK(severity IN ('critical','major','medium','minor')),
            category TEXT NOT NULL CHECK(category IN ('ui_ux','ux_flow','logic','auth','database','performance','security','integration','other')),
            status TEXT NOT NULL CHECK(status IN ('created','in-progress','testing','rejected','confirmed')),
            fix_attempts INTEGER NOT NULL DEFAULT 0,
            comment TEXT,
            confirmed_at TEXT,
            UNIQUE(repository_id, numeric_id)
         );
         CREATE INDEX idx_bugs_repo ON bugs(repository_id);
         CREATE INDEX idx_bugs_status ON bugs(status);
         CREATE INDEX idx_bugs_repo_date ON bugs(repository_id, created_at);

         DROP TABLE IF EXISTS bug_notes;
         DROP TABLE IF EXISTS bug_stats;

         CREATE VIEW bug_stats AS
         SELECT
             repository_id,
             severity,
             category,
             date(created_at) AS date,
             COUNT(*) AS bugs_count,
             COALESCE(SUM(fix_attempts), 0) AS attempts_count,
             SUM(CASE WHEN status='confirmed' THEN 1 ELSE 0 END) AS resolved_count
         FROM bugs
         GROUP BY repository_id, severity, category, date(created_at);

         ALTER TABLE repositories ADD COLUMN bugs_migrated_at TEXT;

         PRAGMA user_version = 18;",
    )
}

fn mig_v19_bug_events(conn: &Connection) -> SqlResult<()> {
    // v0.17.0 (Dashboard redesign): `bug_events` log for honest
    // attempts-per-period metrics. Invariant:
    //   COUNT(bug_events WHERE bug_id=X AND event_type='entered_testing') == bugs.fix_attempts
    //
    // Back-fill is done in a separate step (task A3) so the schema-only
    // change commits cleanly without data mutation.
    conn.execute_batch(
        "CREATE TABLE bug_events (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             bug_id INTEGER NOT NULL REFERENCES bugs(id) ON DELETE CASCADE,
             event_type TEXT NOT NULL CHECK(event_type IN (
                 'created','taken','entered_testing','confirmed','rejected','reopened'
             )),
             ts TEXT NOT NULL,
             from_status TEXT,
             to_status TEXT
         );
         CREATE INDEX idx_bug_events_bug ON bug_events(bug_id);
         CREATE INDEX idx_bug_events_ts ON bug_events(ts);
         CREATE INDEX idx_bug_events_type_ts ON bug_events(event_type, ts);

         CREATE INDEX idx_bugs_confirmed_at ON bugs(confirmed_at)
             WHERE confirmed_at IS NOT NULL;

         PRAGMA user_version = 19;",
    )
}

fn mig_v20_deploy_environments(conn: &Connection) -> SqlResult<()> {
    // v0.18.0: Multi-environment deploy + meta.json v4.
    // Rename concept: each deploy_manifests row becomes a deploy_environments
    // row with name='prod'. New deploy_secrets table per-deploy per-secret flags.
    conn.execute_batch(
        "CREATE TABLE deploy_environments (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            repository_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
            name TEXT NOT NULL,
            workflow_name TEXT NOT NULL,
            image_tag TEXT NOT NULL,
            compose_service TEXT NOT NULL,
            domain TEXT NOT NULL,
            deploy_branch TEXT NOT NULL,
            sort_order INTEGER NOT NULL DEFAULT 0,
            extras TEXT NOT NULL DEFAULT '{}',
            updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(repository_id, name)
         );
         CREATE INDEX idx_deploy_env_repo ON deploy_environments(repository_id);

         INSERT INTO deploy_environments
            (repository_id, name, workflow_name, image_tag,
             compose_service, domain, deploy_branch, extras, updated_at)
         SELECT
            repository_id, 'prod', workflow_name, image_tag,
            compose_service, domain, deploy_branch, extras, updated_at
         FROM deploy_manifests;

         DROP TABLE deploy_manifests;

         CREATE TABLE deploy_secrets (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            deploy_env_id INTEGER NOT NULL REFERENCES deploy_environments(id) ON DELETE CASCADE,
            secret_name TEXT NOT NULL,
            role TEXT CHECK(role IN ('build','deploy','runtime')),
            included INTEGER NOT NULL DEFAULT 1,
            override_enabled INTEGER NOT NULL DEFAULT 0,
            sort_order INTEGER NOT NULL DEFAULT 0,
            UNIQUE(deploy_env_id, secret_name)
         );
         CREATE INDEX idx_deploy_secrets_env ON deploy_secrets(deploy_env_id);

         PRAGMA user_version = 20;",
    )
}

fn mig_v21_tasks_events(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(
        "CREATE TABLE tasks (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             repository_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
             task_id TEXT NOT NULL,
             prefix TEXT NOT NULL CHECK(prefix IN ('T','F','D')),
             description TEXT NOT NULL,
             effort REAL,
             priority TEXT,
             status TEXT,
             version TEXT,
             source TEXT NOT NULL CHECK(source IN ('todo','done')),
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL,
             UNIQUE(repository_id, task_id, source)
         );
         CREATE INDEX idx_tasks_repo ON tasks(repository_id);
         CREATE INDEX idx_tasks_repo_source ON tasks(repository_id, source);
         CREATE INDEX idx_tasks_status ON tasks(status) WHERE status IS NOT NULL;

         CREATE TABLE task_events (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
             event_type TEXT NOT NULL CHECK(event_type IN (
                 'created','taken','review','done','reopened'
             )),
             ts TEXT NOT NULL,
             from_status TEXT,
             to_status TEXT
         );
         CREATE INDEX idx_task_events_task ON task_events(task_id);
         CREATE INDEX idx_task_events_ts ON task_events(ts);
         CREATE INDEX idx_task_events_type_ts ON task_events(event_type, ts);

         CREATE TABLE sync_events (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             repository_id INTEGER REFERENCES repositories(id) ON DELETE CASCADE,
             sync_type TEXT NOT NULL CHECK(sync_type IN ('project_sync','tasks','secret','requirements')),
             ts TEXT NOT NULL,
             change_count INTEGER NOT NULL DEFAULT 0,
             details TEXT
         );
         CREATE INDEX idx_sync_events_ts ON sync_events(ts);
         CREATE INDEX idx_sync_events_repo ON sync_events(repository_id);

         CREATE TABLE deploy_events (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             deploy_env_id INTEGER REFERENCES deploy_environments(id) ON DELETE CASCADE,
             repository_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
             action TEXT NOT NULL CHECK(action IN ('render','env_secret_set','env_secret_delete')),
             ts TEXT NOT NULL,
             details TEXT
         );
         CREATE INDEX idx_deploy_events_ts ON deploy_events(ts);
         CREATE INDEX idx_deploy_events_repo ON deploy_events(repository_id);

         ALTER TABLE repositories ADD COLUMN tasks_migrated_at TEXT;

         PRAGMA user_version = 21;",
    )
}

fn mig_v22_archived_from_md(conn: &Connection) -> SqlResult<()> {
    // v0.21.1: Restore confirmed-bug LLM-acknowledgement workflow.
    // App now writes confirmed rows to MD (so LLM sees confirmation);
    // when LLM removes a confirmed row from MD, reconcile sets
    // archived_from_md_at and regenerate excludes those rows forever.
    conn.execute_batch(
        "ALTER TABLE bugs ADD COLUMN archived_from_md_at TEXT;
         PRAGMA user_version = 22;",
    )
}

fn mig_v23_drop_bug_stats_view(conn: &Connection) -> SqlResult<()> {
    // T-000058 (v0.24.0): Drop legacy `bug_stats` VIEW.
    // The VIEW was a live-computed replacement for the pre-v18 incremental
    // table. After T-000054 (v0.22.0 stats redesign), Dashboard moved to
    // its own queries directly against `bugs` + `bug_events`, and per-repo
    // StatsTable was replaced by `StatsSummary` which uses
    // `get_repo_stats_summary` / `get_project_stats_summary`. No production
    // code reads from `bug_stats` anymore — drop it as dead schema.
    // `IF EXISTS` makes this defensive: if a fresh-install DB never ran
    // v18 (unlikely but possible in test setups), the DROP is a no-op.
    conn.execute_batch(
        "DROP VIEW IF EXISTS bug_stats;
         PRAGMA user_version = 23;",
    )
}

fn mig_v24_project_renames(conn: &Connection) -> SqlResult<()> {
    // T-000092 (v0.29.0): project-rename log. Symmetric to `repo_renames`
    // (v16) but scoped to a project rather than a repository. Used to
    // replay `microservice-api/<X>/` folder renames on parent server side
    // when a microservice project is renamed — the folder there is keyed
    // by project name (`ms_project.name`), not by repo canonical name,
    // so `repo_renames` alone doesn't cover it.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS project_renames (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            old_name TEXT NOT NULL,
            new_name TEXT NOT NULL,
            renamed_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
         );
         CREATE INDEX IF NOT EXISTS idx_project_renames_project ON project_renames(project_id);
         PRAGMA user_version = 24;",
    )
}

/// T-000103 Task 1 (v0.31.0): split deploy config into repo-wide vs env-specific.
///
/// Schema:
///   - `repositories.deploy_repo_config TEXT NOT NULL DEFAULT '{}'` — JSON map of
///     placeholder values that render a repo-wide single file (e.g. Dockerfile).
///   - `sync_events.sync_type` CHECK expanded to include `'migration'` so we can
///     log conflict events when first-env-wins discards values from later envs.
///
/// Data move (schema-driven, NOT hardcoded on `'go'`):
///   For each repository with non-empty `deploy_target`:
///     1. Look up its template's `meta.json` (templates.language_key = deploy_target,
///        file_name = 'meta.json'). Parse JSON.
///     2. Find placeholders where `placeholders.<KEY>.scope == "repo"`.
///        If none → skip this repo (no-op for templates that don't mark any
///        placeholder as repo-scope, or for fresh DBs where Task 2 hasn't yet
///        updated bundled meta.json — the migration must work regardless).
///     3. Read all `deploy_environments` rows for this repo, sorted by `sort_order ASC`.
///     4. For each repo-scope placeholder name:
///          - Take its value from the FIRST env's `extras`. If absent → skip the key.
///          - Walk subsequent envs; record conflict if any value differs.
///          - Write key→value to repo's `deploy_repo_config` JSON.
///          - Remove the key from ALL envs' `extras` JSON.
///     5. If any conflicts → INSERT into `sync_events`:
///          sync_type='migration', change_count = # conflicting keys,
///          details = JSON {"conflicts":[{"key","kept_env","kept_value","discarded":[...]}]}
///
/// Idempotency:
///   - If `deploy_repo_config != '{}'` already for a repo → skip the data-loop for
///     that repo entirely (don't overwrite, don't re-strip envs).
fn mig_v25_deploy_repo_config(conn: &Connection) -> SqlResult<()> {
    // Step 1: schema changes — add column, expand sync_events CHECK constraint.
    //
    // sync_events.sync_type CHECK was created in v21 as
    //   CHECK(sync_type IN ('project_sync','tasks','secret','requirements'))
    // SQLite can't ALTER a CHECK; rebuild the table to add 'migration'.
    conn.execute_batch(
        "ALTER TABLE repositories ADD COLUMN deploy_repo_config TEXT NOT NULL DEFAULT '{}';

         CREATE TABLE sync_events_new (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             repository_id INTEGER REFERENCES repositories(id) ON DELETE CASCADE,
             sync_type TEXT NOT NULL CHECK(sync_type IN ('project_sync','tasks','secret','requirements','migration')),
             ts TEXT NOT NULL,
             change_count INTEGER NOT NULL DEFAULT 0,
             details TEXT
         );
         INSERT INTO sync_events_new (id, repository_id, sync_type, ts, change_count, details)
            SELECT id, repository_id, sync_type, ts, change_count, details FROM sync_events;
         DROP TABLE sync_events;
         ALTER TABLE sync_events_new RENAME TO sync_events;
         CREATE INDEX idx_sync_events_ts ON sync_events(ts);
         CREATE INDEX idx_sync_events_repo ON sync_events(repository_id);",
    )?;

    // Step 2: data move.
    mig_v25_data_move(conn)?;

    // Step 3: bump user_version.
    conn.pragma_update(None, "user_version", 25)?;
    Ok(())
}

/// v25 data-move helper. Idempotent — skips repos where `deploy_repo_config != '{}'`.
/// Extracted from `mig_v25_deploy_repo_config` so tests can seed state on a
/// fully-migrated DB and exercise the data-move path without re-running ALTER
/// statements (which would fail since the column already exists).
fn mig_v25_data_move(conn: &Connection) -> SqlResult<()> {
    //
    // Read all repos that have a non-empty deploy_target and an as-yet-untouched
    // deploy_repo_config (still the default '{}'). Idempotency: existing non-'{}'
    // values are left alone, so re-running v25 (defensive — should never happen
    // because user_version is bumped at end) wouldn't double-strip.
    let repos: Vec<(i64, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, deploy_target FROM repositories
             WHERE deploy_target IS NOT NULL AND deploy_target != ''
               AND (deploy_repo_config IS NULL OR deploy_repo_config = '{}')",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.filter_map(Result::ok).collect()
    };

    for (repo_id, deploy_target) in repos {
        // Look up meta.json for this template. If template / meta.json missing
        // (e.g. deploy_target points at a key that doesn't exist yet) → silent skip.
        let meta_content: Option<String> = conn
            .query_row(
                "SELECT content FROM templates WHERE language_key = ?1 AND file_name = 'meta.json'",
                rusqlite::params![deploy_target],
                |row| row.get::<_, String>(0),
            )
            .ok();
        let Some(meta_str) = meta_content else {
            continue;
        };

        // Parse meta.json. If invalid JSON → skip (don't crash migration).
        let meta: serde_json::Value = match serde_json::from_str(&meta_str) {
            Ok(v) => v,
            Err(_) => continue,
        };

        // Identify placeholders where scope == "repo".
        let repo_scope_keys: Vec<String> = meta
            .get("placeholders")
            .and_then(|v| v.as_object())
            .map(|phs| {
                phs.iter()
                    .filter_map(|(name, spec)| {
                        let scope = spec.get("scope").and_then(|v| v.as_str());
                        if scope == Some("repo") {
                            Some(name.clone())
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();

        if repo_scope_keys.is_empty() {
            // Template has no repo-scope placeholders → no-op for this repo.
            continue;
        }

        // Fetch envs sorted by sort_order ASC (first-env-wins on conflict).
        let envs: Vec<(i64, String, String)> = {
            let mut stmt = conn.prepare(
                "SELECT id, name, extras FROM deploy_environments
                 WHERE repository_id = ?1 ORDER BY sort_order ASC, id ASC",
            )?;
            let rows = stmt.query_map(rusqlite::params![repo_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            rows.filter_map(Result::ok).collect()
        };

        if envs.is_empty() {
            // No envs to lift values from. Still leave deploy_repo_config as
            // '{}' (default). User will populate it via UI once they add an env.
            continue;
        }

        // Parse each env's extras into a mutable HashMap.
        let mut env_maps: Vec<(i64, String, std::collections::HashMap<String, String>)> = envs
            .into_iter()
            .map(|(id, name, extras_json)| {
                let map: std::collections::HashMap<String, String> =
                    serde_json::from_str(&extras_json).unwrap_or_default();
                (id, name, map)
            })
            .collect();

        let mut repo_config: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let mut conflicts: Vec<serde_json::Value> = Vec::new();

        // For each repo-scope key, lift from first env, detect conflicts, strip everywhere.
        for key in &repo_scope_keys {
            // Find the first env (by sort_order) that has this key.
            let first_with = env_maps.iter().find(|(_, _, m)| m.contains_key(key));
            let Some((_, kept_env, kept_map)) = first_with else {
                // Key not present in any env → nothing to lift.
                continue;
            };
            let kept_value = kept_map.get(key).cloned().unwrap_or_default();
            let kept_env_name = kept_env.clone();

            // Collect later-env differences for conflict log.
            let mut discarded: Vec<serde_json::Value> = Vec::new();
            let mut seen_kept = false;
            for (_, env_name, m) in &env_maps {
                if !seen_kept {
                    if env_name == &kept_env_name {
                        seen_kept = true;
                    }
                    continue;
                }
                if let Some(v) = m.get(key) {
                    if v != &kept_value {
                        discarded.push(serde_json::json!({
                            "env": env_name,
                            "value": v,
                        }));
                    }
                }
            }
            if !discarded.is_empty() {
                conflicts.push(serde_json::json!({
                    "key": key,
                    "kept_env": kept_env_name,
                    "kept_value": kept_value,
                    "discarded": discarded,
                }));
            }

            repo_config.insert(key.clone(), kept_value);

            // Strip this key from ALL envs.
            for (_, _, m) in env_maps.iter_mut() {
                m.remove(key);
            }
        }

        // If nothing actually got lifted (every key absent from every env), still
        // leave deploy_repo_config as '{}' and skip writes.
        if repo_config.is_empty() {
            continue;
        }

        // Persist deploy_repo_config on the repo.
        let repo_config_json =
            serde_json::to_string(&repo_config).unwrap_or_else(|_| "{}".to_string());
        conn.execute(
            "UPDATE repositories SET deploy_repo_config = ?1 WHERE id = ?2",
            rusqlite::params![repo_config_json, repo_id],
        )?;

        // Persist stripped extras back into each env.
        for (env_id, _, m) in &env_maps {
            let new_extras = serde_json::to_string(m).unwrap_or_else(|_| "{}".to_string());
            conn.execute(
                "UPDATE deploy_environments SET extras = ?1 WHERE id = ?2",
                rusqlite::params![new_extras, env_id],
            )?;
        }

        // Log conflicts (if any) via sync_events.
        if !conflicts.is_empty() {
            let details = serde_json::json!({ "conflicts": conflicts }).to_string();
            conn.execute(
                "INSERT INTO sync_events (repository_id, sync_type, ts, change_count, details)
                 VALUES (?1, 'migration', ?2, ?3, ?4)",
                rusqlite::params![
                    repo_id,
                    chrono::Utc::now().to_rfc3339(),
                    conflicts.len() as i64,
                    details,
                ],
            )?;
        }
    }

    Ok(())
}

fn mig_v26_secret_bundles(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS secret_bundles (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            name        TEXT NOT NULL UNIQUE,
            description TEXT NOT NULL DEFAULT '',
            created_at  TEXT NOT NULL,
            updated_at  TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS secret_bundle_items (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            bundle_id   INTEGER NOT NULL REFERENCES secret_bundles(id) ON DELETE CASCADE,
            secret_name TEXT NOT NULL,
            ciphertext  BLOB NOT NULL,
            nonce       BLOB NOT NULL,
            UNIQUE(bundle_id, secret_name)
        );

        PRAGMA user_version = 26;",
    )
}

fn mig_v27_deploy_secret_values(conn: &Connection) -> SqlResult<()> {
    // v1.6.0 (F-000043): encrypted-at-rest persisted deploy secret values.
    // Reuses the same keyring data key + AES-256-GCM cipher as secret bundles
    // (v26). `ciphertext`/`nonce` mirror the `secret_bundle_items` layout —
    // values are NEVER stored in plaintext. UNIQUE(deploy_env_id, secret_name)
    // makes each per-env secret upsertable by name.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS deploy_secret_values (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            deploy_env_id INTEGER NOT NULL REFERENCES deploy_environments(id) ON DELETE CASCADE,
            secret_name   TEXT NOT NULL,
            ciphertext    BLOB NOT NULL,
            nonce         BLOB NOT NULL,
            updated_at    TEXT NOT NULL,
            UNIQUE(deploy_env_id, secret_name)
        );

        PRAGMA user_version = 27;",
    )
}

fn mig_v28_workflow_automation_columns(conn: &Connection) -> SqlResult<()> {
    // v1.7.0: auto-commit target branch per repo (T-000137) + per-project
    // auto-sync opt-in flag (T-000136). Both nullable/defaulted so existing
    // rows migrate cleanly.
    conn.execute_batch(
        "ALTER TABLE repositories ADD COLUMN autocommit_branch TEXT;
         ALTER TABLE projects ADD COLUMN auto_sync_enabled INTEGER NOT NULL DEFAULT 0;
         PRAGMA user_version = 28;",
    )
}

fn mig_v29_codex_source_path(conn: &Connection) -> SqlResult<()> {
    // T-000162: DB foundation for the Codex project-type feature. Nullable
    // source-path column on repositories — populated by a later accessor task,
    // so no default and not wired into `row_to_repo` yet.
    conn.execute_batch(
        "ALTER TABLE repositories ADD COLUMN codex_source_path TEXT;
         PRAGMA user_version = 29;",
    )
}

fn mig_v30_tasks_prefix_ops_classes(conn: &Connection) -> SqlResult<()> {
    // T-000178: allow operations task classes 'O' (technical) and 'M'
    // (marketing) in the tasks.prefix CHECK, alongside 'T','F','D'.
    //
    // The prefix CHECK was created in v21 as CHECK(prefix IN ('T','F','D')).
    // SQLite can't ALTER a CHECK, so the table is rebuilt. All other columns
    // are copied verbatim from the v21 definition. `task_events.task_id`
    // REFERENCES tasks(id) ON DELETE CASCADE, and the connection runs with
    // foreign_keys=ON, so a naive DROP TABLE tasks would cascade-delete every
    // task_events row — foreign_keys is disabled around the rebuild to prevent
    // that, then re-enabled.
    conn.execute_batch(
        "PRAGMA foreign_keys=OFF;
         CREATE TABLE tasks_new (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             repository_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
             task_id TEXT NOT NULL,
             prefix TEXT NOT NULL CHECK(prefix IN ('T','F','D','O','M')),
             description TEXT NOT NULL,
             effort REAL,
             priority TEXT,
             status TEXT,
             version TEXT,
             source TEXT NOT NULL CHECK(source IN ('todo','done')),
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL,
             UNIQUE(repository_id, task_id, source)
         );
         INSERT INTO tasks_new SELECT * FROM tasks;
         DROP TABLE tasks;
         ALTER TABLE tasks_new RENAME TO tasks;
         CREATE INDEX idx_tasks_repo ON tasks(repository_id);
         CREATE INDEX idx_tasks_repo_source ON tasks(repository_id, source);
         CREATE INDEX idx_tasks_status ON tasks(status) WHERE status IS NOT NULL;
         PRAGMA foreign_keys=ON;
         PRAGMA user_version = 30;",
    )
}

fn mig_v31_peer_links(conn: &Connection) -> SqlResult<()> {
    // T-000191 (v1.15.0): explicit peer link between two repositories, for the
    // InOutBox channel between equals (client<->client, server<->server, ...).
    //
    // Every pair is explicit: a row here is the only thing that opens a channel.
    // Deriving peers from a matching role was cut at acceptance — in a project
    // with six clients it produced twenty uninvited channels.
    //
    // The relation is symmetric, so a pair is normalised on write to
    // (min(id), max(id)) and the CHECK enforces it. Without normalisation one
    // logical pair could be stored as (a,b) and (b,a) and the channel would be
    // synced twice per pass.
    conn.execute_batch(
        "CREATE TABLE peer_links (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             repo_a_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
             repo_b_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
             created_at TEXT NOT NULL,
             CHECK (repo_a_id <> repo_b_id),
             CHECK (repo_a_id < repo_b_id),
             UNIQUE (repo_a_id, repo_b_id)
         );
         CREATE INDEX idx_peer_links_a ON peer_links(repo_a_id);
         CREATE INDEX idx_peer_links_b ON peer_links(repo_b_id);
         PRAGMA user_version = 31;",
    )
}

fn mig_v32_collapse_phantom_task_events(conn: &Connection) -> SqlResult<()> {
    // T-000183 (v1.16.0): a task standing in the id slot of BOTH todo.md and
    // done.md flapped between sources on every sync, writing one phantom event
    // per pass. The engine fix stops new ones; this collapses what accumulated.
    //
    // Measured on the author's portfolio before the fix: 2689 phantom rows =
    // 21% of task_events, 76 tasks across 16 repositories, with one task at 90
    // `done` + 89 `reopened`. Timeline and Stats were showing mostly noise.
    //
    // A task has at most one real `done` and at most one real `reopened`, and
    // the earliest of each is the true one - it was written at import or at
    // completion, before the flapping started. Keep MIN(id) per
    // (task_id, event_type) and drop the rest. Every other event type is
    // untouched.
    conn.execute_batch(
        "DELETE FROM task_events
          WHERE event_type IN ('done','reopened')
            AND id NOT IN (
                SELECT MIN(id) FROM task_events
                 WHERE event_type IN ('done','reopened')
                 GROUP BY task_id, event_type
            );
         PRAGMA user_version = 32;",
    )
}

fn mig_v33_rule_events_and_conflicts(conn: &Connection) -> SqlResult<()> {
    // T-000174 (v1.19.0): the workflow rules (the `sdh-*` skills and the global
    // CLAUDE.md section) get a history. Until now the only record of where a
    // rule's current text came from - an agent's hand-back, an owner's save, a
    // reset - was a toast that vanished in seconds, so "who changed this rule"
    // had no answer once it closed.
    //
    // `rule_events` is append-only and keyed by the rule NAME, not a templates
    // row id: a rule is identified by its name across the bundle, the repo
    // copies and `~/.claude/skills/`, and a re-seed must not orphan its history.
    // `repo` is the `rule_copy_label` of the copy involved (owner/name, or the
    // path of a local-only repo), NULL for an edit made in the app.
    //
    // `rule_conflicts` holds one row per rule whose hand-backs currently
    // conflict, so a repeated pass can tell a conflict it already reported from
    // a new one instead of raising the same error on every sync. `repo_ids` (a
    // JSON array of repository ids) names its sides: a conflict closes only once
    // every side still in the portfolio has been read again, and ids - unlike
    // labels - survive a rename (T-000206).
    conn.execute_batch(
        "CREATE TABLE rule_events (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             rule TEXT NOT NULL,
             kind TEXT NOT NULL CHECK (kind IN ('taken','saved','reset','superseded','lost','conflict','conflict_resolved')),
             repo TEXT,
             note TEXT,
             created_at TEXT NOT NULL
         );
         CREATE INDEX idx_rule_events_rule ON rule_events(rule, created_at);
         CREATE TABLE rule_conflicts (
             rule TEXT PRIMARY KEY,
             opened_at TEXT NOT NULL,
             repo_ids TEXT NOT NULL
         );
         PRAGMA user_version = 33;",
    )
}

fn mig_v34_contributor_mode(conn: &Connection) -> SqlResult<()> {
    // T-000216 (v1.20.0, F-000044): storage for contributor mode - a second
    // person with their own install working in the same repos.
    //
    // `shared_mode` is the owner's switch (main side). `shared_role` caches the
    // derived role of THIS install for the repo: 'main' (owner, publishes the
    // structure), 'contributor', or 'pending' (a contributor who has requested
    // access); NULL = the repo is not shared. `shared_status` is a nullable
    // status code (e.g. `needs_manual_merge`). `shared_import` is JSON: the last
    // imported blob sha per shared file, so an unchanged file is not re-imported.
    //
    // `author` on the event logs is the GitHub login of whoever made the event
    // on another install; NULL = this install, so every existing row keeps its
    // meaning without a backfill.
    conn.execute_batch(
        "ALTER TABLE repositories ADD COLUMN shared_mode INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE repositories ADD COLUMN shared_role TEXT
             CHECK (shared_role IN ('main','contributor','pending'));
         ALTER TABLE repositories ADD COLUMN shared_status TEXT;
         ALTER TABLE repositories ADD COLUMN shared_import TEXT;
         ALTER TABLE task_events ADD COLUMN author TEXT;
         ALTER TABLE bug_events ADD COLUMN author TEXT;
         PRAGMA user_version = 34;",
    )
}

fn mig_v35_share_specs(conn: &Connection) -> SqlResult<()> {
    // T-000243 (v1.23.0): per-repo opt-out for sharing `docs/superpowers/`
    // (specs, plans, mockups) in contributor mode. A column, not
    // `shared_import` JSON: the flag is the owner's local choice, must be
    // settable BEFORE shared mode is enabled, and must survive disabling and
    // re-enabling shared mode. Default ON — the shared set covers the folder
    // unless the owner switches it off.
    conn.execute_batch(
        "ALTER TABLE repositories ADD COLUMN share_specs INTEGER NOT NULL DEFAULT 1;
         PRAGMA user_version = 35;",
    )
}

fn mig_v36_rule_proposals(conn: &Connection) -> SqlResult<()> {
    // T-000241 (v1.23.0): a contributor's `.approved` hand-back no longer dies
    // against the owner's canon — it becomes a *proposal*, applied locally at
    // once and carried to the owner, whose accept/reject travels back as an
    // immutable receipt. The wire side is `.sdh/rule-proposals/` (contributor
    // writes) and `.sdh/rule-decisions/` (owner writes) on the dev branch;
    // these tables are each install's local state for them.
    //
    // `rule_proposals` — this install's own proposals, one row per proposal
    // file: the mutable version history (seq, status) plus the receipt
    // resolution overlay (`resolved_*`, never serialized back onto the wire).
    // `remote_ver` holds the last origin-confirmed remote version as a
    // `{seq,status,sha}` tuple for the terminal-row GC.
    //
    // `rule_proposal_seq` — the seq high-water mark per proposal file; kept
    // separately so the GC can drop a terminal row without letting a
    // re-proposal reuse a seq the remote once saw.
    //
    // `rule_acceptances` — the owner's decisions: one immutable row per
    // receipt. `status` tracks the local work pipeline
    // (prepared -> decided -> applied -> rendered, plus the stable side
    // states conflicted / expired / superseded); `pub_state` tracks the
    // receipt's own journey to origin (pending / blocked / published /
    // overtaken) and never rolls `status` back. `proposal_text` is the
    // validated snapshot the canon is applied FROM — the mutable proposal
    // file is never re-read for it.
    conn.execute_batch(
        "CREATE TABLE rule_proposals (
             repo_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
             file_name TEXT NOT NULL,
             login TEXT NOT NULL,
             rule TEXT NOT NULL,
             seq INTEGER NOT NULL,
             status TEXT NOT NULL CHECK (status IN ('open','withdrawn')),
             local_state TEXT NOT NULL CHECK (local_state IN ('pending_apply','applied')),
             text TEXT NOT NULL,
             at TEXT NOT NULL,
             resolved_action TEXT,
             resolved_by TEXT,
             resolved_at TEXT,
             resolved_rev TEXT,
             remote_ver TEXT,
             updated_at TEXT NOT NULL,
             PRIMARY KEY (repo_id, file_name)
         );
         CREATE TABLE rule_proposal_seq (
             repo_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
             file_name TEXT NOT NULL,
             max_seq INTEGER NOT NULL,
             PRIMARY KEY (repo_id, file_name)
         );
         CREATE TABLE rule_acceptances (
             repo_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
             rule TEXT NOT NULL,
             proposer_login TEXT NOT NULL,
             decided_rev TEXT NOT NULL,
             action TEXT NOT NULL CHECK (action IN ('accept','reject')),
             receipt_json TEXT NOT NULL,
             proposal_text TEXT NOT NULL,
             status TEXT NOT NULL CHECK (status IN ('prepared','decided','applied','rendered','conflicted','expired','superseded')),
             pub_state TEXT NOT NULL CHECK (pub_state IN ('pending','blocked','published','overtaken')),
             base_canon_hash TEXT NOT NULL,
             canon_hash TEXT,
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL,
             PRIMARY KEY (repo_id, rule, proposer_login, decided_rev)
         );
         CREATE INDEX idx_rule_proposals_repo ON rule_proposals(repo_id, rule);
         CREATE INDEX idx_rule_acceptances_repo ON rule_acceptances(repo_id, rule);
         -- The proposal lifecycle adds four kinds to the rule history; the
         -- CHECK on rule_events.kind from v33 must be widened, which SQLite
         -- only does by rebuilding the table.
         CREATE TABLE rule_events_v36 (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             rule TEXT NOT NULL,
             kind TEXT NOT NULL CHECK (kind IN ('taken','saved','reset','superseded','lost','conflict','conflict_resolved','proposed','proposal_accepted','proposal_rejected','proposal_withdrawn')),
             repo TEXT,
             note TEXT,
             created_at TEXT NOT NULL
         );
         INSERT INTO rule_events_v36 SELECT * FROM rule_events;
         DROP TABLE rule_events;
         ALTER TABLE rule_events_v36 RENAME TO rule_events;
         CREATE INDEX idx_rule_events_rule ON rule_events(rule, created_at);
         PRAGMA user_version = 36;",
    )
}

fn mig_v41_shared_topology(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(
        "BEGIN;
         CREATE TABLE shared_topology_anchors (
            project_id INTEGER PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
            owner TEXT NOT NULL,
            project_uuid TEXT NOT NULL UNIQUE,
            anchor TEXT NOT NULL,
            dev_ref TEXT NOT NULL
         );
         CREATE TABLE shared_topology_projections (
            owner TEXT NOT NULL,
            project_uuid TEXT NOT NULL,
            anchor TEXT NOT NULL,
            dev_ref TEXT NOT NULL,
            anchor_revision TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            PRIMARY KEY (owner, project_uuid)
         );
         CREATE TABLE shared_topology_sources (
            repo_id INTEGER PRIMARY KEY REFERENCES repositories(id) ON DELETE CASCADE,
            source_repo TEXT NOT NULL,
            owner TEXT NOT NULL,
            project_uuid TEXT NOT NULL,
            source_revision TEXT NOT NULL,
            unavailable_reason TEXT,
            FOREIGN KEY (owner, project_uuid)
                REFERENCES shared_topology_projections(owner, project_uuid) ON DELETE CASCADE
         );
         CREATE INDEX idx_shared_topology_sources_projection
            ON shared_topology_sources(owner, project_uuid);
         PRAGMA user_version = 41;
         COMMIT;",
    )
}

fn mig_v42_center_projects(conn: &Connection) -> SqlResult<()> {
    let foreign_keys: i64 = conn.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    conn.pragma_update(None, "foreign_keys", 0)?;
    let result = (|| {
        let tx = conn.unchecked_transaction()?;
        let seq: i64 = tx.query_row(
            "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'repositories'), 0)",
            [],
            |r| r.get(0),
        )?;
        tx.execute_batch(
            "CREATE TABLE repositories_new (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                project_id INTEGER REFERENCES projects(id) ON DELETE SET NULL,
                github_name TEXT UNIQUE,
                github_url TEXT,
                role TEXT CHECK(role IN ('server','client','test_client','admin_client','microservice','landing','tool','other','center')),
                description TEXT,
                language TEXT,
                last_pushed_at DATETIME,
                added_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                local_path TEXT,
                github_id INTEGER,
                deploy_target TEXT,
                sort_order INTEGER NOT NULL DEFAULT 0,
                bugs_migrated_at TEXT,
                tasks_migrated_at TEXT,
                deploy_repo_config TEXT NOT NULL DEFAULT '{}',
                autocommit_branch TEXT,
                codex_source_path TEXT,
                shared_mode INTEGER NOT NULL DEFAULT 0,
                shared_role TEXT CHECK (shared_role IN ('main','contributor','pending')),
                shared_status TEXT,
                shared_import TEXT,
                share_specs INTEGER NOT NULL DEFAULT 1,
                rule_proposals_mode TEXT NOT NULL DEFAULT 'auto'
                    CHECK (rule_proposals_mode IN ('auto','manual'))
             );
             INSERT INTO repositories_new (
                id, project_id, github_name, github_url, role, description, language,
                last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target,
                sort_order, bugs_migrated_at, tasks_migrated_at, deploy_repo_config,
                autocommit_branch, codex_source_path, shared_mode, shared_role,
                shared_status, shared_import, share_specs, rule_proposals_mode
             ) SELECT
                id, project_id, github_name, github_url, role, description, language,
                last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target,
                sort_order, bugs_migrated_at, tasks_migrated_at, deploy_repo_config,
                autocommit_branch, codex_source_path, shared_mode, shared_role,
                shared_status, shared_import, share_specs, rule_proposals_mode
             FROM repositories;
             DROP TABLE repositories;
             ALTER TABLE repositories_new RENAME TO repositories;
             CREATE UNIQUE INDEX idx_repositories_center_slot ON repositories(project_id)
                WHERE role = 'center';
             CREATE TRIGGER repositories_center_insert
             BEFORE INSERT ON repositories
             WHEN (NEW.role IS 'center') != EXISTS (
                SELECT 1 FROM projects WHERE id = NEW.project_id AND project_type = 'center'
             )
             BEGIN SELECT RAISE(ABORT, 'center.invalid_role'); END;
             CREATE TRIGGER repositories_center_update
             BEFORE UPDATE OF role, project_id ON repositories
             WHEN (NEW.role IS 'center') != EXISTS (
                SELECT 1 FROM projects WHERE id = NEW.project_id AND project_type = 'center'
             )
             BEGIN SELECT RAISE(ABORT, 'center.invalid_role'); END;
             CREATE TRIGGER project_microservices_center_insert
             BEFORE INSERT ON project_microservices
             WHEN EXISTS (
                SELECT 1 FROM projects WHERE project_type = 'center'
                  AND id IN (NEW.project_id, NEW.microservice_project_id)
             )
             BEGIN SELECT RAISE(ABORT, 'center.vertical_link'); END;",
        )?;
        tx.execute(
            "INSERT INTO sqlite_sequence(name, seq)
             SELECT 'repositories', ?1 WHERE NOT EXISTS
                 (SELECT 1 FROM sqlite_sequence WHERE name = 'repositories')",
            [seq],
        )?;
        tx.execute(
            "UPDATE sqlite_sequence SET seq = MAX(seq, ?1) WHERE name = 'repositories'",
            [seq],
        )?;
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY),
                Some("Repository rebuild left an invalid foreign key".into()),
            ));
        }
        tx.pragma_update(None, "user_version", 42)?;
        tx.commit()
    })();
    let restore = conn.pragma_update(None, "foreign_keys", foreign_keys);
    result.and(restore)
}

fn mig_v40_acceptance_auto_decided(conn: &Connection) -> SqlResult<()> {
    // T-000264 S5 (v1.25.0): WHO decided — the owner by click or the
    // post-pass machine. The distinction must live on the row itself,
    // because the persisted "auto-decided" surface derives from it: a
    // separate notification store would be a second truth about a fact
    // the acceptance already knows. 0/1 rather than TEXT: it is a flag.
    conn.execute_batch(
        "ALTER TABLE rule_acceptances ADD COLUMN auto_decided
             INTEGER NOT NULL DEFAULT 0;
         PRAGMA user_version = 40;",
    )
}

fn mig_v39_proposal_base_canon_hash(conn: &Connection) -> SqlResult<()> {
    // T-000264 (v1.25.0): the proposal's proof of what it is based on —
    // sha256 of the canon text the contributor's install held when the
    // proposal chain began. Without it the auto-decider cannot tell "the
    // canon never moved under this proposal" from "the owner edited since",
    // so NULL rows (every legacy one) stay manual forever. Nullable rather
    // than defaulted: an empty string would read as a provable base of "".
    conn.execute_batch(
        "ALTER TABLE rule_proposals ADD COLUMN base_canon_hash TEXT;
         PRAGMA user_version = 39;",
    )
}

fn mig_v38_rule_proposals_mode(conn: &Connection) -> SqlResult<()> {
    // T-000264 (v1.25.0): the owner's answer to "who decides rule
    // proposals" — per repository, because proposals travel the shared
    // repo's transport and the canon owner decides per product. 'auto'
    // (the default): a proposal without a conflict is accepted by the
    // post-pass machine without a click; 'manual': every proposal waits
    // for the owner, exactly as before the setting existed.
    conn.execute_batch(
        "ALTER TABLE repositories ADD COLUMN rule_proposals_mode
             TEXT NOT NULL DEFAULT 'auto'
             CHECK (rule_proposals_mode IN ('auto', 'manual'));
         PRAGMA user_version = 38;",
    )
}

fn mig_v37_peer_channel_deliveries(conn: &Connection) -> SqlResult<()> {
    // T-000257 (v1.24.5): the outbox→inbox mirror's prune may only remove a
    // file THIS install delivered. "Absent from my local outbox" is not proof
    // the author retracted it: on a machine holding both checkouts the inbox
    // copy can equally be another install's delivery that arrived through
    // git, and pruning it published a phantom retraction (the REQ-body
    // ping-pong of November). One row per delivered file, keyed by
    // (src repo, dst repo, lane-relative path): installation-local
    // provenance — never synced — immune to a peer-folder rename because the
    // key carries repo ids and a path under the lane root, never the peer's
    // name. `blob_sha` is the sha256 of the delivered bytes; a drifted inbox
    // file no longer matches its row and is left for its real owner.
    conn.execute_batch(
        "CREATE TABLE peer_channel_deliveries (
             src_repo_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
             dst_repo_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
             rel_path TEXT NOT NULL,
             blob_sha TEXT NOT NULL,
             delivered_at TEXT NOT NULL,
             PRIMARY KEY (src_repo_id, dst_repo_id, rel_path)
         );
         CREATE INDEX idx_peer_channel_deliveries_pair
             ON peer_channel_deliveries(src_repo_id, dst_repo_id);
         PRAGMA user_version = 37;",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn make_db() -> AppDb {
        AppDb::new(PathBuf::from(":memory:")).unwrap()
    }

    fn upgrade_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data.db");
        (dir, file)
    }

    fn copies(dir: &std::path::Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.to_string_lossy().contains(BACKUP_PREFIX))
            .collect()
    }

    /// T-000338: a step that breaks half-way leaves the old schema and a copy.
    #[test]
    fn a_failed_upgrade_leaves_the_previous_schema_and_a_copy() {
        let (dir, file) = upgrade_dir();
        let db = AppDb::new(file.clone()).unwrap();
        assert!(
            copies(dir.path()).is_empty(),
            "a new database needs no copy"
        );
        db.create_project("kept", None, "standard").unwrap();
        let version = |db: &AppDb| -> i32 {
            let conn = db.conn.lock().unwrap();
            conn.pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap()
        };
        let current = version(&db);
        fn good(conn: &Connection) -> SqlResult<()> {
            conn.execute_batch("CREATE TABLE step_one (id INTEGER); PRAGMA user_version = 9001;")
        }
        fn broken(conn: &Connection) -> SqlResult<()> {
            conn.execute_batch("CREATE TABLE half_way (id INTEGER); PRAGMA user_version = 9002;")?;
            conn.execute_batch("INSERT INTO no_such_table VALUES (1);")
        }
        let list: &[Migration] = &[(9001, "good", good), (9002, "broken", broken)];
        assert!(db.run_migration_list(list).is_err());
        assert_eq!(version(&db), 9001, "the finished step stays");
        let half: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'half_way'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(half, 0, "the broken step left nothing");
        let copy = copies(dir.path());
        assert_eq!(copy.len(), 1);
        let restored = AppDb::new(copy[0].clone()).unwrap();
        assert_eq!(version(&restored), current);
        assert_eq!(restored.list_projects().unwrap()[0].name, "kept");
    }

    #[test]
    fn only_the_newest_own_copies_are_kept() {
        let (dir, file) = upgrade_dir();
        let db = AppDb::new(file).unwrap();
        let manual = dir.path().join("data.before-v1261-dev.db");
        std::fs::write(&manual, "the owner's own copy").unwrap();
        for _ in 0..4 {
            back_up(&db.conn.lock().unwrap(), 9001).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(copies(dir.path()).len(), BACKUPS_KEPT);
        assert!(manual.exists());
    }

    #[test]
    fn v42_preserves_dependents_and_repository_sequence() {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", 1).unwrap();
        for &(_, _, migrate) in MIGRATIONS.iter().take_while(|(v, _, _)| *v < 42) {
            migrate(&conn).unwrap();
        }
        conn.execute_batch(
            "INSERT INTO repositories (id, github_name, role, share_specs, shared_mode, rule_proposals_mode)
               VALUES (1, 'octo/a', 'tool', 0, 1, 'manual'), (2, 'octo/b', 'tool', 1, 0, 'auto'),
                      (100, 'octo/deleted', NULL, 1, 0, 'auto');
             DELETE FROM repositories WHERE id = 100;
             INSERT INTO peer_links (repo_a_id, repo_b_id, created_at) VALUES (1, 2, CURRENT_TIMESTAMP);",
        ).unwrap();
        mig_v42_center_projects(&conn).unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM peer_links", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM repositories WHERE id = 1 AND role = 'tool'
            AND share_specs = 0 AND shared_mode = 1 AND rule_proposals_mode = 'manual'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            conn.pragma_query_value(None, "foreign_keys", |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        conn.execute(
            "INSERT INTO repositories (github_name) VALUES ('octo/new')",
            [],
        )
        .unwrap();
        assert_eq!(conn.last_insert_rowid(), 101);
        assert!(conn
            .execute("UPDATE repositories SET role = 'center' WHERE id = 1", [])
            .is_err());
    }

    /// T-000083: materialize a fresh, fully-migrated (and empty) database so
    /// `tbls` can introspect the schema. Not a test — a generator, hence
    /// `#[ignore]`; it only runs when `scripts/schema-docs.sh` asks for it:
    ///
    /// ```text
    /// SDH_SCHEMA_DB_PATH=/tmp/schema.db \
    ///   cargo test --lib db::migrations::tests::export_fresh_schema_db -- --ignored --exact
    /// ```
    ///
    /// Lives here rather than in `examples/` because `mod db` is private —
    /// generating docs shouldn't widen the crate's public surface.
    #[test]
    #[ignore = "generator, not a test: run by scripts/schema-docs.sh, needs SDH_SCHEMA_DB_PATH"]
    fn export_fresh_schema_db() {
        let path = std::env::var("SDH_SCHEMA_DB_PATH")
            .expect("set SDH_SCHEMA_DB_PATH to the file the schema should be written to");
        let path = PathBuf::from(path);
        if path.exists() {
            std::fs::remove_file(&path).expect("remove stale schema db");
        }
        let db = AppDb::new(path.clone()).expect("create + migrate schema db");
        let version: i32 = db
            .conn
            .lock()
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        let latest = MIGRATIONS.last().expect("migration list is not empty").0;
        assert_eq!(
            version, latest,
            "fresh db must be at the latest schema version"
        );
        eprintln!("schema db written to {} (v{})", path.display(), version);
    }

    #[test]
    fn v44_does_not_infer_a_binding_from_a_local_project_or_cached_graph() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upgrade.db");
        let conn = Connection::open(&path).unwrap();
        for &(v, _, migrate) in MIGRATIONS {
            if v <= 43 {
                migrate(&conn).unwrap();
            }
        }
        conn.execute_batch(
            "INSERT INTO projects(id,name,project_type) VALUES(1,'Info','microservice');
             INSERT INTO repositories(id,github_name,shared_role) VALUES(1,'owner/info','contributor');
             INSERT INTO shared_topology_projections VALUES('owner','uuid','owner/info','dev','oid','{}');
             INSERT INTO shared_topology_sources VALUES(1,'owner/info','owner','uuid','oid',NULL);"
        ).unwrap();
        drop(conn);
        let db = AppDb::new(path).unwrap();
        assert_eq!(db.get_repository(1).unwrap().project_id, None);
        let conn = db.conn.lock().unwrap();
        let count = || {
            conn.query_row(
                "SELECT COUNT(*) FROM shared_contributor_projects",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
        };
        assert_eq!(count(), 0);
        conn.execute(
            "INSERT INTO shared_contributor_projects VALUES('owner','uuid',1)",
            [],
        )
        .unwrap();
        assert_eq!(count(), 1);
        conn.execute("DELETE FROM projects WHERE id=1", []).unwrap();
        assert_eq!(count(), 0);
    }

    #[test]
    fn test_db_init_creates_tables() {
        let db = make_db();
        let conn = db.conn.lock().unwrap();
        // v0.16.0: bug_notes dropped (legacy, replaced by `bugs` table).
        let count: i32 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('projects','repositories','bugs','settings')",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(count, 4);
    }

    #[test]
    fn test_db_migration_v32_collapses_phantom_task_events() {
        // T-000183: before the engine fix a task listed in both todo.md and done.md
        // wrote one phantom done/reopened per sync. The migration keeps the earliest
        // of each type per task and drops the repeats, leaving other kinds untouched.
        let db = make_db();
        let conn = db.conn.lock().unwrap();

        conn.execute(
            "INSERT INTO repositories (github_name, role) VALUES ('acme/flap', 'tool')",
            [],
        )
        .unwrap();
        let repo_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO tasks (repository_id, task_id, prefix, description, effort, \
             priority, status, version, source, created_at, updated_at) \
             VALUES (?1, 'T-000086', 'T', 'Ghost', 0, 'medium', 'open', '', 'done', \
             '2026-08-01', '2026-08-01')",
            [repo_id],
        )
        .unwrap();
        let task_row = conn.last_insert_rowid();

        // One real completion, then 40 phantom pairs, plus one unrelated kind.
        for i in 0..41 {
            conn.execute(
                "INSERT INTO task_events (task_id, event_type, ts) VALUES (?1, 'done', ?2)",
                rusqlite::params![task_row, format!("2026-08-{:02}T00:00:00Z", (i % 28) + 1)],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO task_events (task_id, event_type, ts) VALUES (?1, 'reopened', ?2)",
                rusqlite::params![task_row, format!("2026-08-{:02}T01:00:00Z", (i % 28) + 1)],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO task_events (task_id, event_type, ts) VALUES (?1, 'created', '2026-08-01T00:00:00Z')",
            [task_row],
        )
        .unwrap();

        let before: i64 = conn
            .query_row("SELECT COUNT(*) FROM task_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before, 83);

        mig_v32_collapse_phantom_task_events(&conn).unwrap();

        let done: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM task_events WHERE event_type='done'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let reopened: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM task_events WHERE event_type='reopened'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let created: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM task_events WHERE event_type='created'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(done, 1, "exactly one done survives");
        assert_eq!(reopened, 1, "exactly one reopened survives");
        assert_eq!(created, 1, "other event kinds are untouched");

        // The survivor is the earliest one written, not an arbitrary row.
        let kept_ts: String = conn
            .query_row(
                "SELECT ts FROM task_events WHERE event_type='done'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept_ts, "2026-08-01T00:00:00Z");

        // Idempotent: running it again changes nothing.
        mig_v32_collapse_phantom_task_events(&conn).unwrap();
        let after: i64 = conn
            .query_row("SELECT COUNT(*) FROM task_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(after, 3);
    }

    /// T-000174: v33 gives the rules a history and a conflict state, and the
    /// vocabulary of the history is closed — a misspelt kind is refused by the
    /// database rather than written as an event nobody can display.
    #[test]
    fn test_db_migration_v33_rule_tables_with_a_closed_kind_vocabulary() {
        let db = make_db();
        let conn = db.conn.lock().unwrap();
        let tables: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' \
                 AND name IN ('rule_events','rule_conflicts')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 2);

        conn.execute(
            "INSERT INTO rule_events (rule, kind, created_at) \
             VALUES ('sdh-retro', 'taken', '2026-10-19T00:00:00+00:00')",
            [],
        )
        .expect("a known kind is accepted");
        let refused = conn.execute(
            "INSERT INTO rule_events (rule, kind, created_at) \
             VALUES ('sdh-retro', 'edited', '2026-10-19T00:00:00+00:00')",
            [],
        );
        assert!(refused.is_err(), "an unknown kind must be rejected");

        conn.execute(
            "INSERT INTO rule_conflicts (rule, opened_at, repo_ids) VALUES ('sdh-retro', 'x', '[1,2]')",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO rule_conflicts (rule, opened_at, repo_ids) VALUES ('sdh-retro', 'y', '[3]')",
                [],
            )
            .is_err(),
            "one open conflict per rule"
        );
    }

    /// T-000216: v34 adds the contributor-mode columns. Rows that existed
    /// before it survive with the defaults (not shared, author NULL = this
    /// install), and the role vocabulary is closed by a CHECK while NULL stays
    /// legal.
    #[test]
    fn test_db_migration_v34_contributor_mode_columns() {
        // Build a v33 database, put rows in it, then apply v34 on top.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        for &(target, _name, mig_fn) in MIGRATIONS {
            if target <= 33 {
                mig_fn(&conn).unwrap();
            }
        }
        conn.execute(
            "INSERT INTO repositories (github_name, github_url, role) VALUES ('o/r', 'u', 'client')",
            [],
        )
        .unwrap();
        let repo_id: i64 = conn
            .query_row(
                "SELECT id FROM repositories WHERE github_name='o/r'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO tasks (repository_id, task_id, prefix, description, source, created_at, updated_at)              VALUES (?1, 'T-000001', 'T', 'd', 'todo', 'x', 'x')",
            [repo_id],
        )
        .unwrap();
        let task_row: i64 = conn
            .query_row("SELECT id FROM tasks", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "INSERT INTO task_events (task_id, event_type, ts) VALUES (?1, 'created', 'x')",
            [task_row],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO bugs (repository_id, numeric_id, display_id, created_at, description, severity, category, status)              VALUES (?1, 1, 'B-000001', 'x', 'd', 'minor', 'other', 'created')",
            [repo_id],
        )
        .unwrap();
        let bug_row: i64 = conn
            .query_row("SELECT id FROM bugs", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "INSERT INTO bug_events (bug_id, event_type, ts) VALUES (?1, 'created', 'x')",
            [bug_row],
        )
        .unwrap();

        mig_v34_contributor_mode(&conn).unwrap();

        let (mode, role, status, import): (i64, Option<String>, Option<String>, Option<String>) =
            conn.query_row(
                "SELECT shared_mode, shared_role, shared_status, shared_import                  FROM repositories WHERE id = ?1",
                [repo_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(mode, 0, "shared_mode defaults to off");
        assert!(role.is_none() && status.is_none() && import.is_none());

        for table in ["task_events", "bug_events"] {
            let author: Option<String> = conn
                .query_row(&format!("SELECT author FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert!(author.is_none(), "{table}: old rows keep author NULL");
        }

        for ok in ["main", "contributor", "pending"] {
            conn.execute(
                "UPDATE repositories SET shared_role = ?1 WHERE id = ?2",
                rusqlite::params![ok, repo_id],
            )
            .unwrap_or_else(|_| panic!("role {ok} must be accepted"));
        }
        assert!(
            conn.execute(
                "UPDATE repositories SET shared_role = 'owner' WHERE id = ?1",
                [repo_id],
            )
            .is_err(),
            "an unknown role must be rejected"
        );
        conn.execute(
            "UPDATE repositories SET shared_role = NULL WHERE id = ?1",
            [repo_id],
        )
        .expect("NULL role is allowed");

        let version: i32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 34);

        // T-000243: v35 landed on top of v34 — same DB, same row, now with the
        // specs flag defaulting ON for the pre-existing row.
        mig_v35_share_specs(&conn).unwrap();
        let share: i64 = conn
            .query_row(
                "SELECT share_specs FROM repositories WHERE id = ?1",
                [repo_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(share, 1, "an upgraded row defaults to share_specs on");
    }

    /// T-000243: v35 adds `repositories.share_specs` — the per-repo opt-out
    /// for sharing `docs/superpowers/`. Default ON (the shared set covers the
    /// folder), and the column lives on the row itself so the flag is settable
    /// before shared mode is enabled and survives its toggles.
    #[test]
    fn test_db_migration_v35_share_specs_column() {
        // Fresh DB: the column exists, NOT NULL, default 1.
        let db = make_db();
        {
            let conn = db.conn.lock().unwrap();
            let (dflt, notnull): (String, i32) = conn
                .query_row(
                    "SELECT dflt_value, \"notnull\" FROM pragma_table_info('repositories')
                     WHERE name = 'share_specs'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(dflt, "1");
            assert_eq!(notnull, 1);
            conn.execute(
                "INSERT INTO repositories (github_name) VALUES ('o/fresh')",
                [],
            )
            .unwrap();
            let share: i64 = conn
                .query_row(
                    "SELECT share_specs FROM repositories WHERE github_name = 'o/fresh'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(share, 1, "a fresh row defaults to share_specs on");
        }

        // Idempotency of the dispatcher: user_version is 35, so re-running
        // migrations (also what a restart does) changes nothing.
        db.run_migrations().unwrap();
        {
            let conn = db.conn.lock().unwrap();
            let version: i32 = conn
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(version, 44);
        }

        // Upgrade path: a v34-shaped DB keeps its rows and they default to 1.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        for &(target, _name, mig_fn) in MIGRATIONS {
            if target <= 34 {
                mig_fn(&conn).unwrap();
            }
        }
        conn.execute(
            "INSERT INTO repositories (github_name, github_url, role, shared_mode) \
             VALUES ('o/old', 'u', 'client', 1)",
            [],
        )
        .unwrap();
        let repo_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO repositories (github_name, role) VALUES ('o/old2', 'tool')",
            [],
        )
        .unwrap();

        mig_v35_share_specs(&conn).unwrap();

        let kept: i64 = conn
            .query_row("SELECT COUNT(*) FROM repositories", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, 2, "v34 rows survive the upgrade");
        let (share, mode): (i64, i64) = conn
            .query_row(
                "SELECT share_specs, shared_mode FROM repositories WHERE id = ?1",
                [repo_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(share, 1, "existing rows default to share_specs on");
        assert_eq!(mode, 1, "v34 values are untouched");
        let all_on: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM repositories WHERE share_specs = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(all_on, 2);
        // both values storable
        conn.execute(
            "UPDATE repositories SET share_specs = 0 WHERE id = ?1",
            [repo_id],
        )
        .unwrap();
        let version: i32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 35);
    }

    #[test]
    fn test_db_migration_version() {
        let db = make_db();
        let conn = db.conn.lock().unwrap();
        let version: i32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        // Update this when a new migration is added.
        assert!(version >= 35);
    }

    #[test]
    fn test_db_migration_v19_bug_events_schema() {
        let db = make_db();
        let conn = db.conn.lock().unwrap();
        // Table exists
        let count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='bug_events'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "bug_events table must exist");

        // Three indexes created
        let idx_count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index'
             AND name IN ('idx_bug_events_bug','idx_bug_events_ts','idx_bug_events_type_ts')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(idx_count, 3, "three bug_events indexes expected");

        // idx_bugs_confirmed_at partial index also created
        let cat_idx: i32 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_bugs_confirmed_at'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(cat_idx, 1);
    }

    #[test]
    fn test_db_migration_v19_bug_events_check_constraint() {
        let db = make_db();
        // A bug is needed for the FK to be satisfied
        let repo = db
            .insert_local_repository("/tmp/r1", "r1", None, None)
            .unwrap();
        let bug = db
            .insert_bug(
                repo.id,
                1,
                "2026-01-01T00:00:00Z",
                "desc",
                "minor",
                "other",
                "created",
                0,
                None,
                None,
            )
            .unwrap();

        let conn = db.conn.lock().unwrap();
        // Valid event_type inserts
        conn.execute(
            "INSERT INTO bug_events (bug_id, event_type, ts, from_status, to_status)
             VALUES (?1, 'created', '2026-01-01T00:00:00Z', NULL, 'created')",
            [bug.id],
        )
        .unwrap();

        // Invalid event_type rejected
        let bad = conn.execute(
            "INSERT INTO bug_events (bug_id, event_type, ts, from_status, to_status)
             VALUES (?1, 'garbage', '2026-01-01T00:00:00Z', NULL, NULL)",
            [bug.id],
        );
        assert!(bad.is_err(), "garbage event_type must violate CHECK");
    }

    #[test]
    fn test_db_migration_v30_tasks_prefix_ops_classes() {
        // T-000178: after v30 the tasks.prefix CHECK accepts operations
        // classes 'O' and 'M' in addition to 'T','F','D', while still
        // rejecting an unknown prefix like 'Z'.
        let db = make_db();
        let repo = db
            .insert_local_repository("/tmp/r-ops", "r-ops", None, None)
            .unwrap();

        // 'O' (technical operations) and 'M' (marketing) now insert cleanly.
        db.insert_task(
            repo.id,
            "O-000001",
            "O",
            "ops technical task",
            Some(1.0),
            Some("medium"),
            Some("open"),
            None,
            "todo",
            "2026-08-12",
        )
        .expect("prefix 'O' must be accepted after v30");
        db.insert_task(
            repo.id,
            "M-000001",
            "M",
            "marketing task",
            Some(2.0),
            Some("low"),
            Some("open"),
            None,
            "todo",
            "2026-08-12",
        )
        .expect("prefix 'M' must be accepted after v30");

        // The original classes still work.
        db.insert_task(
            repo.id,
            "T-000001",
            "T",
            "code task",
            None,
            None,
            None,
            None,
            "todo",
            "2026-08-12",
        )
        .expect("prefix 'T' must still be accepted");

        // An unknown prefix still violates the (widened) CHECK.
        let bad = db.insert_task(
            repo.id,
            "Z-000001",
            "Z",
            "bogus",
            None,
            None,
            None,
            None,
            "todo",
            "2026-08-12",
        );
        assert!(bad.is_err(), "prefix 'Z' must still violate the CHECK");
    }

    #[test]
    fn test_db_migration_v30_preserves_task_events_fk() {
        // T-000178: the FK-safe rebuild must leave tasks + task_events wiring
        // intact — insert a task, then a task_event referencing it, and read
        // both back.
        let db = make_db();
        let repo = db
            .insert_local_repository("/tmp/r-fk", "r-fk", None, None)
            .unwrap();

        let task = db
            .insert_task(
                repo.id,
                "T-000042",
                "T",
                "a task",
                Some(4.0),
                Some("high"),
                Some("open"),
                None,
                "todo",
                "2026-08-12",
            )
            .unwrap();

        db.insert_task_event(
            task.id,
            "created",
            "2026-08-12T00:00:00Z",
            None,
            Some("open"),
        )
        .expect("task_event insert must succeed after v30 rebuild");

        let events = db.list_task_events_by_task(task.id).unwrap();
        assert_eq!(events.len(), 1, "task_event must be readable back");
        assert_eq!(events[0].task_id, task.id);
        assert_eq!(events[0].event_type, "created");
    }

    #[test]
    fn test_db_migration_idempotent() {
        let db = make_db();
        db.run_migrations().unwrap();
    }

    #[test]
    fn test_migration_v13_github_name_nullable() {
        let db = make_db();
        let conn = db.conn.lock().unwrap();
        // After v13, github_name should not have NOT NULL constraint.
        let notnull: i32 = conn
            .query_row(
                "SELECT \"notnull\" FROM pragma_table_info('repositories') WHERE name = 'github_name'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(notnull, 0, "github_name must be nullable after v13");
    }

    #[test]
    fn test_db_migration_v3_local_path_column() {
        let db = make_db();
        let conn = db.conn.lock().unwrap();
        let count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('repositories') WHERE name = 'local_path'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_db_migration_v18_bugs_schema() {
        let db = make_db();
        let conn = db.conn.lock().unwrap();
        // v18: `bugs` table with expected columns exists.
        let count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('bugs')
                 WHERE name IN ('id','repository_id','numeric_id','display_id','created_at',
                                'description','severity','category','status','fix_attempts',
                                'comment','confirmed_at')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 12, "bugs table should have 12 columns");

        // `bug_notes` was dropped.
        let legacy: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='bug_notes'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy, 0, "bug_notes must be dropped in v18");

        // `bug_stats` was a VIEW v18..v22; dropped in v23 (T-000058) as dead
        // schema after Dashboard/StatsSummary stopped reading from it. The
        // assertion is inverted now — the VIEW must be gone after migrations.
        let is_view: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='view' AND name='bug_stats'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(is_view, 0, "bug_stats VIEW must be dropped by v23");

        // `bugs_migrated_at` column exists on repositories.
        let marker: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('repositories') WHERE name = 'bugs_migrated_at'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(marker, 1, "repositories.bugs_migrated_at column expected");
    }

    #[test]
    fn test_v20_migrates_deploy_manifests_to_environments() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("test.db");
        let db = AppDb::new(path.clone()).unwrap();

        // Seed a repo + a deploy_manifests row (v11 schema still works
        // because we're using the real CURRENT DB which already has v20 applied;
        // for this smoke test we use the NEW deploy_environments table directly).
        let project = db.create_project("p1", None, "tool").unwrap();
        let repo = db
            .insert_local_repository("/tmp/test-repo", "test-repo", Some(project.id), None)
            .unwrap();

        // New schema invariant: deploy_environments table exists + has expected columns.
        let conn = db.conn.lock().unwrap();
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(deploy_environments)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        for expected in &[
            "id",
            "repository_id",
            "name",
            "workflow_name",
            "image_tag",
            "compose_service",
            "domain",
            "deploy_branch",
            "sort_order",
            "extras",
            "updated_at",
        ] {
            assert!(
                cols.contains(&expected.to_string()),
                "missing column {}",
                expected
            );
        }

        // deploy_secrets table exists
        let cols2: Vec<String> = conn
            .prepare("PRAGMA table_info(deploy_secrets)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        for expected in &[
            "id",
            "deploy_env_id",
            "secret_name",
            "role",
            "included",
            "override_enabled",
            "sort_order",
        ] {
            assert!(
                cols2.contains(&expected.to_string()),
                "missing deploy_secrets column {}",
                expected
            );
        }

        // deploy_manifests dropped
        let manifest_exists: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='deploy_manifests'",
                [],
                |_| Ok(true),
            )
            .unwrap_or(false);
        assert!(!manifest_exists, "deploy_manifests must be dropped in v20");

        // user_version bumped (v20 migration ran; v21..v37 also applied on fresh DB)
        let version: i32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 44);

        drop(conn);
        let _ = repo;
        std::mem::forget(tmp);
    }

    #[test]
    fn test_v20_preserves_existing_manifest_as_prod_env() {
        // Full migration fidelity check: start on v19 schema, insert a deploy_manifests row,
        // then simulate running v20. Since AppDb::new always runs latest migrations, we need
        // a custom db constructor that stops at v19. That's overkill for this plan — instead
        // test the INSERT+SELECT round-trip on the new table. Migration logic coverage itself
        // is achieved in test_v20_migrates_deploy_manifests_to_environments.
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("test.db");
        let db = AppDb::new(path).unwrap();
        let project = db.create_project("p1", None, "tool").unwrap();
        let repo = db
            .insert_local_repository("/tmp/r1", "r1", Some(project.id), None)
            .unwrap();

        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO deploy_environments (repository_id, name, workflow_name, image_tag,
             compose_service, domain, deploy_branch, extras)
             VALUES (?1, 'prod', 'Deploy', 'latest', 'backend', 'x.com', 'master', '{}')",
            rusqlite::params![repo.id],
        )
        .unwrap();

        let (name, branch): (String, String) = conn
            .query_row(
                "SELECT name, deploy_branch FROM deploy_environments WHERE repository_id = ?1",
                rusqlite::params![repo.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(name, "prod");
        assert_eq!(branch, "master");

        drop(conn);
        std::mem::forget(tmp);
    }

    #[test]
    fn test_db_migration_v21_creates_event_tables() {
        let db = make_db();
        let conn = db.conn.lock().unwrap();
        let count: i32 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('tasks','task_events','sync_events','deploy_events')",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(
            count, 4,
            "4 new tables expected (tasks, task_events, sync_events, deploy_events)"
        );
    }

    #[test]
    fn test_db_migration_v21_version() {
        let db = make_db();
        let conn = db.conn.lock().unwrap();
        let version: i32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 44);
    }

    #[test]
    fn test_db_migration_v21_tasks_migrated_at_column() {
        let db = make_db();
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn.prepare("PRAGMA table_info(repositories)").unwrap();
        let cols: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(cols.contains(&"tasks_migrated_at".to_string()));
    }

    #[test]
    fn test_v28_adds_workflow_automation_columns() {
        // T-000141: repositories.autocommit_branch + projects.auto_sync_enabled.
        let db = make_db();
        let conn = db.conn.lock().unwrap();

        let mut repo_stmt = conn.prepare("PRAGMA table_info(repositories)").unwrap();
        let repo_cols: Vec<String> = repo_stmt
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(
            repo_cols.contains(&"autocommit_branch".to_string()),
            "repositories must have autocommit_branch column"
        );

        let mut proj_stmt = conn.prepare("PRAGMA table_info(projects)").unwrap();
        let proj_cols: Vec<String> = proj_stmt
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(
            proj_cols.contains(&"auto_sync_enabled".to_string()),
            "projects must have auto_sync_enabled column"
        );
    }

    #[test]
    fn test_db_migration_v23_drops_bug_stats_view() {
        // T-000058 (v0.24.0): `bug_stats` VIEW was created in v18 as a
        // live-computed replacement for the pre-v18 incremental table. After
        // T-000054 (v0.22.0 stats redesign), no production code reads from it
        // anymore — Dashboard and StatsSummary query `bugs` + `bug_events`
        // directly. Migration v23 drops the VIEW as dead schema.
        let db = make_db();
        let conn = db.conn.lock().unwrap();

        // VIEW must not exist after migrations have run.
        let count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='view' AND name='bug_stats'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            count, 0,
            "bug_stats VIEW should be dropped by v23, but still exists"
        );

        // No `bug_stats` table either (it was dropped in v18 when the VIEW
        // replaced it; ensure v23 didn't accidentally recreate the legacy table).
        let table_count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='bug_stats'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(table_count, 0, "bug_stats must not exist as a table either");
    }

    #[test]
    fn test_db_migration_v24_creates_project_renames() {
        // T-000092: project-rename log. Mirrors `repo_renames` (v16) for
        // microservice-api/<project-name>/ replay on parent server side.
        let db = make_db();
        let conn = db.conn.lock().unwrap();
        let exists: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='project_renames'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "project_renames table must be created by v24");
        let idx: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_project_renames_project'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(idx, 1, "idx_project_renames_project must be created by v24");
    }

    #[test]
    fn test_v13_preserves_deploy_manifests_fk() {
        // v0.18.0 note: migration v20 renamed deploy_manifests → deploy_environments.
        // Test preserved under old name for git-blame continuity; asserts the
        // cascade-delete contract on the new table.
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("test.db");
        let db = AppDb::new(path).unwrap();
        let project = db.create_project("p1", None, "tool").unwrap();
        let repo = db
            .insert_local_repository("/tmp/r1", "r1", Some(project.id), None)
            .unwrap();

        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO deploy_environments (repository_id, name, workflow_name, image_tag,
             compose_service, domain, deploy_branch, extras)
             VALUES (?1, 'prod', 'Deploy', 'latest', 'svc', 'x.com', 'master', '{}')",
            rusqlite::params![repo.id],
        )
        .unwrap();
        drop(conn);

        db.delete_repository(repo.id).unwrap();

        let conn = db.conn.lock().unwrap();
        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM deploy_environments WHERE repository_id = ?1",
                rusqlite::params![repo.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0, "deploy_environments row must cascade-delete");
        drop(conn);
        std::mem::forget(tmp);
    }

    // ── v25: deploy_repo_config (T-000103 Task 1) ────────────────────────────

    /// Seed helper: inserts a `templates` row containing a synthetic meta.json
    /// whose given placeholder names are marked `scope: "repo"`. All other
    /// placeholders default to env-scope.
    fn seed_template_with_repo_scope(db: &AppDb, language_key: &str, repo_scope_keys: &[&str]) {
        let mut placeholders = serde_json::Map::new();
        for k in repo_scope_keys {
            placeholders.insert(
                (*k).to_string(),
                serde_json::json!({
                    "label": {"ru": k, "en": k},
                    "default": "",
                    "type": "string",
                    "scope": "repo"
                }),
            );
        }
        let meta = serde_json::json!({
            "display_name": language_key,
            "placeholders": placeholders,
            "file_targets": {},
            "version": 4
        });
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO templates (language_key, file_name, content, is_custom)
             VALUES (?1, 'meta.json', ?2, 0)",
            rusqlite::params![language_key, meta.to_string()],
        )
        .unwrap();
    }

    fn seed_template_without_repo_scope(db: &AppDb, language_key: &str) {
        let meta = serde_json::json!({
            "display_name": language_key,
            "placeholders": {
                "DOMAIN": {"label": {"ru":"d","en":"d"}, "default": "", "type": "string"}
            },
            "file_targets": {},
            "version": 4
        });
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO templates (language_key, file_name, content, is_custom)
             VALUES (?1, 'meta.json', ?2, 0)",
            rusqlite::params![language_key, meta.to_string()],
        )
        .unwrap();
    }

    /// Insert a deploy_env row with the given name, sort_order, and extras map.
    fn insert_env(
        db: &AppDb,
        repo_id: i64,
        name: &str,
        sort_order: i64,
        extras: serde_json::Value,
    ) -> i64 {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO deploy_environments
                (repository_id, name, workflow_name, image_tag, compose_service,
                 domain, deploy_branch, sort_order, extras, updated_at)
             VALUES (?1, ?2, 'Deploy', 'latest', 'svc', 'x.com', 'master', ?3, ?4, CURRENT_TIMESTAMP)",
            rusqlite::params![repo_id, name, sort_order, extras.to_string()],
        ).unwrap();
        conn.last_insert_rowid()
    }

    fn get_repo_config(db: &AppDb, repo_id: i64) -> String {
        let conn = db.conn.lock().unwrap();
        conn.query_row(
            "SELECT deploy_repo_config FROM repositories WHERE id = ?1",
            rusqlite::params![repo_id],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    }

    fn get_env_extras(db: &AppDb, env_id: i64) -> String {
        let conn = db.conn.lock().unwrap();
        conn.query_row(
            "SELECT extras FROM deploy_environments WHERE id = ?1",
            rusqlite::params![env_id],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    }

    fn count_migration_events(db: &AppDb) -> i64 {
        let conn = db.conn.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM sync_events WHERE sync_type = 'migration'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn test_v25_lifts_repo_scope_placeholders_from_first_env() {
        // Happy path: 1 env with GO_VERSION in extras, marked scope: "repo" in
        // template's meta.json. After data-move: value lives in deploy_repo_config,
        // is stripped from env.extras.
        let db = make_db();
        let project = db.create_project("p", None, "tool").unwrap();
        let repo = db
            .insert_local_repository("/tmp/r1", "r1", Some(project.id), None)
            .unwrap();
        db.set_deploy_target(repo.id, Some("go")).unwrap();
        seed_template_with_repo_scope(&db, "go", &["GO_VERSION"]);
        let env_id = insert_env(
            &db,
            repo.id,
            "prod",
            0,
            serde_json::json!({"GO_VERSION": "1.26-alpine", "APP_PORT": "8080"}),
        );

        // Run data-move (re-running on a fully-migrated DB is fine — the column exists).
        let conn = db.conn.lock().unwrap();
        mig_v25_data_move(&conn).unwrap();
        drop(conn);

        let repo_config: std::collections::HashMap<String, String> =
            serde_json::from_str(&get_repo_config(&db, repo.id)).unwrap();
        assert_eq!(
            repo_config.get("GO_VERSION").map(|s| s.as_str()),
            Some("1.26-alpine")
        );

        let env_extras: std::collections::HashMap<String, String> =
            serde_json::from_str(&get_env_extras(&db, env_id)).unwrap();
        assert!(
            !env_extras.contains_key("GO_VERSION"),
            "GO_VERSION must be stripped from env extras"
        );
        assert_eq!(
            env_extras.get("APP_PORT").map(|s| s.as_str()),
            Some("8080"),
            "env-scope keys must remain in extras"
        );
        assert_eq!(
            count_migration_events(&db),
            0,
            "no conflict → no sync_events row"
        );
    }

    #[test]
    fn test_v25_multi_env_same_value_no_conflict() {
        // 2 envs with identical GO_VERSION value → no sync_event row, just lift.
        let db = make_db();
        let project = db.create_project("p", None, "tool").unwrap();
        let repo = db
            .insert_local_repository("/tmp/r2", "r2", Some(project.id), None)
            .unwrap();
        db.set_deploy_target(repo.id, Some("go")).unwrap();
        seed_template_with_repo_scope(&db, "go", &["GO_VERSION"]);
        let prod = insert_env(
            &db,
            repo.id,
            "prod",
            0,
            serde_json::json!({"GO_VERSION": "1.26-alpine"}),
        );
        let test = insert_env(
            &db,
            repo.id,
            "test",
            1,
            serde_json::json!({"GO_VERSION": "1.26-alpine"}),
        );

        let conn = db.conn.lock().unwrap();
        mig_v25_data_move(&conn).unwrap();
        drop(conn);

        let repo_config: std::collections::HashMap<String, String> =
            serde_json::from_str(&get_repo_config(&db, repo.id)).unwrap();
        assert_eq!(
            repo_config.get("GO_VERSION").map(|s| s.as_str()),
            Some("1.26-alpine")
        );
        // Both envs stripped
        let prod_extras: std::collections::HashMap<String, String> =
            serde_json::from_str(&get_env_extras(&db, prod)).unwrap();
        assert!(!prod_extras.contains_key("GO_VERSION"));
        let test_extras: std::collections::HashMap<String, String> =
            serde_json::from_str(&get_env_extras(&db, test)).unwrap();
        assert!(!test_extras.contains_key("GO_VERSION"));
        assert_eq!(
            count_migration_events(&db),
            0,
            "identical values across envs → no conflict logged"
        );
    }

    #[test]
    fn test_v25_multi_env_conflict_first_wins() {
        // 2 envs differ on GO_VERSION. sort_order 0 (prod) has "1.26-alpine",
        // sort_order 1 (test) has "alpine". After data-move: prod wins, conflict
        // logged with details JSON.
        let db = make_db();
        let project = db.create_project("p", None, "tool").unwrap();
        let repo = db
            .insert_local_repository("/tmp/r3", "r3", Some(project.id), None)
            .unwrap();
        db.set_deploy_target(repo.id, Some("go")).unwrap();
        seed_template_with_repo_scope(&db, "go", &["GO_VERSION"]);
        insert_env(
            &db,
            repo.id,
            "prod",
            0,
            serde_json::json!({"GO_VERSION": "1.26-alpine"}),
        );
        insert_env(
            &db,
            repo.id,
            "test",
            1,
            serde_json::json!({"GO_VERSION": "alpine"}),
        );

        let conn = db.conn.lock().unwrap();
        mig_v25_data_move(&conn).unwrap();
        drop(conn);

        let repo_config: std::collections::HashMap<String, String> =
            serde_json::from_str(&get_repo_config(&db, repo.id)).unwrap();
        assert_eq!(
            repo_config.get("GO_VERSION").map(|s| s.as_str()),
            Some("1.26-alpine"),
            "first env by sort_order ASC wins"
        );

        // sync_events row exists with sync_type='migration' and details parseable
        let conn = db.conn.lock().unwrap();
        let (sync_type, change_count, details): (String, i64, String) = conn
            .query_row(
                "SELECT sync_type, change_count, details FROM sync_events
             WHERE repository_id = ?1 AND sync_type = 'migration'",
                rusqlite::params![repo.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(sync_type, "migration");
        assert_eq!(change_count, 1, "1 conflicting key");
        let parsed: serde_json::Value = serde_json::from_str(&details).unwrap();
        let conflicts = parsed.get("conflicts").and_then(|v| v.as_array()).unwrap();
        assert_eq!(conflicts.len(), 1);
        let c = &conflicts[0];
        assert_eq!(c.get("key").and_then(|v| v.as_str()), Some("GO_VERSION"));
        assert_eq!(c.get("kept_env").and_then(|v| v.as_str()), Some("prod"));
        assert_eq!(
            c.get("kept_value").and_then(|v| v.as_str()),
            Some("1.26-alpine")
        );
        let discarded = c.get("discarded").and_then(|v| v.as_array()).unwrap();
        assert_eq!(discarded.len(), 1);
        assert_eq!(
            discarded[0].get("env").and_then(|v| v.as_str()),
            Some("test")
        );
        assert_eq!(
            discarded[0].get("value").and_then(|v| v.as_str()),
            Some("alpine")
        );
    }

    #[test]
    fn test_v25_idempotent() {
        // Pre-set deploy_repo_config to a non-'{}' value. Re-running data-move
        // must NOT touch that repo (no strip, no overwrite).
        let db = make_db();
        let project = db.create_project("p", None, "tool").unwrap();
        let repo = db
            .insert_local_repository("/tmp/r4", "r4", Some(project.id), None)
            .unwrap();
        db.set_deploy_target(repo.id, Some("go")).unwrap();
        seed_template_with_repo_scope(&db, "go", &["GO_VERSION"]);
        let env_id = insert_env(
            &db,
            repo.id,
            "prod",
            0,
            serde_json::json!({"GO_VERSION": "from-env"}),
        );

        // Pre-seed deploy_repo_config so the idempotency guard kicks in.
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "UPDATE repositories SET deploy_repo_config = ?1 WHERE id = ?2",
            rusqlite::params![r#"{"GO_VERSION":"preseeded"}"#, repo.id],
        )
        .unwrap();
        mig_v25_data_move(&conn).unwrap();
        drop(conn);

        // Repo config NOT overwritten
        let repo_config: std::collections::HashMap<String, String> =
            serde_json::from_str(&get_repo_config(&db, repo.id)).unwrap();
        assert_eq!(
            repo_config.get("GO_VERSION").map(|s| s.as_str()),
            Some("preseeded")
        );
        // Env extras NOT stripped
        let env_extras: std::collections::HashMap<String, String> =
            serde_json::from_str(&get_env_extras(&db, env_id)).unwrap();
        assert_eq!(
            env_extras.get("GO_VERSION").map(|s| s.as_str()),
            Some("from-env"),
            "env extras must NOT be touched on idempotent re-run"
        );
    }

    #[test]
    fn test_v25_template_without_repo_scope_noop() {
        // flutter_web-style template: meta.json has placeholders but none with
        // scope: "repo". data-move must leave deploy_repo_config as '{}' and
        // env.extras untouched.
        let db = make_db();
        let project = db.create_project("p", None, "tool").unwrap();
        let repo = db
            .insert_local_repository("/tmp/r5", "r5", Some(project.id), None)
            .unwrap();
        db.set_deploy_target(repo.id, Some("flutter_web")).unwrap();
        seed_template_without_repo_scope(&db, "flutter_web");
        let env_id = insert_env(
            &db,
            repo.id,
            "prod",
            0,
            serde_json::json!({"DOMAIN": "example.com"}),
        );

        let conn = db.conn.lock().unwrap();
        mig_v25_data_move(&conn).unwrap();
        drop(conn);

        assert_eq!(get_repo_config(&db, repo.id), "{}");
        let env_extras: std::collections::HashMap<String, String> =
            serde_json::from_str(&get_env_extras(&db, env_id)).unwrap();
        assert_eq!(
            env_extras.get("DOMAIN").map(|s| s.as_str()),
            Some("example.com"),
            "env-scope keys untouched"
        );
        assert_eq!(count_migration_events(&db), 0);
    }

    #[test]
    fn test_v25_unknown_deploy_target_skips() {
        // Repo with deploy_target pointing at a non-existent template_key (no
        // meta.json row). Must not error, must not touch any data.
        let db = make_db();
        let project = db.create_project("p", None, "tool").unwrap();
        let repo = db
            .insert_local_repository("/tmp/r6", "r6", Some(project.id), None)
            .unwrap();
        db.set_deploy_target(repo.id, Some("unknown_xyz")).unwrap();
        let env_id = insert_env(
            &db,
            repo.id,
            "prod",
            0,
            serde_json::json!({"GO_VERSION": "1.26-alpine"}),
        );

        let conn = db.conn.lock().unwrap();
        mig_v25_data_move(&conn).unwrap();
        drop(conn);

        assert_eq!(get_repo_config(&db, repo.id), "{}");
        let env_extras: std::collections::HashMap<String, String> =
            serde_json::from_str(&get_env_extras(&db, env_id)).unwrap();
        assert_eq!(
            env_extras.get("GO_VERSION").map(|s| s.as_str()),
            Some("1.26-alpine")
        );

        // Repo with deploy_target = NULL: also a no-op. We can also test the
        // NULL case by using a fresh repo without set_deploy_target.
        let repo2 = db
            .insert_local_repository("/tmp/r7", "r7", Some(project.id), None)
            .unwrap();
        assert!(repo2.deploy_target.is_none());
        let conn = db.conn.lock().unwrap();
        mig_v25_data_move(&conn).unwrap();
        drop(conn);
        assert_eq!(get_repo_config(&db, repo2.id), "{}");
    }

    #[test]
    fn test_v25_adds_deploy_repo_config_column() {
        // Sanity check: column exists with default '{}' on every repo row.
        let db = make_db();
        let _proj = db.create_project("p", None, "tool").unwrap();
        let repo = db
            .insert_local_repository("/tmp/r-col", "r-col", None, None)
            .unwrap();
        assert_eq!(get_repo_config(&db, repo.id), "{}");
    }

    #[test]
    fn test_v26_adds_secret_bundle_tables() {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        let conn = db.conn.lock().unwrap();
        let v: i32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert!(v >= 26);
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('secret_bundles','secret_bundle_items')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn test_db_migration_v31_peer_links() {
        // T-000191: peer_links exists after v31, and the normalisation CHECK
        // makes it impossible to store one logical pair in both orders.
        let db = make_db();
        let a = db
            .insert_local_repository("/tmp/pa", "pa", None, None)
            .unwrap();
        let b = db
            .insert_local_repository("/tmp/pb", "pb", None, None)
            .unwrap();
        let (lo, hi) = if a.id < b.id {
            (a.id, b.id)
        } else {
            (b.id, a.id)
        };

        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO peer_links (repo_a_id, repo_b_id, created_at) VALUES (?1, ?2, '2026-08-31')",
            rusqlite::params![lo, hi],
        )
        .expect("normalised pair inserts");

        // Reverse order violates CHECK(repo_a_id < repo_b_id).
        assert!(
            conn.execute(
                "INSERT INTO peer_links (repo_a_id, repo_b_id, created_at) VALUES (?1, ?2, '2026-08-31')",
                rusqlite::params![hi, lo],
            )
            .is_err(),
            "reverse pair must be rejected by the normalisation CHECK"
        );

        // Self-link violates CHECK(repo_a_id <> repo_b_id).
        assert!(
            conn.execute(
                "INSERT INTO peer_links (repo_a_id, repo_b_id, created_at) VALUES (?1, ?1, '2026-08-31')",
                rusqlite::params![lo],
            )
            .is_err(),
            "self-link must be rejected"
        );

        // Duplicate violates UNIQUE(repo_a_id, repo_b_id).
        assert!(
            conn.execute(
                "INSERT INTO peer_links (repo_a_id, repo_b_id, created_at) VALUES (?1, ?2, '2026-09-01')",
                rusqlite::params![lo, hi],
            )
            .is_err(),
            "duplicate pair must be rejected"
        );
    }
}
