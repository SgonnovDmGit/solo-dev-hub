use serde::{Deserialize, Serialize};

pub const CENTER: &str = "center";
pub const PROJECT_TYPES: &[&str] = &["standard", "microservice", "codex", CENTER];

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Project {
    pub id: i64,
    pub name: String,
    pub description: Option<String>,
    pub created_at: String,
    pub project_type: String,
    pub auto_sync_enabled: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Repository {
    pub id: i64,
    pub project_id: Option<i64>,
    pub github_name: Option<String>,
    pub github_url: Option<String>,
    pub role: Option<String>,
    pub description: Option<String>,
    pub language: Option<String>,
    pub last_pushed_at: Option<String>,
    pub added_at: String,
    pub updated_at: String,
    pub local_path: Option<String>,
    pub github_id: Option<i64>,
    pub deploy_target: Option<String>,
}

/// T-000216 (F-000044): contributor-mode state of one repository. Kept apart
/// from `Repository` on purpose - far too many SELECTs build that struct.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct RepoSharedState {
    pub repo_id: i64,
    /// Owner's switch (main side).
    pub shared_mode: bool,
    /// Cached derived role of this install: "main" | "contributor" | "pending".
    pub shared_role: Option<String>,
    /// Status code, e.g. "needs_manual_merge".
    pub shared_status: Option<String>,
    /// What the status code is about (T-000223), kept in `shared_import`:
    /// `needs_manual_merge` -> JSON `{"branch":"dev","current":true}`; the other
    /// codes -> a plain reason / message. `None` when the code needs none.
    pub shared_status_detail: Option<String>,
    /// T-000243: per-repo opt-out for sharing `docs/superpowers/` (specs,
    /// plans, mockups). Default on. Travels in this struct, not in
    /// `Repository`: it is settable BEFORE shared mode is enabled, so it lives
    /// on the row independent of `shared_mode`.
    pub share_specs: bool,
    /// T-000264 (v1.25.0): who decides rule proposals — "auto" (the v38
    /// default: the post-pass machine accepts conflict-free proposals) or
    /// "manual" (every proposal waits for the owner). Same storage nature
    /// as `share_specs`: the owner's local choice on the row itself.
    pub rule_proposals_mode: String,
    /// T-000345: public on GitHub without the owner's agreement: nothing is
    /// published. Filled for the interface, not stored on the row.
    #[serde(default)]
    pub public_hold: bool,
}

impl Repository {
    /// Display-friendly name. For GitHub repos returns the last segment of
    /// `github_name` (mirrors frontend `getDisplayName`). Falls back to
    /// `description`, then `<local>`.
    pub fn display_name(&self) -> String {
        if let Some(ref gh) = self.github_name {
            gh.rsplit('/').next().unwrap_or("").to_string()
        } else if let Some(ref desc) = self.description {
            desc.clone()
        } else {
            "<local>".to_string()
        }
    }

    /// F-033: canonical folder name used in cross-repo sync directory paths.
    /// For GitHub repos → last segment after '/' (e.g. `owner/foo-bar` → `foo-bar`).
    /// For local-only repos → `description` if set, else `local-<id>`.
    /// This is the single source-of-truth for naming sync subfolders like
    /// `client-requirements/<name>/` or `server-requirements/<parent-name>/`.
    pub fn canonical_folder_name(&self) -> String {
        if let Some(ref gh) = self.github_name {
            gh.rsplit('/').next().unwrap_or("").to_string()
        } else if let Some(ref desc) = self.description {
            desc.clone()
        } else {
            format!("local-{}", self.id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_repo(id: i64, github_name: Option<&str>, description: Option<&str>) -> Repository {
        Repository {
            id,
            project_id: None,
            github_name: github_name.map(String::from),
            github_url: None,
            role: None,
            description: description.map(String::from),
            language: None,
            last_pushed_at: None,
            added_at: String::new(),
            updated_at: String::new(),
            local_path: None,
            github_id: None,
            deploy_target: None,
        }
    }

    #[test]
    fn display_name_strips_owner_prefix() {
        let r = mk_repo(1, Some("SgonnovDM/swanqu"), None);
        assert_eq!(r.display_name(), "swanqu");
    }

    #[test]
    fn display_name_handles_no_slash() {
        let r = mk_repo(1, Some("solo"), None);
        assert_eq!(r.display_name(), "solo");
    }

    #[test]
    fn display_name_falls_back_to_description() {
        let r = mk_repo(1, None, Some("local-only-tool"));
        assert_eq!(r.display_name(), "local-only-tool");
    }

    #[test]
    fn display_name_final_fallback() {
        let r = mk_repo(1, None, None);
        assert_eq!(r.display_name(), "<local>");
    }
}
