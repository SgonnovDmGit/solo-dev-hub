//! Installation-local anchor bindings and last verified graph snapshots.
use super::AppDb;
use crate::sync::shared_structure::{AdminVerified, ADMIN_VERIFIED_SETTING};
use crate::sync::topology::{Identity, Pointer, ProjectionView, VerifiedAnchor};
use rusqlite::{params, OptionalExtension, Result, Row};
use uuid::Uuid;

fn identity(row: &Row<'_>, offset: usize) -> Result<Identity> {
    let uuid: String = row.get(offset + 1)?;
    Ok(Identity {
        owner: row.get(offset)?,
        pointer: Pointer {
            format: 1,
            project_uuid: Uuid::parse_str(&uuid).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    offset + 1,
                    rusqlite::types::Type::Text,
                    Box::new(err),
                )
            })?,
            anchor: row.get(offset + 2)?,
            dev_ref: row.get(offset + 3)?,
        },
    })
}

impl AppDb {
    pub(super) fn move_center_anchor(
        conn: &rusqlite::Connection,
        source: i64,
        target: i64,
        repo_id: i64,
    ) -> Result<()> {
        let binding = conn.query_row(
            "SELECT a.anchor, r.github_name, r.shared_mode, r.shared_role,
                    EXISTS(SELECT 1 FROM repositories s WHERE s.project_id = ?1 AND s.id != r.id AND s.shared_mode = 1)
             FROM shared_topology_anchors a JOIN repositories r ON r.id = ?2
             WHERE a.project_id = ?1",
            rusqlite::params![source, repo_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, bool>(2)?,
                r.get::<_, Option<String>>(3)?, r.get::<_, bool>(4)?)),
        ).optional()?;
        let Some((anchor, github, shared, role, has_siblings)) = binding else {
            return Ok(());
        };
        let is_anchor = github.is_some_and(|name| name.eq_ignore_ascii_case(&anchor));
        if !shared && !is_anchor && role.is_none() {
            return Ok(());
        }
        if !is_anchor || !shared || role.as_deref() != Some("main") || has_siblings {
            // Keep the existing publication and binding intact until the
            // multi-ref split can be completed by the verified owner.
            return Err(super::projects::center_error(
                "center.topology_split_required",
            ));
        }
        conn.execute(
            "UPDATE shared_topology_anchors SET project_id = ?2 WHERE project_id = ?1",
            [source, target],
        )?;
        Ok(())
    }

    pub fn topology_owner_binding(&self, project_id: i64) -> Result<Option<Identity>> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT owner, project_uuid, anchor, dev_ref
             FROM shared_topology_anchors WHERE project_id = ?1",
                [project_id],
                |row| identity(row, 0),
            )
            .optional()
    }

    pub fn pin_topology_owner(&self, project_id: i64, id: &Identity) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO shared_topology_anchors(project_id, owner, project_uuid, anchor, dev_ref)
             VALUES (?1,?2,?3,?4,?5)",
            params![
                project_id,
                id.owner,
                id.pointer.project_uuid.to_string(),
                id.pointer.anchor,
                id.pointer.dev_ref
            ],
        )?;
        Ok(())
    }

    pub fn topology_source_identity(&self, repo_id: i64) -> Result<Option<Identity>> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT p.owner, p.project_uuid, p.anchor, p.dev_ref
             FROM shared_topology_sources s JOIN shared_topology_projections p
             USING (owner, project_uuid) WHERE s.repo_id = ?1",
                [repo_id],
                |row| identity(row, 0),
            )
            .optional()
    }

    pub fn mark_topology_unavailable(&self, repo_id: i64, reason: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE shared_topology_sources SET unavailable_reason = ?2 WHERE repo_id = ?1",
            params![repo_id, reason],
        )?;
        Ok(())
    }

    pub fn mark_topology_stale_at_startup(&self) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE shared_topology_sources SET unavailable_reason = 'awaiting source verification'
             WHERE unavailable_reason IS NULL",
            [],
        )?;
        Ok(())
    }

    pub fn mark_topology_admin_revoked(&self, repo: &str, login: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE shared_topology_sources AS s SET unavailable_reason = 'owner administrator verification was revoked'
             WHERE s.owner = lower(?2) AND (
                 EXISTS (SELECT 1 FROM shared_topology_projections p WHERE
                    p.owner = s.owner AND p.project_uuid = s.project_uuid AND p.anchor = lower(?1))
                 OR EXISTS (SELECT 1 FROM repositories r WHERE r.id = s.repo_id AND
                    lower(r.github_name) = lower(?1)))",
            params![repo, login],
        )?;
        Ok(())
    }

    pub fn save_topology_projection(
        &self,
        repo_id: i64,
        source_repo: &str,
        source_revision: &str,
        anchor: &VerifiedAnchor,
        admins: &AdminVerified,
    ) -> Result<()> {
        let payload = serde_json::to_string(&anchor.payload)
            .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
        let id = &anchor.identity;
        let uuid = id.pointer.project_uuid.to_string();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let current_admins: Option<String> = tx
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [ADMIN_VERIFIED_SETTING],
                |r| r.get(0),
            )
            .optional()?;
        if AdminVerified::parse(current_admins.as_deref()) != *admins {
            return Err(rusqlite::Error::InvalidParameterName(
                "administrator verification changed during projection read".into(),
            ));
        }
        // Across source repos, competing anchors for an identical owner/UUID
        // are not last-writer-wins. Only a verified two-sided transition may
        // replace a different anchor in this row.
        let old = tx
            .query_row(
                "SELECT owner, project_uuid, anchor, dev_ref FROM shared_topology_projections
             WHERE owner = ?1 AND project_uuid = ?2",
                params![id.owner, uuid],
                |row| identity(row, 0),
            )
            .optional()?;
        if let Some(old) = old.filter(|old| old != id) {
            if !anchor
                .payload
                .handover
                .as_ref()
                .is_some_and(|h| h.from == old && h.to == *id)
            {
                return Err(rusqlite::Error::InvalidParameterName(
                    "conflicting anchor for a previously verified project".into(),
                ));
            }
        }
        tx.execute(
            "INSERT INTO shared_topology_projections
                (owner,project_uuid,anchor,dev_ref,anchor_revision,payload_json)
              VALUES (?1,?2,?3,?4,?5,?6)
              ON CONFLICT(owner,project_uuid) DO UPDATE SET anchor=excluded.anchor,
                dev_ref=excluded.dev_ref, anchor_revision=excluded.anchor_revision,
                payload_json=excluded.payload_json",
            params![
                id.owner,
                uuid,
                id.pointer.anchor,
                id.pointer.dev_ref,
                anchor.revision,
                payload
            ],
        )?;
        tx.execute(
            "INSERT INTO shared_topology_sources(repo_id,source_repo,owner,project_uuid,source_revision)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(repo_id) DO UPDATE SET owner=excluded.owner,
               project_uuid=excluded.project_uuid, source_repo=excluded.source_repo,
               source_revision=excluded.source_revision,
               unavailable_reason=NULL",
            params![repo_id, source_repo, id.owner, uuid, source_revision],
        )?;
        tx.commit()
    }

    /// The stored snapshot is for display, not evidence that a remote is
    /// available now. Source/role labels are resolved without enrolling clones.
    pub fn list_topology_views(
        &self,
        project_id: Option<i64>,
        repo_id: Option<i64>,
    ) -> Result<Vec<ProjectionView>> {
        let conn = self.conn.lock().unwrap();
        let mut query = conn.prepare(
            "SELECT p.owner, p.project_uuid, p.anchor, p.dev_ref, p.anchor_revision,
                    s.source_revision,
                    CASE WHEN lower(COALESCE(r.github_name,'')) != s.source_repo
                            OR COALESCE(r.local_path,'') = '' THEN 'source registration changed'
                         ELSE s.unavailable_reason END,
                    s.source_repo, p.payload_json
             FROM shared_topology_sources s
             JOIN shared_topology_projections p USING (owner, project_uuid)
             JOIN repositories r ON r.id = s.repo_id
             WHERE (?1 IS NOT NULL AND r.project_id = ?1) OR (?2 IS NOT NULL AND r.id = ?2)
             ORDER BY p.owner, p.project_uuid, r.github_name",
        )?;
        let rows = query.query_map(params![project_id, repo_id], |row| {
            let source_repo: String = row.get(7)?;
            let body: String = row.get(8)?;
            let payload: crate::sync::topology::Payload =
                serde_json::from_str(&body).map_err(|err| {
                    rusqlite::Error::FromSqlConversionFailure(
                        8,
                        rusqlite::types::Type::Text,
                        Box::new(err),
                    )
                })?;
            let source_role = payload
                .parts
                .iter()
                .find(|part| part.github.eq_ignore_ascii_case(&source_repo))
                .map(|part| part.role.clone());
            let microservices = if source_role.as_deref() == Some("server") {
                payload
                    .connections
                    .into_iter()
                    .filter(|edge| edge.server.eq_ignore_ascii_case(&source_repo))
                    .collect()
            } else {
                Vec::new()
            };
            Ok(ProjectionView {
                identity: identity(row, 0)?,
                anchor_revision: row.get(4)?,
                source_revision: row.get(5)?,
                unavailable_reason: row.get(6)?,
                source_repo,
                source_role,
                display_name: payload.name,
                parts: payload.parts,
                microservices,
            })
        })?;
        rows.collect()
    }
}
