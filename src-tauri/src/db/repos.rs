// T-000094: repository CRUD + upsert with rename detection + repo_renames.
// Moved from db.rs.

use super::projects::{center_error, project_type, require_center_owner};
use super::*;
use std::collections::HashMap;
use std::path::Path;

fn hash_rows(
    conn: &rusqlite::Connection,
    queries: &[&str],
    hasher: &mut impl std::hash::Hasher,
) -> SqlResult<()> {
    use std::hash::Hash;
    for sql in queries {
        let mut stmt = conn.prepare(sql)?;
        let columns = stmt.column_count();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            for column in 0..columns {
                format!("{:?}", row.get_ref(column)?).hash(hasher);
            }
        }
        sql.hash(hasher);
    }
    Ok(())
}

impl AppDb {
    /// Changes whenever anything a background pass of `repo_id` publishes about
    /// projects does. Of the other repositories only what links them counts:
    /// their status and import journal move with their own passes, and one busy
    /// repository would keep the whole portfolio awake (T-000347).
    pub fn background_fingerprint(&self, repo_id: i64) -> SqlResult<u64> {
        use std::hash::{Hash, Hasher};
        let conn = self.conn.lock().unwrap();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        hash_rows(
            &conn,
            &[
                "SELECT * FROM projects ORDER BY id",
                "SELECT id, project_id, github_name, github_id, role, description, language,
                    local_path, autocommit_branch, codex_source_path, shared_mode,
                    shared_role, share_specs, rule_proposals_mode
             FROM repositories ORDER BY id",
                "SELECT * FROM peer_links ORDER BY repo_a_id, repo_b_id",
                "SELECT * FROM project_microservices ORDER BY 1, 2",
                "SELECT key, value FROM settings WHERE key IN ('github_login', 'shared_admin_verified') ORDER BY key",
            ],
            &mut hasher,
        )?;
        conn.query_row(
            "SELECT shared_status, shared_import FROM repositories WHERE id = ?1",
            [repo_id],
            |row| {
                for column in 0..2 {
                    format!("{:?}", row.get_ref(column)?).hash(&mut hasher);
                }
                Ok(())
            },
        )?;
        Ok(hasher.finish())
    }

    /// Changes whenever the texts a project sync renders into repositories do,
    /// or the state of their proposals (T-000347).
    pub fn rules_fingerprint(&self) -> SqlResult<u64> {
        let conn = self.conn.lock().unwrap();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        hash_rows(
            &conn,
            &[
                "SELECT * FROM templates ORDER BY 1",
                "SELECT * FROM rule_conflicts ORDER BY 1",
                "SELECT * FROM rule_proposals ORDER BY 1, 2",
                "SELECT * FROM rule_acceptances ORDER BY 1, 2, 3, 4",
                "SELECT key, value FROM settings WHERE key IN ('language', 'rule_fork_canon') ORDER BY key",
            ],
            &mut hasher,
        )?;
        Ok(std::hash::Hasher::finish(&hasher))
    }

    // ── Repositories ──────────────────────────────────────────────────────────

    /// Test-only wrapper returning `Repository` directly. Converts Ambiguous into
    /// an error — production code must use `upsert_repository_with_outcome` and
    /// handle Ambiguous via the merge dialog flow.
    #[cfg(test)]
    pub fn upsert_repository(
        &self,
        github_name: &str,
        github_url: Option<&str>,
        description: Option<&str>,
        language: Option<&str>,
        last_pushed_at: Option<&str>,
        github_id: Option<i64>,
    ) -> SqlResult<Repository> {
        match self.upsert_repository_with_outcome(
            github_name,
            github_url,
            description,
            language,
            last_pushed_at,
            github_id,
        )? {
            UpsertRepoOutcome::Inserted { repo } => Ok(repo),
            UpsertRepoOutcome::Merged { repo, .. } => Ok(repo),
            UpsertRepoOutcome::Ambiguous { .. } => Err(rusqlite::Error::InvalidQuery),
        }
    }

    /// Test-only: rewrite a freshly created repository row onto a
    /// process-unique id and return it. Sync fixtures build their own
    /// `:memory:` store, so every repo would otherwise land on `id = 1` —
    /// and every id-keyed process registry (`specs_policy_guard`, the
    /// probe/net slots) would serialize the whole parallel test binary on
    /// one mutex, with probe tests additionally parked *inside* the guard.
    /// Call right after the insert, before any dependent rows exist; the
    /// 1000-id stride leaves room for the fixture's later auto-assigned ids.
    #[cfg(test)]
    pub fn bump_repo_id(&self, old_id: i64) -> i64 {
        static NEXT: std::sync::atomic::AtomicI64 =
            std::sync::atomic::AtomicI64::new(1_000_000_000);
        let new_id = NEXT.fetch_add(1_000, std::sync::atomic::Ordering::Relaxed);
        self.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE repositories SET id = ?1 WHERE id = ?2",
                rusqlite::params![new_id, old_id],
            )
            .unwrap();
        new_id
    }

    pub fn upsert_repository_with_outcome(
        &self,
        github_name: &str,
        github_url: Option<&str>,
        description: Option<&str>,
        language: Option<&str>,
        last_pushed_at: Option<&str>,
        github_id: Option<i64>,
    ) -> SqlResult<UpsertRepoOutcome> {
        let conn = self.conn.lock().unwrap();

        // If github_id provided, try to find existing repo by github_id first
        if let Some(gid) = github_id {
            let existing: SqlResult<(i64, String)> = conn.query_row(
                "SELECT id, github_name FROM repositories WHERE github_id = ?1",
                rusqlite::params![gid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            );
            if let Ok((existing_id, existing_name)) = existing {
                // Found by github_id — update it (handles renames)
                if existing_name != github_name {
                    // F-033: log rename to repo_renames so sync-preamble can rename
                    // counterparty-side folders (client-requirements/<X>, etc.) on fs.
                    // Canonical = last segment after '/' for GitHub names.
                    let old_canonical = existing_name.rsplit('/').next().unwrap_or("").to_string();
                    let new_canonical = github_name.rsplit('/').next().unwrap_or("").to_string();
                    if !old_canonical.is_empty()
                        && !new_canonical.is_empty()
                        && old_canonical != new_canonical
                    {
                        conn.execute(
                            "INSERT INTO repo_renames (repository_id, old_canonical, new_canonical)
                             VALUES (?1, ?2, ?3)",
                            rusqlite::params![existing_id, old_canonical, new_canonical],
                        )?;
                    }
                    conn.execute(
                        "UPDATE repositories SET github_name = ?1, github_url = ?2, description = ?3,
                            language = ?4, last_pushed_at = ?5, github_id = ?6, updated_at = CURRENT_TIMESTAMP
                         WHERE id = ?7",
                        rusqlite::params![github_name, github_url, description, language, last_pushed_at, gid, existing_id],
                    )?;
                } else {
                    conn.execute(
                        "UPDATE repositories SET github_url = ?1, description = ?2, language = ?3,
                            last_pushed_at = ?4, github_id = ?5, updated_at = CURRENT_TIMESTAMP
                         WHERE id = ?6",
                        rusqlite::params![
                            github_url,
                            description,
                            language,
                            last_pushed_at,
                            gid,
                            existing_id
                        ],
                    )?;
                }
                let repo = conn.query_row(
                    "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target
                     FROM repositories WHERE id = ?1",
                    rusqlite::params![existing_id],
                    row_to_repo,
                )?;
                return Ok(UpsertRepoOutcome::Inserted { repo });
            }
        }

        // B-007: try to merge with local-only record(s) whose local_path basename
        // matches the github repo name (case-insensitive).
        let repo_basename = github_name.rsplit('/').next().unwrap_or(github_name);
        let mut stmt = conn.prepare(
            "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target
             FROM repositories
             WHERE github_name IS NULL AND github_id IS NULL AND local_path IS NOT NULL",
        )?;
        let rows = stmt.query_map([], row_to_repo)?;
        let mut matches: Vec<Repository> = Vec::new();
        for row in rows {
            let repo = row?;
            if let Some(ref path) = repo.local_path {
                if let Some(name) = Path::new(path).file_name().and_then(|n| n.to_str()) {
                    if name.eq_ignore_ascii_case(repo_basename) {
                        matches.push(repo);
                    }
                }
            }
        }
        drop(stmt);

        match matches.len() {
            0 => {
                // Normal upsert by github_name. F-025: new repos go to end of unassigned group.
                let max_order: i64 = conn
                    .query_row(
                        "SELECT COALESCE(MAX(sort_order), 0) FROM repositories WHERE project_id IS NULL",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap_or(0);
                let new_order = max_order + 10;
                conn.execute(
                    "INSERT INTO repositories (github_name, github_url, description, language, last_pushed_at, github_id, sort_order)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(github_name) DO UPDATE SET
                        github_url = excluded.github_url,
                        description = excluded.description,
                        language = excluded.language,
                        last_pushed_at = excluded.last_pushed_at,
                        github_id = COALESCE(excluded.github_id, repositories.github_id),
                        updated_at = CURRENT_TIMESTAMP",
                    rusqlite::params![github_name, github_url, description, language, last_pushed_at, github_id, new_order],
                )?;
                let repo = conn.query_row(
                    "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target
                     FROM repositories WHERE github_name = ?1",
                    rusqlite::params![github_name],
                    row_to_repo,
                )?;
                Ok(UpsertRepoOutcome::Inserted { repo })
            }
            1 => {
                let local = &matches[0];
                let local_id = local.id;
                let local_path = local.local_path.clone().unwrap_or_default();
                conn.execute(
                    "UPDATE repositories SET
                        github_name = ?1, github_url = ?2, description = ?3,
                        language = ?4, last_pushed_at = ?5, github_id = ?6,
                        updated_at = CURRENT_TIMESTAMP
                     WHERE id = ?7",
                    rusqlite::params![
                        github_name,
                        github_url,
                        description,
                        language,
                        last_pushed_at,
                        github_id,
                        local_id
                    ],
                )?;
                let repo = conn.query_row(
                    "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target
                     FROM repositories WHERE id = ?1",
                    rusqlite::params![local_id],
                    row_to_repo,
                )?;
                Ok(UpsertRepoOutcome::Merged {
                    repo,
                    merged_with_local_id: local_id,
                    local_path,
                })
            }
            _ => Ok(UpsertRepoOutcome::Ambiguous {
                github_name: github_name.to_string(),
                github_url: github_url.map(String::from),
                description: description.map(String::from),
                language: language.map(String::from),
                last_pushed_at: last_pushed_at.map(String::from),
                github_id,
                candidates: matches,
            }),
        }
    }

    /// Merge a GitHub repo into a specific local-only record (user picked from ambiguous dialog).
    pub fn resolve_merge_with_local(
        &self,
        local_id: i64,
        github_name: &str,
        github_url: Option<&str>,
        description: Option<&str>,
        language: Option<&str>,
        last_pushed_at: Option<&str>,
        github_id: Option<i64>,
    ) -> SqlResult<Repository> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE repositories SET
                github_name = ?1, github_url = ?2, description = ?3,
                language = ?4, last_pushed_at = ?5, github_id = ?6,
                updated_at = CURRENT_TIMESTAMP
             WHERE id = ?7",
            rusqlite::params![
                github_name,
                github_url,
                description,
                language,
                last_pushed_at,
                github_id,
                local_id
            ],
        )?;
        conn.query_row(
            "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target
             FROM repositories WHERE id = ?1",
            rusqlite::params![local_id],
            row_to_repo,
        )
    }

    /// Force-insert a GitHub repo, bypassing local-only basename dedup
    /// (user chose "create new entry" in the ambiguous dialog).
    pub fn force_insert_github_repo(
        &self,
        github_name: &str,
        github_url: Option<&str>,
        description: Option<&str>,
        language: Option<&str>,
        last_pushed_at: Option<&str>,
        github_id: Option<i64>,
    ) -> SqlResult<Repository> {
        let conn = self.conn.lock().unwrap();
        // F-025: same placement rule as upsert_repository_with_outcome.
        let max_order: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(sort_order), 0) FROM repositories WHERE project_id IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let new_order = max_order + 10;
        conn.execute(
            "INSERT INTO repositories (github_name, github_url, description, language, last_pushed_at, github_id, sort_order)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(github_name) DO UPDATE SET
                github_url = excluded.github_url,
                description = excluded.description,
                language = excluded.language,
                last_pushed_at = excluded.last_pushed_at,
                github_id = COALESCE(excluded.github_id, repositories.github_id),
                updated_at = CURRENT_TIMESTAMP",
            rusqlite::params![github_name, github_url, description, language, last_pushed_at, github_id, new_order],
        )?;
        conn.query_row(
            "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target
             FROM repositories WHERE github_name = ?1",
            rusqlite::params![github_name],
            row_to_repo,
        )
    }

    /// Insert a local-only repository (no GitHub association).
    /// `display_name` is stored in `description` column and serves as the UI title
    /// (since `github_name` is NULL). This is a semantic overload of `description`:
    /// for GitHub-imported repos it holds the GitHub description; for local repos
    /// it holds the human-readable folder name the user typed.
    pub fn insert_local_repository(
        &self,
        local_path: &str,
        display_name: &str,
        project_id: Option<i64>,
        role: Option<&str>,
    ) -> SqlResult<Repository> {
        let conn = self.conn.lock().unwrap();
        let role = Self::center_destination_role(&conn, project_id, role, None)?;
        // F-025: new repo goes to the end of its project group — sort_order = MAX + 10.
        let max_order: i64 = if let Some(pid) = project_id {
            conn.query_row(
                "SELECT COALESCE(MAX(sort_order), 0) FROM repositories WHERE project_id = ?1",
                rusqlite::params![pid],
                |row| row.get(0),
            )
            .unwrap_or(0)
        } else {
            conn.query_row(
                "SELECT COALESCE(MAX(sort_order), 0) FROM repositories WHERE project_id IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0)
        };
        let new_order = max_order + 10;
        conn.execute(
            "INSERT INTO repositories
                (github_name, github_url, project_id, role, description, local_path, sort_order)
             VALUES (NULL, NULL, ?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![project_id, role, display_name, local_path, new_order],
        )?;
        let id = conn.last_insert_rowid();
        conn.query_row(
            "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target
             FROM repositories WHERE id = ?1",
            rusqlite::params![id],
            row_to_repo,
        )
    }

    // ── F-025 Manual ordering (repos) ─────────────────────────────────────────

    /// Move a repo one slot up or down within its project group, with wrap-around.
    pub fn reorder_repo(&self, repo_id: i64, direction: &str) -> SqlResult<()> {
        let conn = self.conn.lock().unwrap();
        let (project_id, current): (Option<i64>, i64) = conn.query_row(
            "SELECT project_id, sort_order FROM repositories WHERE id = ?1",
            rusqlite::params![repo_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let (neighbor_sql, wrap_agg_sql) = match direction {
            "up" => (
                "SELECT id, sort_order FROM repositories
                 WHERE sort_order < ?1 AND (project_id IS ?2 OR (project_id IS NULL AND ?2 IS NULL))
                 ORDER BY sort_order DESC LIMIT 1",
                "SELECT COALESCE(MAX(sort_order), 0) FROM repositories
                 WHERE (project_id IS ?1 OR (project_id IS NULL AND ?1 IS NULL))",
            ),
            "down" => (
                "SELECT id, sort_order FROM repositories
                 WHERE sort_order > ?1 AND (project_id IS ?2 OR (project_id IS NULL AND ?2 IS NULL))
                 ORDER BY sort_order ASC LIMIT 1",
                "SELECT COALESCE(MIN(sort_order), 0) FROM repositories
                 WHERE (project_id IS ?1 OR (project_id IS NULL AND ?1 IS NULL))",
            ),
            _ => return Err(rusqlite::Error::InvalidQuery),
        };
        let neighbor: SqlResult<(i64, i64)> = conn.query_row(
            neighbor_sql,
            rusqlite::params![current, project_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        );
        if let Ok((nid, nord)) = neighbor {
            conn.execute(
                "UPDATE repositories SET sort_order = ?1 WHERE id = ?2",
                rusqlite::params![nord, repo_id],
            )?;
            conn.execute(
                "UPDATE repositories SET sort_order = ?1 WHERE id = ?2",
                rusqlite::params![current, nid],
            )?;
        } else {
            // wrap-around: move to opposite end of group
            let edge: i64 = conn.query_row(wrap_agg_sql, rusqlite::params![project_id], |row| {
                row.get(0)
            })?;
            let new_order = if direction == "up" {
                edge + 10
            } else {
                edge - 10
            };
            conn.execute(
                "UPDATE repositories SET sort_order = ?1 WHERE id = ?2",
                rusqlite::params![new_order, repo_id],
            )?;
        }
        Ok(())
    }

    /// Re-number a list of repo ids within a project to 10, 20, 30, ... (always-rebalance strategy).
    /// Used on D&D drop within a group. Single query via CASE expression = atomic.
    pub fn rebalance_repo_group(&self, ordered_ids: &[i64]) -> SqlResult<()> {
        if ordered_ids.is_empty() {
            return Ok(());
        }
        let mut sql = String::from("UPDATE repositories SET sort_order = CASE id");
        let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        for (i, id) in ordered_ids.iter().enumerate() {
            sql.push_str(&format!(" WHEN ?{} THEN ?{}", i * 2 + 1, i * 2 + 2));
            params.push(Box::new(*id));
            params.push(Box::new(((i as i64) + 1) * 10));
        }
        sql.push_str(" END WHERE id IN (");
        for (i, _) in ordered_ids.iter().enumerate() {
            if i > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&format!("?{}", ordered_ids.len() * 2 + i + 1));
        }
        sql.push(')');
        for id in ordered_ids {
            params.push(Box::new(*id));
        }
        let conn = self.conn.lock().unwrap();
        let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
        conn.execute(&sql, refs.as_slice())?;
        Ok(())
    }

    pub fn assign_repository(
        &self,
        id: i64,
        project_id: Option<i64>,
        role: Option<&str>,
    ) -> SqlResult<Repository> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        // F-025: cross-project move places repo at the end of the new group (MAX + 10).
        // Preserves intra-group order for stayers; moved repo lands at bottom of target.
        let (current_pid, current_role): (Option<i64>, Option<String>) = tx.query_row(
            "SELECT project_id, role FROM repositories WHERE id = ?1",
            rusqlite::params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if current_role.as_deref() == Some(CENTER)
            && (current_pid != project_id || role != Some(CENTER))
        {
            return Err(center_error("center.member_locked"));
        }
        let role = Self::center_destination_role(&tx, project_id, role, Some(id))?;
        if role == Some(CENTER) && current_pid != project_id {
            require_center_owner(&tx, id)?;
            if let (Some(source_id), Some(target_id)) = (current_pid, project_id) {
                Self::require_center_move_without_vertical_links(
                    &tx,
                    source_id,
                    id,
                    current_role.as_deref(),
                )?;
                Self::move_center_anchor(&tx, source_id, target_id, id)?;
            }
        }
        let group_changed = current_pid != project_id;
        if group_changed {
            let max_order: i64 = if let Some(pid) = project_id {
                conn.query_row(
                    "SELECT COALESCE(MAX(sort_order), 0) FROM repositories WHERE project_id = ?1",
                    rusqlite::params![pid],
                    |row| row.get(0),
                )
                .unwrap_or(0)
            } else {
                conn.query_row(
                    "SELECT COALESCE(MAX(sort_order), 0) FROM repositories WHERE project_id IS NULL",
                    [],
                    |row| row.get(0),
                )
                .unwrap_or(0)
            };
            let new_order = max_order + 10;
            tx.execute(
                "UPDATE repositories SET project_id = ?1, role = ?2, sort_order = ?3, updated_at = CURRENT_TIMESTAMP WHERE id = ?4",
                rusqlite::params![project_id, role, new_order, id],
            )?;
        } else {
            tx.execute(
                "UPDATE repositories SET project_id = ?1, role = ?2, updated_at = CURRENT_TIMESTAMP WHERE id = ?3",
                rusqlite::params![project_id, role, id],
            )?;
        }
        let updated = tx.query_row(
            "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target
             FROM repositories WHERE id = ?1",
            rusqlite::params![id],
            row_to_repo,
        )?;
        tx.commit()?;
        Ok(updated)
    }

    fn center_destination_role<'a>(
        conn: &Connection,
        project_id: Option<i64>,
        role: Option<&'a str>,
        repo_id: Option<i64>,
    ) -> SqlResult<Option<&'a str>> {
        if let Some(project_id) = project_id {
            if project_type(conn, project_id)? == CENTER {
                let occupied = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM repositories WHERE project_id = ?1 AND id IS NOT ?2)",
                    rusqlite::params![project_id, repo_id],
                    |r| r.get::<_, bool>(0),
                )?;
                if occupied {
                    return Err(center_error("center.slot_occupied"));
                }
                return Ok(Some(CENTER));
            }
        }
        if role == Some(CENTER) {
            return Err(center_error("center.invalid_role"));
        }
        Ok(role)
    }

    fn require_center_move_without_vertical_links(
        conn: &Connection,
        project_id: i64,
        repo_id: i64,
        role: Option<&str>,
    ) -> SqlResult<()> {
        let linked: bool = match role {
            Some("server" | "admin_client") => {
                let is_server = role == Some("server");
                conn.query_row(
                    "SELECT (?2 AND EXISTS (
                        SELECT 1 FROM repositories WHERE project_id = ?1 AND id != ?3
                          AND role IN ('client','test_client','admin_client')
                     )) OR EXISTS (
                        SELECT 1 FROM project_microservices pm JOIN projects target
                          ON target.id = pm.microservice_project_id
                        WHERE (pm.project_id = ?1 OR pm.microservice_project_id = ?1)
                          AND (?2 OR target.project_type = 'codex')
                     )",
                    rusqlite::params![project_id, is_server, repo_id],
                    |r| r.get(0),
                )?
            }
            Some("client" | "test_client") => conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM repositories
                                WHERE project_id = ?1 AND role = 'server')",
                [project_id],
                |r| r.get(0),
            )?,
            _ => false,
        };
        if linked {
            return Err(center_error("center.vertical_link"));
        }
        Ok(())
    }

    pub fn list_repos_by_project(&self, project_id: Option<i64>) -> SqlResult<Vec<Repository>> {
        let conn = self.conn.lock().unwrap();
        // F-025: ORDER BY sort_order (user manual), github_name as tie-breaker.
        let sql = if project_id.is_some() {
            "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target
             FROM repositories WHERE project_id = ?1 ORDER BY sort_order ASC, github_name ASC"
        } else {
            "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target
             FROM repositories WHERE project_id IS NULL ORDER BY sort_order ASC, github_name ASC"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = if let Some(pid) = project_id {
            stmt.query_map(rusqlite::params![pid], row_to_repo)?
                .collect::<SqlResult<Vec<Repository>>>()?
        } else {
            stmt.query_map([], row_to_repo)?
                .collect::<SqlResult<Vec<Repository>>>()?
        };
        Ok(rows)
    }

    pub fn list_all_repos(&self) -> SqlResult<Vec<Repository>> {
        let conn = self.conn.lock().unwrap();
        // F-025: ORDER BY sort_order per project_id grouping, then github_name.
        let mut stmt = conn.prepare(
            "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target
             FROM repositories ORDER BY sort_order ASC, github_name ASC",
        )?;
        let rows = stmt.query_map([], row_to_repo)?;
        rows.collect()
    }

    pub fn get_repository(&self, id: i64) -> SqlResult<Repository> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target
             FROM repositories WHERE id = ?1",
            rusqlite::params![id],
            row_to_repo,
        )
    }

    pub fn get_repository_by_name(&self, github_name: &str) -> SqlResult<Repository> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target
             FROM repositories WHERE github_name = ?1",
            rusqlite::params![github_name],
            row_to_repo,
        )
    }

    pub fn delete_repository(&self, id: i64) -> SqlResult<()> {
        let conn = self.conn.lock().unwrap();
        if conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM repositories WHERE id = ?1 AND role = 'center')",
            [id],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(center_error("center.member_locked"));
        }
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM repositories WHERE id = ?1",
            rusqlite::params![id],
        )?;
        tx.execute(
            "DELETE FROM settings WHERE key GLOB ?1 OR key GLOB ?2 OR key GLOB ?3
                OR key GLOB ?4 OR key GLOB ?5 OR key GLOB ?6 OR key GLOB ?7
                OR key GLOB ?8 OR key GLOB ?9",
            [
                format!("inoutbox_peers/v1/{id}/*"),
                format!("inoutbox_peers/v1/*/{id}"),
                format!("inoutbox_reply/v1/{id}/*"),
                format!("inoutbox_reply/v1/*/{id}/*"),
                format!("inoutbox_seen/{id}/*"),
                format!("inoutbox_pair/v1/{id}/*"),
                format!("inoutbox_pair/v1/*/{id}/*"),
                format!("inoutbox_replica/{id}/*"),
                format!("inoutbox_replica/*/{id}/*"),
            ],
        )?;
        tx.commit()
    }

    pub fn set_repo_local_path(&self, id: i64, local_path: Option<&str>) -> SqlResult<Repository> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE repositories SET local_path = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
            rusqlite::params![local_path, id],
        )?;
        conn.query_row(
            "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target FROM repositories WHERE id = ?1",
            rusqlite::params![id],
            row_to_repo,
        )
    }

    /// F-000045: bind `local_path` to a repo that has no folder yet, never
    /// overwriting an existing binding. The read-modify-write runs inside one
    /// transaction, so a concurrent attach wins and this call returns
    /// `Ok(None)`. `Ok(None)` also covers a repo id that does not exist.
    /// An empty-string `local_path` counts as unset and is replaced.
    pub fn bind_repo_local_path_if_unset(
        &self,
        id: i64,
        local_path: &str,
    ) -> SqlResult<Option<Repository>> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        let existing: Option<String> = match tx.query_row(
            "SELECT local_path FROM repositories WHERE id = ?1",
            rusqlite::params![id],
            |row| row.get(0),
        ) {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(e),
        };
        if existing.as_deref().map_or(false, |p| !p.is_empty()) {
            // A folder is already bound — never overwrite it.
            return Ok(None);
        }
        tx.execute(
            "UPDATE repositories SET local_path = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
            rusqlite::params![local_path, id],
        )?;
        // F-000045 review: the final SELECT runs through the transaction and
        // precedes the commit — with a post-commit read a failing query would
        // leave the path bound while the caller reports CloneAttachFailed.
        let repo = tx.query_row(
            "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target FROM repositories WHERE id = ?1",
            rusqlite::params![id],
            row_to_repo,
        )?;
        tx.commit()?;
        Ok(Some(repo))
    }

    /// Update a repo's `description`. For local-only repos this also drives
    /// `canonical_folder_name()` (used as cross-repo sync subfolder name), so
    /// changes get logged to `repo_renames` for downstream sync-preamble replay.
    /// For GitHub-tracked repos the canonical comes from `github_name` and is
    /// unaffected by description, so no rename event is written even if description changes.
    pub fn update_repo_description(&self, id: i64, new_description: &str) -> SqlResult<Repository> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;

        // Read current repo state (including github_id to know if local-only)
        let old_repo: Repository = tx.query_row(
            "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target FROM repositories WHERE id = ?1",
            rusqlite::params![id],
            row_to_repo,
        )?;
        let old_canonical = old_repo.canonical_folder_name();

        tx.execute(
            "UPDATE repositories SET description = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
            rusqlite::params![new_description, id],
        )?;

        // Build a hypothetical new state to compute new canonical without re-querying
        let new_repo = Repository {
            description: Some(new_description.to_string()),
            ..old_repo.clone()
        };
        let new_canonical = new_repo.canonical_folder_name();

        if old_canonical != new_canonical {
            tx.execute(
                "INSERT INTO repo_renames (repository_id, old_canonical, new_canonical, renamed_at) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![id, old_canonical, new_canonical, chrono::Utc::now().to_rfc3339()],
            )?;
        }

        tx.commit()?;

        conn.query_row(
            "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target FROM repositories WHERE id = ?1",
            rusqlite::params![id],
            row_to_repo,
        )
    }

    // ── Rename log (F-033) ────────────────────────────────────────────────────

    pub fn list_renames_for_repo(&self, repo_id: i64) -> SqlResult<Vec<RepoRename>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, repository_id, old_canonical, new_canonical, renamed_at
             FROM repo_renames WHERE repository_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(rusqlite::params![repo_id], |row| {
            Ok(RepoRename {
                id: row.get(0)?,
                repository_id: row.get(1)?,
                old_canonical: row.get(2)?,
                new_canonical: row.get(3)?,
                renamed_at: row.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_all_renames(&self) -> SqlResult<Vec<RepoRename>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, repository_id, old_canonical, new_canonical, renamed_at
             FROM repo_renames ORDER BY renamed_at DESC, id DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(RepoRename {
                id: row.get(0)?,
                repository_id: row.get(1)?,
                old_canonical: row.get(2)?,
                new_canonical: row.get(3)?,
                renamed_at: row.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ── T-000103: repo-wide deploy config (placeholder values for repo-scope
    // keys like GO_VERSION that render a single Dockerfile per repo). ──────────

    /// Read `repositories.deploy_repo_config` JSON for a repo and parse into
    /// a HashMap. On parse error or missing row → empty map (don't crash).
    pub fn get_repo_deploy_config(&self, repo_id: i64) -> SqlResult<HashMap<String, String>> {
        let conn = self.conn.lock().unwrap();
        let json_str: String = match conn.query_row(
            "SELECT deploy_repo_config FROM repositories WHERE id = ?1",
            rusqlite::params![repo_id],
            |row| row.get::<_, String>(0),
        ) {
            Ok(s) => s,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(HashMap::new()),
            Err(e) => return Err(e),
        };
        Ok(serde_json::from_str(&json_str).unwrap_or_default())
    }

    /// Serialize `config` to JSON and write to `repositories.deploy_repo_config`.
    pub fn set_repo_deploy_config(
        &self,
        repo_id: i64,
        config: &HashMap<String, String>,
    ) -> SqlResult<()> {
        let json = serde_json::to_string(config).unwrap_or_else(|_| "{}".to_string());
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE repositories SET deploy_repo_config = ?1, updated_at = CURRENT_TIMESTAMP
             WHERE id = ?2",
            rusqlite::params![json, repo_id],
        )?;
        Ok(())
    }

    // ── T-000137: per-repo auto-commit target branch ──────────────────────────
    // Foundation for v1.7.0 auto-commit; command wiring lands in a later task.

    /// Read the per-repo auto-commit target branch (T-000137). Empty/None = auto-commit off.
    #[allow(dead_code)]
    pub fn get_autocommit_branch(&self, repo_id: i64) -> SqlResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        match conn.query_row(
            "SELECT autocommit_branch FROM repositories WHERE id = ?1",
            rusqlite::params![repo_id],
            |row| row.get::<_, Option<String>>(0),
        ) {
            Ok(v) => Ok(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Set/clear the per-repo auto-commit target branch. Pass None or "" to disable.
    #[allow(dead_code)]
    pub fn set_autocommit_branch(&self, repo_id: i64, branch: Option<&str>) -> SqlResult<()> {
        let normalized = branch.map(|s| s.trim()).filter(|s| !s.is_empty());
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE repositories SET autocommit_branch = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
            rusqlite::params![normalized, repo_id],
        )?;
        Ok(())
    }

    // ── T-000216: contributor-mode (shared repo) state ────────────────────────
    // Storage only; the sync that fills and reads it lands in later tasks.

    fn row_to_shared_state(row: &rusqlite::Row) -> SqlResult<RepoSharedState> {
        Ok(RepoSharedState {
            repo_id: row.get(0)?,
            shared_mode: row.get::<_, i64>(1)? != 0,
            shared_role: row.get(2)?,
            shared_status: row.get(3)?,
            shared_status_detail: status_detail_of(row.get::<_, Option<String>>(4)?.as_deref()),
            // T-000243: the column is NOT NULL DEFAULT 1 (v35).
            share_specs: row.get::<_, i64>(5)? != 0,
            // T-000264: NOT NULL DEFAULT 'auto' (v38).
            rule_proposals_mode: row.get(6)?,
            public_hold: false,
        })
    }

    /// Shared-mode state of one repo. A missing repo yields the "not shared" state.
    pub fn get_shared_state(&self, repo_id: i64) -> SqlResult<RepoSharedState> {
        let conn = self.conn.lock().unwrap();
        match conn.query_row(
            "SELECT id, shared_mode, shared_role, shared_status, shared_import, share_specs, rule_proposals_mode
             FROM repositories WHERE id = ?1",
            rusqlite::params![repo_id],
            Self::row_to_shared_state,
        ) {
            Ok(v) => Ok(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(RepoSharedState {
                repo_id,
                shared_mode: false,
                shared_role: None,
                shared_status: None,
                shared_status_detail: None,
                // T-000243: the default policy is share; UI pre-configuration
                // reads this getter, not `list_shared_states`.
                share_specs: true,
                rule_proposals_mode: "auto".to_string(),
                public_hold: false,
            }),
            Err(e) => Err(e),
        }
    }

    /// State of every repo that takes part in shared mode in any way.
    pub fn list_shared_states(&self) -> SqlResult<Vec<RepoSharedState>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, shared_mode, shared_role, shared_status, shared_import, share_specs, rule_proposals_mode FROM repositories
             WHERE shared_mode = 1 OR shared_role IS NOT NULL OR shared_status IS NOT NULL
             ORDER BY id",
        )?;
        let rows = stmt.query_map([], Self::row_to_shared_state)?;
        rows.collect()
    }

    /// Owner's shared-mode switch.
    #[allow(dead_code)]
    pub fn set_shared_mode(&self, repo_id: i64, on: bool) -> SqlResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE repositories SET shared_mode = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
            rusqlite::params![on as i64, repo_id],
        )?;
        Ok(())
    }

    /// T-000243: the per-repo `share_specs` switch — whether `docs/superpowers/`
    /// travels in shared mode. Lives on the row itself, independent of
    /// `shared_mode` (settable before sharing is enabled, survives its toggles).
    pub fn set_repo_share_specs(&self, repo_id: i64, on: bool) -> SqlResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE repositories SET share_specs = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
            rusqlite::params![on as i64, repo_id],
        )?;
        Ok(())
    }

    /// T-000264: the per-repo `rule_proposals_mode` switch — who decides rule
    /// proposals. Same storage nature as `share_specs`: local, on the row,
    /// independent of `shared_mode`. Validated by the column CHECK ('auto'|'manual').
    pub fn set_repo_rule_proposals_mode(&self, repo_id: i64, mode: &str) -> SqlResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE repositories SET rule_proposals_mode = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
            rusqlite::params![mode, repo_id],
        )?;
        Ok(())
    }

    /// Cache the derived role ("main" | "contributor" | "pending"); None clears it.
    /// An unknown role is rejected by the column CHECK.
    #[allow(dead_code)]
    pub fn set_shared_role(&self, repo_id: i64, role: Option<&str>) -> SqlResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE repositories SET shared_role = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
            rusqlite::params![role, repo_id],
        )?;
        Ok(())
    }

    /// Set/clear the shared-mode status code. Empty string is stored as NULL.
    /// The status detail (see `set_shared_status_with_detail`) is cleared with
    /// the code: a detail never outlives the status it explains.
    #[allow(dead_code)]
    pub fn set_shared_status(&self, repo_id: i64, status: Option<&str>) -> SqlResult<()> {
        self.set_shared_status_with_detail(repo_id, status, None)
    }

    /// Set the status code together with its detail (T-000223). The detail is
    /// kept in `shared_import` JSON (`status_detail`); `None`, or a cleared
    /// status, removes it. Formats, by status:
    /// * `needs_manual_merge`: `{"branch":"dev","current":true}`;
    /// * the others: the plain reason / message text (`shared_untrusted`,
    ///   `push_rejected`, ...).
    pub fn set_shared_status_with_detail(
        &self,
        repo_id: i64,
        status: Option<&str>,
        detail: Option<&str>,
    ) -> SqlResult<()> {
        let normalized = status.map(|s| s.trim()).filter(|s| !s.is_empty());
        let detail = detail
            .map(|d| d.trim())
            .filter(|d| !d.is_empty() && normalized.is_some());
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE repositories SET shared_status = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
            rusqlite::params![normalized, repo_id],
        )?;
        let current: Option<String> = conn
            .query_row(
                "SELECT shared_import FROM repositories WHERE id = ?1",
                rusqlite::params![repo_id],
                |row| row.get(0),
            )
            .unwrap_or(None);
        if let Some(next) = with_status_detail(current.as_deref(), detail) {
            conn.execute(
                "UPDATE repositories SET shared_import = ?1 WHERE id = ?2",
                rusqlite::params![next, repo_id],
            )?;
        }
        Ok(())
    }

    /// JSON of the last imported blob sha per shared file, if any.
    #[allow(dead_code)]
    pub fn get_shared_import(&self, repo_id: i64) -> SqlResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        match conn.query_row(
            "SELECT shared_import FROM repositories WHERE id = ?1",
            rusqlite::params![repo_id],
            |row| row.get::<_, Option<String>>(0),
        ) {
            Ok(v) => Ok(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    }

    #[allow(dead_code)]
    pub fn set_shared_import(&self, repo_id: i64, json: Option<&str>) -> SqlResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE repositories SET shared_import = ?1 WHERE id = ?2",
            rusqlite::params![json, repo_id],
        )?;
        Ok(())
    }

    /// T-000137: repos opted into auto-commit (non-empty autocommit_branch), each
    /// paired with its target branch. Used by the post-sync auto-commit pass.
    pub fn list_autocommit_repos(&self) -> SqlResult<Vec<(Repository, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, project_id, github_name, github_url, role, description, language, last_pushed_at, added_at, updated_at, local_path, github_id, deploy_target, autocommit_branch
             FROM repositories
             WHERE autocommit_branch IS NOT NULL AND TRIM(autocommit_branch) != ''",
        )?;
        let rows = stmt.query_map([], |row| {
            let repo = Repository {
                id: row.get(0)?,
                project_id: row.get(1)?,
                github_name: row.get(2)?,
                github_url: row.get(3)?,
                role: row.get(4)?,
                description: row.get(5)?,
                language: row.get(6)?,
                last_pushed_at: row.get(7)?,
                added_at: row.get(8)?,
                updated_at: row.get(9)?,
                local_path: row.get(10)?,
                github_id: row.get(11)?,
                deploy_target: row.get(12)?,
            };
            let branch: String = row.get(13)?;
            Ok((repo, branch))
        })?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    // ── T-000165: Codex broadcast source path ─────────────────────────────────

    /// Codex source-path for a lane repo: the folder under the repo root whose
    /// contents are broadcast to consumers. NULL column → default `practices`.
    /// (v29 column, read via targeted query — not part of `Repository`/`row_to_repo`.)
    pub fn codex_source_path_for_repo(&self, repo_id: i64) -> SqlResult<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COALESCE(codex_source_path, 'practices') FROM repositories WHERE id = ?1",
            rusqlite::params![repo_id],
            |row| row.get(0),
        )
    }
}

/// `status_detail` of a `shared_import` JSON; `None` for absent / unparsable.
fn status_detail_of(import: Option<&str>) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(import?).ok()?;
    v.get("status_detail")?
        .as_str()
        .map(str::to_string)
        .filter(|d| !d.is_empty())
}

/// The `shared_import` JSON with `status_detail` set (or removed for `None`).
/// `None` when nothing has to be written: the value is already the same.
fn with_status_detail(import: Option<&str>, detail: Option<&str>) -> Option<String> {
    if status_detail_of(import).as_deref() == detail {
        return None;
    }
    let mut v: serde_json::Value = import
        .and_then(|j| serde_json::from_str(j).ok())
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    let obj = v.as_object_mut()?;
    match detail {
        Some(d) => {
            obj.insert("status_detail".into(), serde_json::Value::String(d.into()));
        }
        None => {
            obj.remove("status_detail");
        }
    }
    serde_json::to_string(&v).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn make_db() -> AppDb {
        AppDb::new(PathBuf::from(":memory:")).unwrap()
    }

    // ── Repository tests ──────────────────────────────────────────────────────

    #[test]
    fn test_upsert_repository_insert() {
        let db = make_db();
        let r = db
            .upsert_repository(
                "owner/test-repo",
                Some("https://github.com/owner/test-repo"),
                Some("A test repo"),
                Some("Rust"),
                None,
                None,
            )
            .unwrap();
        assert_eq!(r.github_name.as_deref(), Some("owner/test-repo"));
        assert_eq!(r.description.as_deref(), Some("A test repo"));
        assert_eq!(r.language.as_deref(), Some("Rust"));
    }

    #[test]
    fn test_delete_repository_cascades() {
        // Asserts FK ON DELETE CASCADE behavior at repository level.
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("test.db");
        let db = AppDb::new(path).unwrap();
        let project = db.create_project("p1", None, "tool").unwrap();
        let repo = db
            .insert_local_repository("/tmp/r1", "r1", Some(project.id), None)
            .unwrap();

        let conn = db.conn.lock().unwrap();
        // Insert a child row in deploy_environments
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
        assert_eq!(remaining, 0);
        drop(conn);
        std::mem::forget(tmp);
    }

    #[test]
    fn test_upsert_repository_update() {
        let db = make_db();
        let _ = db
            .upsert_repository("owner/repo", None, Some("Old"), None, None, None)
            .unwrap();
        // Second upsert with same name updates.
        let r2 = db
            .upsert_repository("owner/repo", None, Some("New"), Some("Go"), None, None)
            .unwrap();
        assert_eq!(r2.description.as_deref(), Some("New"));
        assert_eq!(r2.language.as_deref(), Some("Go"));
        let repos = db.list_all_repos().unwrap();
        assert_eq!(repos.len(), 1);
    }

    #[test]
    fn test_upsert_repository_rename_logs_repo_rename() {
        // F-033: when github_id matches but github_name changes, write a repo_renames row.
        let db = make_db();
        let r = db
            .upsert_repository("owner/old-name", None, None, None, None, Some(42))
            .unwrap();
        let _r2 = db
            .upsert_repository("owner/new-name", None, None, None, None, Some(42))
            .unwrap();
        let renames = db.list_renames_for_repo(r.id).unwrap();
        assert_eq!(renames.len(), 1);
        assert_eq!(renames[0].old_canonical, "old-name");
        assert_eq!(renames[0].new_canonical, "new-name");
    }

    #[test]
    fn test_upsert_repository_no_rename_when_canonical_same() {
        // F-033: changing the owner portion only must NOT log a rename
        // (canonical = last segment).
        let db = make_db();
        let _ = db
            .upsert_repository("alice/repo", None, None, None, None, Some(7))
            .unwrap();
        let r2 = db
            .upsert_repository("bob/repo", None, None, None, None, Some(7))
            .unwrap();
        let renames = db.list_renames_for_repo(r2.id).unwrap();
        assert!(renames.is_empty());
    }

    #[test]
    fn test_assign_repo_to_project() {
        let db = make_db();
        let proj = db.create_project("My App", None, "standard").unwrap();
        let repo = db
            .upsert_repository("owner/api", None, None, None, None, None)
            .unwrap();
        let updated = db
            .assign_repository(repo.id, Some(proj.id), Some("server"))
            .unwrap();
        assert_eq!(updated.project_id, Some(proj.id));
        assert_eq!(updated.role.as_deref(), Some("server"));
    }

    #[test]
    fn test_list_repos_by_project() {
        let db = make_db();
        let proj = db.create_project("App", None, "standard").unwrap();
        let r1 = db
            .upsert_repository("owner/a", None, None, None, None, None)
            .unwrap();
        let r2 = db
            .upsert_repository("owner/b", None, None, None, None, None)
            .unwrap();
        let _r3 = db
            .upsert_repository("owner/c", None, None, None, None, None)
            .unwrap();
        db.assign_repository(r1.id, Some(proj.id), Some("server"))
            .unwrap();
        db.assign_repository(r2.id, Some(proj.id), Some("client"))
            .unwrap();
        // r3 stays unassigned

        let in_proj = db.list_repos_by_project(Some(proj.id)).unwrap();
        assert_eq!(in_proj.len(), 2);
        let unassigned = db.list_repos_by_project(None).unwrap();
        assert_eq!(unassigned.len(), 1);
        assert_eq!(unassigned[0].github_name.as_deref(), Some("owner/c"));
    }

    #[test]
    fn test_list_all_repos() {
        let db = make_db();
        db.upsert_repository("owner/a", None, None, None, None, None)
            .unwrap();
        db.upsert_repository("owner/b", None, None, None, None, None)
            .unwrap();
        let all = db.list_all_repos().unwrap();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn test_delete_project_sets_repos_to_null() {
        let db = make_db();
        let proj = db.create_project("App", None, "standard").unwrap();
        let r = db
            .upsert_repository("owner/api", None, None, None, None, None)
            .unwrap();
        db.assign_repository(r.id, Some(proj.id), Some("server"))
            .unwrap();
        db.delete_project(proj.id).unwrap();
        let r2 = db
            .upsert_repository("owner/api", None, None, None, None, None)
            .unwrap();
        // After project deletion, repo's project_id should be NULL
        assert_eq!(r2.project_id, None);
    }

    // ── B-007 merge local-only ↔ GitHub sync ──────────────────────────────────

    #[allow(dead_code)]
    fn make_repo(db: &AppDb) -> i64 {
        let r = db
            .upsert_repository("owner/x", None, None, None, None, None)
            .unwrap();
        r.id
    }

    #[test]
    fn test_b007_merges_single_local_only_by_basename() {
        let db = make_db();
        // Seed a local-only row whose path basename matches the incoming repo name.
        let local = db
            .insert_local_repository("/tmp/my-app", "my-app local", None, None)
            .unwrap();
        assert_eq!(local.github_name, None);

        let outcome = db
            .upsert_repository_with_outcome(
                "owner/my-app",
                Some("https://github.com/owner/my-app"),
                Some("From GitHub"),
                Some("Rust"),
                None,
                Some(99),
            )
            .unwrap();
        // Expect Merged outcome with the local id
        match outcome {
            UpsertRepoOutcome::Merged {
                repo,
                merged_with_local_id,
                local_path,
            } => {
                assert_eq!(repo.id, local.id);
                assert_eq!(merged_with_local_id, local.id);
                assert_eq!(local_path, "/tmp/my-app");
                assert_eq!(repo.github_name.as_deref(), Some("owner/my-app"));
                assert_eq!(repo.local_path.as_deref(), Some("/tmp/my-app"));
                assert_eq!(repo.description.as_deref(), Some("From GitHub"));
            }
            other => panic!("Expected Merged, got: {:?}", other),
        }

        // No duplicate created
        let total = db.list_all_repos().unwrap().len();
        assert_eq!(total, 1);
    }

    #[test]
    fn test_b007_ambiguous_when_multiple_local_match() {
        let db = make_db();
        // Two local rows with same basename
        let a = db
            .insert_local_repository("/a/my-app", "First", None, None)
            .unwrap();
        let b = db
            .insert_local_repository("/b/my-app", "Second", None, None)
            .unwrap();

        let outcome = db
            .upsert_repository_with_outcome("owner/my-app", None, Some("From GH"), None, None, None)
            .unwrap();

        match outcome {
            UpsertRepoOutcome::Ambiguous {
                github_name,
                candidates,
                ..
            } => {
                assert_eq!(github_name, "owner/my-app");
                let ids: Vec<i64> = candidates.iter().map(|r| r.id).collect();
                assert!(ids.contains(&a.id));
                assert!(ids.contains(&b.id));
                assert_eq!(candidates.len(), 2);
            }
            other => panic!("Expected Ambiguous, got: {:?}", other),
        }
        // Nothing inserted yet
        let total = db.list_all_repos().unwrap().len();
        assert_eq!(total, 2);
    }

    #[test]
    fn test_b007_inserts_when_no_local_match() {
        let db = make_db();
        // Local-only with different basename
        let local = db
            .insert_local_repository("/tmp/something-else", "X", None, None)
            .unwrap();

        let outcome = db
            .upsert_repository_with_outcome("owner/my-app", None, None, None, None, None)
            .unwrap();
        match outcome {
            UpsertRepoOutcome::Inserted { repo } => {
                assert_eq!(repo.github_name.as_deref(), Some("owner/my-app"));
                assert_ne!(repo.id, local.id);
            }
            other => panic!("Expected Inserted, got: {:?}", other),
        }
        // Two rows now
        let total = db.list_all_repos().unwrap().len();
        assert_eq!(total, 2);
    }

    #[test]
    fn test_b007_basename_match_is_case_insensitive() {
        let db = make_db();
        let local = db
            .insert_local_repository("/tmp/My-App", "Local", None, None)
            .unwrap();
        let outcome = db
            .upsert_repository_with_outcome("owner/my-app", None, None, None, None, None)
            .unwrap();
        match outcome {
            UpsertRepoOutcome::Merged { repo, .. } => {
                assert_eq!(repo.id, local.id);
            }
            _ => panic!("Expected Merged (case-insensitive)"),
        }
    }

    #[test]
    fn test_b007_resolve_merge_with_local_updates_chosen() {
        let db = make_db();
        let a = db
            .insert_local_repository("/a/my-app", "First", None, None)
            .unwrap();
        let _b = db
            .insert_local_repository("/b/my-app", "Second", None, None)
            .unwrap();
        // User picked first candidate
        let resolved = db
            .resolve_merge_with_local(
                a.id,
                "owner/my-app",
                Some("https://x"),
                Some("desc"),
                Some("Rust"),
                None,
                Some(99),
            )
            .unwrap();
        assert_eq!(resolved.id, a.id);
        assert_eq!(resolved.github_name.as_deref(), Some("owner/my-app"));
        assert_eq!(resolved.local_path.as_deref(), Some("/a/my-app"));
        assert_eq!(resolved.github_id, Some(99));
        // Second local stays untouched
        let total = db.list_all_repos().unwrap().len();
        assert_eq!(total, 2);
    }

    #[test]
    fn test_b007_force_insert_creates_new_entry() {
        let db = make_db();
        let _a = db
            .insert_local_repository("/a/my-app", "First", None, None)
            .unwrap();
        let _b = db
            .insert_local_repository("/b/my-app", "Second", None, None)
            .unwrap();
        let new_repo = db
            .force_insert_github_repo("owner/my-app", None, Some("From GH"), None, None, Some(77))
            .unwrap();
        assert_eq!(new_repo.github_name.as_deref(), Some("owner/my-app"));
        let total = db.list_all_repos().unwrap().len();
        assert_eq!(total, 3);
    }

    // ── F-025 Manual ordering tests ───────────────────────────────────────────

    fn conn_sort_order_project(db: &AppDb, id: i64) -> i64 {
        let conn = db.conn.lock().unwrap();
        conn.query_row(
            "SELECT sort_order FROM projects WHERE id = ?1",
            rusqlite::params![id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn conn_sort_order_repo(db: &AppDb, id: i64) -> i64 {
        let conn = db.conn.lock().unwrap();
        conn.query_row(
            "SELECT sort_order FROM repositories WHERE id = ?1",
            rusqlite::params![id],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn test_f025_new_project_gets_min_minus_10() {
        let db = make_db();
        let p1 = db.create_project("A", None, "standard").unwrap();
        let p2 = db.create_project("B", None, "standard").unwrap();
        let p3 = db.create_project("C", None, "standard").unwrap();
        // Each new project must sort strictly above the previous ones.
        let o1 = conn_sort_order_project(&db, p1.id);
        let o2 = conn_sort_order_project(&db, p2.id);
        let o3 = conn_sort_order_project(&db, p3.id);
        assert!(
            o3 < o2 && o2 < o1,
            "newer project must have smaller sort_order; got {} < {} < {}",
            o3,
            o2,
            o1
        );
        // And list_projects returns them in order newest → oldest.
        let list = db.list_projects().unwrap();
        assert_eq!(list[0].id, p3.id);
        assert_eq!(list[1].id, p2.id);
        assert_eq!(list[2].id, p1.id);
    }

    #[test]
    fn test_f025_new_repo_gets_group_max_plus_10() {
        let db = make_db();
        let p = db.create_project("P", None, "standard").unwrap();
        let r1 = db
            .insert_local_repository("/a", "a", Some(p.id), None)
            .unwrap();
        let r2 = db
            .insert_local_repository("/b", "b", Some(p.id), None)
            .unwrap();
        let o1 = conn_sort_order_repo(&db, r1.id);
        let o2 = conn_sort_order_repo(&db, r2.id);
        assert!(o2 > o1, "second repo in group must sort after first");
    }

    #[test]
    fn test_f025_reorder_project_swaps_neighbors() {
        let db = make_db();
        let a = db.create_project("A", None, "standard").unwrap();
        let b = db.create_project("B", None, "standard").unwrap();
        let _c = db.create_project("C", None, "standard").unwrap();
        // Order is [C, B, A] (newest → oldest); move B down (to A position).
        db.reorder_project(b.id, "down").unwrap();
        let list = db.list_projects().unwrap();
        assert_eq!(list[1].id, a.id);
        assert_eq!(list[2].id, b.id);
    }

    #[test]
    fn test_f025_reorder_project_wrap_first_to_end() {
        let db = make_db();
        let a = db.create_project("A", None, "standard").unwrap();
        let b = db.create_project("B", None, "standard").unwrap();
        let c = db.create_project("C", None, "standard").unwrap();
        // Order [C, B, A] — C is first. ▲ on C should wrap to end.
        db.reorder_project(c.id, "up").unwrap();
        let list = db.list_projects().unwrap();
        assert_eq!(list[list.len() - 1].id, c.id, "C wraps to end");
        // And B/A keep relative order.
        assert_eq!(list[0].id, b.id);
        assert_eq!(list[1].id, a.id);
    }

    #[test]
    fn test_f025_reorder_project_wrap_last_to_start() {
        let db = make_db();
        let a = db.create_project("A", None, "standard").unwrap();
        db.create_project("B", None, "standard").unwrap();
        db.create_project("C", None, "standard").unwrap();
        // Order [C, B, A] — A is last. ▼ on A should wrap to start.
        db.reorder_project(a.id, "down").unwrap();
        let list = db.list_projects().unwrap();
        assert_eq!(list[0].id, a.id, "A wraps to start");
    }

    #[test]
    fn test_f025_reorder_repo_within_project() {
        let db = make_db();
        let p = db.create_project("p", None, "standard").unwrap();
        let r1 = db
            .insert_local_repository("/a", "a", Some(p.id), Some("server"))
            .unwrap();
        let r2 = db
            .insert_local_repository("/b", "b", Some(p.id), Some("client"))
            .unwrap();
        let o1 = conn_sort_order_repo(&db, r1.id);
        let o2 = conn_sort_order_repo(&db, r2.id);
        db.reorder_repo(r2.id, "up").unwrap();
        // r1 and r2 swap orders
        assert_eq!(conn_sort_order_repo(&db, r2.id), o1);
        assert_eq!(conn_sort_order_repo(&db, r1.id), o2);
    }

    #[test]
    fn test_f025_rebalance_repo_group_sets_10_20_30() {
        let db = make_db();
        let p = db.create_project("p", None, "standard").unwrap();
        let r1 = db
            .insert_local_repository("/a", "a", Some(p.id), None)
            .unwrap();
        let r2 = db
            .insert_local_repository("/b", "b", Some(p.id), None)
            .unwrap();
        let r3 = db
            .insert_local_repository("/c", "c", Some(p.id), None)
            .unwrap();
        // Manual reorder: r3, r1, r2
        db.rebalance_repo_group(&[r3.id, r1.id, r2.id]).unwrap();
        assert_eq!(conn_sort_order_repo(&db, r3.id), 10);
        assert_eq!(conn_sort_order_repo(&db, r1.id), 20);
        assert_eq!(conn_sort_order_repo(&db, r2.id), 30);
    }

    #[test]
    fn test_f025_auto_sort_all_restores_role_formula() {
        let db = make_db();
        let p = db.create_project("p", None, "standard").unwrap();
        let server = db
            .insert_local_repository("/a", "z-server", Some(p.id), Some("server"))
            .unwrap();
        let client = db
            .insert_local_repository("/b", "a-client", Some(p.id), Some("client"))
            .unwrap();
        let tool = db
            .insert_local_repository("/c", "m-tool", Some(p.id), Some("tool"))
            .unwrap();
        // Mess up orders
        db.rebalance_repo_group(&[client.id, server.id, tool.id])
            .unwrap();
        db.auto_sort_all().unwrap();
        // server (role 0) < client (role 2) < tool (role 6)
        let server_o = conn_sort_order_repo(&db, server.id);
        let client_o = conn_sort_order_repo(&db, client.id);
        let tool_o = conn_sort_order_repo(&db, tool.id);
        assert!(server_o < client_o);
        assert!(client_o < tool_o);
        // Server's group_priority * 1000 = 0, so server gets ≈ 10-20
        assert!(server_o >= 10 && server_o < 1000);
        // Client gets ≈ 2010-3000 (role 2)
        assert!(client_o >= 2000 && client_o < 3000);
    }

    #[test]
    fn test_f025_auto_sort_all_alphabetical_within_same_role() {
        let db = make_db();
        let p = db.create_project("p", None, "standard").unwrap();
        let z = db
            .insert_local_repository("/a", "zebra", Some(p.id), Some("client"))
            .unwrap();
        let a = db
            .insert_local_repository("/b", "alpha", Some(p.id), Some("client"))
            .unwrap();
        let m = db
            .insert_local_repository("/c", "milk", Some(p.id), Some("client"))
            .unwrap();
        db.auto_sort_all().unwrap();
        // Same role → alphabetical by description (which doubles as github_name fallback)
        let a_o = conn_sort_order_repo(&db, a.id);
        let m_o = conn_sort_order_repo(&db, m.id);
        let z_o = conn_sort_order_repo(&db, z.id);
        assert!(a_o < m_o);
        assert!(m_o < z_o);
    }

    #[test]
    fn test_f025_auto_sort_all_alphabetical_projects() {
        let db = make_db();
        let z = db.create_project("zebra", None, "standard").unwrap();
        let a = db.create_project("alpha", None, "standard").unwrap();
        let m = db.create_project("milk", None, "standard").unwrap();
        db.auto_sort_all().unwrap();
        assert_eq!(conn_sort_order_project(&db, a.id), 10);
        assert_eq!(conn_sort_order_project(&db, m.id), 20);
        assert_eq!(conn_sort_order_project(&db, z.id), 30);
    }

    #[test]
    fn test_f025_cross_project_move_lands_at_group_end() {
        let db = make_db();
        let p1 = db.create_project("p1", None, "standard").unwrap();
        let p2 = db.create_project("p2", None, "standard").unwrap();
        let _r1 = db
            .insert_local_repository("/a", "a", Some(p2.id), Some("server"))
            .unwrap();
        let _r2 = db
            .insert_local_repository("/b", "b", Some(p2.id), Some("client"))
            .unwrap();
        // r3 starts in p1, then moves to p2
        let r3 = db
            .insert_local_repository("/c", "c", Some(p1.id), Some("tool"))
            .unwrap();
        let r3_before = conn_sort_order_repo(&db, r3.id);
        db.assign_repository(r3.id, Some(p2.id), Some("tool"))
            .unwrap();
        // r3 should now have sort_order > all p2 originals
        let r3_after = conn_sort_order_repo(&db, r3.id);
        assert!(r3_after > r3_before);
        // r3 should be the last in p2 group
        let in_p2 = db.list_repos_by_project(Some(p2.id)).unwrap();
        assert_eq!(in_p2.last().unwrap().id, r3.id);
    }

    // ── set_repo_local_path test ──────────────────────────────────────────────

    #[test]
    fn test_set_repo_local_path() {
        let db = make_db();
        let r = db
            .upsert_repository("owner/repo", None, None, None, None, None)
            .unwrap();
        assert_eq!(r.local_path, None);

        // Set a path
        let updated = db
            .set_repo_local_path(r.id, Some("/home/user/projects/repo"))
            .unwrap();
        assert_eq!(
            updated.local_path.as_deref(),
            Some("/home/user/projects/repo")
        );

        // Clear the path
        let cleared = db.set_repo_local_path(r.id, None).unwrap();
        assert_eq!(cleared.local_path, None);
    }

    // ── F-000045: bind_repo_local_path_if_unset ──────────────────────────────

    #[test]
    fn test_bind_repo_local_path_if_unset_binds_when_unset() {
        let db = make_db();
        let r = db
            .upsert_repository("owner/repo", None, None, None, None, None)
            .unwrap();
        assert_eq!(r.local_path, None);

        let bound = db
            .bind_repo_local_path_if_unset(r.id, "/home/user/projects/repo")
            .unwrap()
            .expect("unset path must be bound");
        assert_eq!(bound.id, r.id);
        assert_eq!(
            bound.local_path.as_deref(),
            Some("/home/user/projects/repo")
        );

        // An empty-string path also counts as unset and gets replaced.
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE repositories SET local_path = '' WHERE id = ?1",
                rusqlite::params![r.id],
            )
            .unwrap();
        }
        let rebound = db
            .bind_repo_local_path_if_unset(r.id, "/elsewhere/repo")
            .unwrap()
            .expect("empty-string path must be replaced");
        assert_eq!(rebound.local_path.as_deref(), Some("/elsewhere/repo"));
    }

    #[test]
    fn test_bind_repo_local_path_if_unset_refuses_existing_path() {
        let db = make_db();
        let r = db
            .upsert_repository("owner/repo", None, None, None, None, None)
            .unwrap();
        db.set_repo_local_path(r.id, Some("/first/choice")).unwrap();

        let res = db
            .bind_repo_local_path_if_unset(r.id, "/second/choice")
            .unwrap();
        assert!(res.is_none(), "an existing binding must never be replaced");

        // The original binding is untouched.
        assert_eq!(
            db.get_repository(r.id).unwrap().local_path.as_deref(),
            Some("/first/choice")
        );
    }

    #[test]
    fn test_bind_repo_local_path_if_unset_missing_repo_is_none() {
        let db = make_db();
        assert!(db
            .bind_repo_local_path_if_unset(99999, "/x/y")
            .unwrap()
            .is_none());
    }

    // ── update_repo_description tests (rename log for local-only) ─────────────

    #[test]
    fn test_update_repo_description_logs_rename_for_local_only() {
        let db = make_db();
        let r = db
            .insert_local_repository("/tmp/x", "Old Name", None, None)
            .unwrap();
        let _u = db.update_repo_description(r.id, "New Name").unwrap();
        let renames = db.list_renames_for_repo(r.id).unwrap();
        assert_eq!(renames.len(), 1);
        assert_eq!(renames[0].old_canonical, "Old Name");
        assert_eq!(renames[0].new_canonical, "New Name");
    }

    #[test]
    fn test_update_repo_description_no_rename_on_same_description() {
        let db = make_db();
        let r = db
            .insert_local_repository("/tmp/x", "Same", None, None)
            .unwrap();
        db.update_repo_description(r.id, "Same").unwrap();
        let renames = db.list_renames_for_repo(r.id).unwrap();
        assert!(renames.is_empty());
    }

    #[test]
    fn test_update_repo_description_no_rename_for_github_repo() {
        // For GitHub repo, canonical comes from github_name — description change must NOT log rename.
        let db = make_db();
        let r = db
            .upsert_repository("owner/repo", None, Some("Old desc"), None, None, None)
            .unwrap();
        db.update_repo_description(r.id, "New desc").unwrap();
        let renames = db.list_renames_for_repo(r.id).unwrap();
        assert!(renames.is_empty());
    }

    // ── Cascade tests for delete_repo (used by bugs.rs migration tests too) ───

    #[test]
    fn test_delete_repo_cascades_bugs() {
        let db = make_db();
        let repo = db
            .insert_local_repository("/tmp/r", "r", None, None)
            .unwrap();
        let bug = db
            .insert_bug(
                repo.id,
                1,
                "2026-01-01T00:00:00Z",
                "x",
                "minor",
                "other",
                "created",
                0,
                None,
                None,
            )
            .unwrap();
        let conn = db.conn.lock().unwrap();
        let before: i64 = conn
            .query_row("SELECT COUNT(*) FROM bugs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before, 1);
        drop(conn);
        db.delete_repository(repo.id).unwrap();
        let conn = db.conn.lock().unwrap();
        let after: i64 = conn
            .query_row("SELECT COUNT(*) FROM bugs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(after, 0);
        let _ = bug;
    }

    // ── B-007 negative: github_name still UNIQUE for non-NULL ─────────────────

    #[test]
    fn test_multiple_local_repos_coexist() {
        let db = make_db();
        let _a = db
            .insert_local_repository("/tmp/a", "A", None, None)
            .unwrap();
        let _b = db
            .insert_local_repository("/tmp/b", "B", None, None)
            .unwrap();
        let count: i64 = {
            let conn = db.conn.lock().unwrap();
            conn.query_row(
                "SELECT COUNT(*) FROM repositories WHERE github_name IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(count, 2);
    }

    #[test]
    fn test_github_name_unique_still_enforced_for_non_null() {
        let db = make_db();
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO repositories (github_name) VALUES ('owner/repo')",
            [],
        )
        .unwrap();
        let result = conn.execute(
            "INSERT INTO repositories (github_name) VALUES ('owner/repo')",
            [],
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_insert_local_repository_null_github_name() {
        let db = make_db();
        let repo = db
            .insert_local_repository("/tmp/my-local", "My Local Folder", None, None)
            .unwrap();
        assert_eq!(repo.github_name, None);
        assert_eq!(repo.description, Some("My Local Folder".to_string()));
        assert_eq!(repo.local_path, Some("/tmp/my-local".to_string()));
        assert_eq!(repo.project_id, None);
    }

    #[test]
    fn test_insert_local_repository_with_project() {
        let db = make_db();
        let proj = db.create_project("Test", None, "standard").unwrap();
        let repo = db
            .insert_local_repository(
                "/tmp/assigned",
                "Assigned Folder",
                Some(proj.id),
                Some("server"),
            )
            .unwrap();
        assert_eq!(repo.project_id, Some(proj.id));
        assert_eq!(repo.role, Some("server".to_string()));
    }

    // ── T-000103 Task 1: deploy_repo_config CRUD ──────────────────────────────

    #[test]
    fn test_set_get_repo_deploy_config_roundtrip() {
        let db = make_db();
        let repo = db
            .insert_local_repository("/tmp/cfg-repo", "cfg", None, None)
            .unwrap();

        // Default is empty map
        let initial = db.get_repo_deploy_config(repo.id).unwrap();
        assert!(
            initial.is_empty(),
            "fresh repo must have empty deploy_repo_config"
        );

        // Write, then read back
        let mut cfg = HashMap::new();
        cfg.insert("GO_VERSION".to_string(), "1.26-alpine".to_string());
        cfg.insert("BINARY_NAME".to_string(), "myapp".to_string());
        db.set_repo_deploy_config(repo.id, &cfg).unwrap();

        let read_back = db.get_repo_deploy_config(repo.id).unwrap();
        assert_eq!(read_back, cfg);

        // Overwrite with a different map
        let mut cfg2 = HashMap::new();
        cfg2.insert("APP_PORT".to_string(), "9000".to_string());
        db.set_repo_deploy_config(repo.id, &cfg2).unwrap();
        let read_back2 = db.get_repo_deploy_config(repo.id).unwrap();
        assert_eq!(read_back2, cfg2);
        assert!(
            !read_back2.contains_key("GO_VERSION"),
            "overwrite must replace, not merge"
        );

        // Empty-map write returns empty
        let empty = HashMap::new();
        db.set_repo_deploy_config(repo.id, &empty).unwrap();
        let read_back3 = db.get_repo_deploy_config(repo.id).unwrap();
        assert!(read_back3.is_empty());
    }

    // ── T-000137: autocommit_branch CRUD ──────────────────────────────────────

    #[test]
    fn test_set_get_autocommit_branch_roundtrip() {
        let db = make_db();
        let repo = db
            .insert_local_repository("/tmp/ac-repo", "ac", None, None)
            .unwrap();

        // Fresh repo → None (column defaults NULL).
        assert_eq!(db.get_autocommit_branch(repo.id).unwrap(), None);

        // Set "dev" → get Some("dev").
        db.set_autocommit_branch(repo.id, Some("dev")).unwrap();
        assert_eq!(
            db.get_autocommit_branch(repo.id).unwrap(),
            Some("dev".to_string())
        );

        // Set Some("") → normalized to None (disable).
        db.set_autocommit_branch(repo.id, Some("")).unwrap();
        assert_eq!(db.get_autocommit_branch(repo.id).unwrap(), None);

        // Set back to "dev", then None → None.
        db.set_autocommit_branch(repo.id, Some("dev")).unwrap();
        db.set_autocommit_branch(repo.id, None).unwrap();
        assert_eq!(db.get_autocommit_branch(repo.id).unwrap(), None);
    }

    // ── T-000216: shared-mode state ───────────────────────────────────────────

    #[test]
    fn test_shared_state_defaults_to_not_shared() {
        let db = make_db();
        let repo = db
            .insert_local_repository("/tmp/sh-a", "sh-a", None, None)
            .unwrap();
        let st = db.get_shared_state(repo.id).unwrap();
        assert_eq!(
            st,
            RepoSharedState {
                repo_id: repo.id,
                shared_mode: false,
                shared_role: None,
                shared_status: None,
                shared_status_detail: None,
                // T-000243: specs default to share, even before shared mode.
                share_specs: true,
                rule_proposals_mode: "auto".to_string(),
                public_hold: false,
            }
        );
        // Unknown repo id: still the "not shared" state, no error — and the
        // specs default stays on for it too.
        let missing = db.get_shared_state(99999).unwrap();
        assert!(!missing.shared_mode && missing.shared_role.is_none());
        assert!(missing.share_specs);
    }

    #[test]
    fn rule_proposals_mode_defaults_to_auto_and_round_trips() {
        // T-000264: the v38 column defaults to auto (the machine decides
        // conflict-free proposals), the setter round-trips manual and back,
        // and the CHECK refuses anything else.
        let db = make_db();
        let repo = db
            .insert_local_repository("/tmp/x", "x", None, None)
            .unwrap();
        let st = db.get_shared_state(repo.id).unwrap();
        assert_eq!(st.rule_proposals_mode, "auto");
        db.set_repo_rule_proposals_mode(repo.id, "manual").unwrap();
        assert_eq!(
            db.get_shared_state(repo.id).unwrap().rule_proposals_mode,
            "manual"
        );
        db.set_repo_rule_proposals_mode(repo.id, "auto").unwrap();
        assert_eq!(
            db.get_shared_state(repo.id).unwrap().rule_proposals_mode,
            "auto"
        );
        assert!(db.set_repo_rule_proposals_mode(repo.id, "bogus").is_err());
    }

    #[test]
    fn test_set_shared_mode_roundtrip() {
        let db = make_db();
        let repo = db
            .insert_local_repository("/tmp/sh-b", "sh-b", None, None)
            .unwrap();
        db.set_shared_mode(repo.id, true).unwrap();
        assert!(db.get_shared_state(repo.id).unwrap().shared_mode);
        db.set_shared_mode(repo.id, false).unwrap();
        assert!(!db.get_shared_state(repo.id).unwrap().shared_mode);
    }

    // ── T-000243: share_specs flag ───────────────────────────────────────────

    #[test]
    fn test_set_repo_share_specs_roundtrip_and_no_shared_mode_reset() {
        let db = make_db();
        let repo = db
            .insert_local_repository("/tmp/sh-spec-a", "sh-spec-a", None, None)
            .unwrap();
        // Default on, settable BEFORE shared mode is enabled.
        assert!(db.get_shared_state(repo.id).unwrap().share_specs);
        db.set_repo_share_specs(repo.id, false).unwrap();
        assert!(!db.get_shared_state(repo.id).unwrap().share_specs);
        // Disabling / re-enabling shared mode must not lose the flag: the
        // setters above touch their own column only.
        db.set_shared_mode(repo.id, true).unwrap();
        assert!(!db.get_shared_state(repo.id).unwrap().share_specs);
        db.set_shared_mode(repo.id, false).unwrap();
        assert!(!db.get_shared_state(repo.id).unwrap().share_specs);
        // And it travels in the participating-repos list.
        db.set_shared_mode(repo.id, true).unwrap();
        let listed = db.list_shared_states().unwrap();
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].share_specs);
        // Back on.
        db.set_repo_share_specs(repo.id, true).unwrap();
        assert!(db.get_shared_state(repo.id).unwrap().share_specs);
    }

    #[test]
    fn test_share_specs_survives_a_restart_and_is_per_repo() {
        // Restart-equivalent: a file-backed DB re-opened reads the same flag.
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("sh-specs.db");
        let repo_id = {
            let db = AppDb::new(path.clone()).unwrap();
            let a = db
                .insert_local_repository("/tmp/sh-spec-b", "sh-spec-b", None, None)
                .unwrap();
            let b = db
                .insert_local_repository("/tmp/sh-spec-c", "sh-spec-c", None, None)
                .unwrap();
            db.set_repo_share_specs(a.id, false).unwrap();
            // b keeps the default; one repo's off must not leak to the other.
            assert!(!db.get_shared_state(a.id).unwrap().share_specs);
            assert!(db.get_shared_state(b.id).unwrap().share_specs);
            a.id
        };
        let db = AppDb::new(path).unwrap();
        assert!(
            !db.get_shared_state(repo_id).unwrap().share_specs,
            "the flag survives a restart"
        );
        let all = db.list_all_repos().unwrap();
        assert_eq!(all.len(), 2);
        for r in &all {
            if r.id != repo_id {
                assert!(db.get_shared_state(r.id).unwrap().share_specs);
            }
        }
    }

    #[test]
    fn test_set_shared_role_accepts_known_clears_and_rejects_unknown() {
        let db = make_db();
        let repo = db
            .insert_local_repository("/tmp/sh-c", "sh-c", None, None)
            .unwrap();
        for role in ["main", "contributor", "pending"] {
            db.set_shared_role(repo.id, Some(role)).unwrap();
            assert_eq!(
                db.get_shared_state(repo.id).unwrap().shared_role.as_deref(),
                Some(role)
            );
        }
        assert!(db.set_shared_role(repo.id, Some("owner")).is_err());
        // The failed write left the previous value in place.
        assert_eq!(
            db.get_shared_state(repo.id).unwrap().shared_role.as_deref(),
            Some("pending")
        );
        db.set_shared_role(repo.id, None).unwrap();
        assert_eq!(db.get_shared_state(repo.id).unwrap().shared_role, None);
    }

    #[test]
    fn test_set_shared_status_roundtrip_and_empty_is_null() {
        let db = make_db();
        let repo = db
            .insert_local_repository("/tmp/sh-d", "sh-d", None, None)
            .unwrap();
        db.set_shared_status(repo.id, Some("needs_manual_merge"))
            .unwrap();
        assert_eq!(
            db.get_shared_state(repo.id)
                .unwrap()
                .shared_status
                .as_deref(),
            Some("needs_manual_merge")
        );
        db.set_shared_status(repo.id, Some("  ")).unwrap();
        assert_eq!(db.get_shared_state(repo.id).unwrap().shared_status, None);
        db.set_shared_status(repo.id, Some("x")).unwrap();
        db.set_shared_status(repo.id, None).unwrap();
        assert_eq!(db.get_shared_state(repo.id).unwrap().shared_status, None);
    }

    #[test]
    fn test_shared_status_detail_lives_and_dies_with_the_code() {
        let db = make_db();
        let repo = db
            .insert_local_repository("/tmp/sh-d2", "sh-d2", None, None)
            .unwrap();
        let detail = r#"{"branch":"dev","current":true}"#;
        db.set_shared_status_with_detail(repo.id, Some("needs_manual_merge"), Some(detail))
            .unwrap();
        let st = db.get_shared_state(repo.id).unwrap();
        assert_eq!(st.shared_status.as_deref(), Some("needs_manual_merge"));
        assert_eq!(st.shared_status_detail.as_deref(), Some(detail));
        assert_eq!(
            db.list_shared_states().unwrap()[0]
                .shared_status_detail
                .as_deref(),
            Some(detail)
        );
        // other keys of the import JSON survive a detail change
        db.set_shared_import(repo.id, Some(r#"{"pinned_dev_branch":"dev"}"#))
            .unwrap();
        db.set_shared_status_with_detail(
            repo.id,
            Some("shared_untrusted"),
            Some("dev branch changed"),
        )
        .unwrap();
        let import = db.get_shared_import(repo.id).unwrap().unwrap();
        assert!(import.contains("pinned_dev_branch"), "{}", import);
        assert_eq!(
            db.get_shared_state(repo.id)
                .unwrap()
                .shared_status_detail
                .as_deref(),
            Some("dev branch changed")
        );
        // the plain setter clears the detail with the code
        db.set_shared_status(repo.id, Some("push_failed")).unwrap();
        assert_eq!(
            db.get_shared_state(repo.id).unwrap().shared_status_detail,
            None
        );
        let import = db.get_shared_import(repo.id).unwrap().unwrap();
        assert!(import.contains("pinned_dev_branch") && !import.contains("status_detail"));
        // a detail without a status is dropped; no import is invented for it
        let other = db
            .insert_local_repository("/tmp/sh-d3", "sh-d3", None, None)
            .unwrap();
        db.set_shared_status_with_detail(other.id, None, Some("orphan"))
            .unwrap();
        assert_eq!(db.get_shared_import(other.id).unwrap(), None);
    }

    #[test]
    fn test_shared_import_roundtrip() {
        let db = make_db();
        let repo = db
            .insert_local_repository("/tmp/sh-e", "sh-e", None, None)
            .unwrap();
        assert_eq!(db.get_shared_import(repo.id).unwrap(), None);
        db.set_shared_import(repo.id, Some(r#"{"todo.md":"abc"}"#))
            .unwrap();
        assert_eq!(
            db.get_shared_import(repo.id).unwrap().as_deref(),
            Some(r#"{"todo.md":"abc"}"#)
        );
        db.set_shared_import(repo.id, None).unwrap();
        assert_eq!(db.get_shared_import(repo.id).unwrap(), None);
        assert_eq!(db.get_shared_import(99999).unwrap(), None);
    }

    #[test]
    fn test_list_shared_states_returns_only_participating_repos() {
        let db = make_db();
        let plain = db
            .insert_local_repository("/tmp/sh-f1", "sh-f1", None, None)
            .unwrap();
        let by_mode = db
            .insert_local_repository("/tmp/sh-f2", "sh-f2", None, None)
            .unwrap();
        let by_role = db
            .insert_local_repository("/tmp/sh-f3", "sh-f3", None, None)
            .unwrap();
        let by_status = db
            .insert_local_repository("/tmp/sh-f4", "sh-f4", None, None)
            .unwrap();
        db.set_shared_mode(by_mode.id, true).unwrap();
        db.set_shared_role(by_role.id, Some("contributor")).unwrap();
        db.set_shared_status(by_status.id, Some("needs_manual_merge"))
            .unwrap();

        let ids: Vec<i64> = db
            .list_shared_states()
            .unwrap()
            .into_iter()
            .map(|s| s.repo_id)
            .collect();
        assert_eq!(ids, vec![by_mode.id, by_role.id, by_status.id]);
        assert!(!ids.contains(&plain.id));
    }

    #[test]
    fn test_get_repo_deploy_config_missing_repo_returns_empty() {
        let db = make_db();
        // Repo id 99999 doesn't exist — should return empty map, not crash.
        let cfg = db.get_repo_deploy_config(99999).unwrap();
        assert!(cfg.is_empty());
    }

    // ── T-000165: codex_source_path_for_repo ──────────────────────────────────

    #[test]
    fn test_codex_source_path_for_repo_default_and_custom() {
        let db = make_db();
        let repo = db
            .insert_local_repository("/tmp/codex-src", "codex-src", None, None)
            .unwrap();

        // NULL column → default "practices".
        assert_eq!(db.codex_source_path_for_repo(repo.id).unwrap(), "practices");

        // After setting a custom folder, the helper returns it verbatim.
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE repositories SET codex_source_path = 'docs/practices' WHERE id = ?1",
                rusqlite::params![repo.id],
            )
            .unwrap();
        }
        assert_eq!(
            db.codex_source_path_for_repo(repo.id).unwrap(),
            "docs/practices"
        );
    }
}
