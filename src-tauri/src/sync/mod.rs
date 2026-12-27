// T-000097: sync.rs split into per-domain sub-modules. Each child file owns
// its free fns; this file is a pure barrel — declarations + flat re-exports
// so existing `use crate::sync::*` and `crate::sync::foo()` call-sites in
// lib.rs and db/*.rs compile unchanged.

pub mod autocommit;
pub mod bugs;
pub mod claude_md;
pub mod clock_stamp;
pub mod codex;
pub mod edit_clocks;
pub mod fs;
pub mod gitattributes;
pub mod gitignore;
mod heading_occurrences;
pub(crate) mod local_req_closure;
pub mod managed_block;
pub mod merge_by_id;
pub mod peer_channels;
pub mod project_md;
mod project_rest;
pub mod project_sync;
pub(crate) mod published_peers;
pub(crate) mod reply_proof;
pub mod requirements;
pub mod rule_canon;
pub mod rule_proposals;
pub mod shared;
pub mod shared_canon;
#[cfg(test)]
mod shared_e2e_tests;
pub mod shared_structure;
pub mod skills;
pub mod tasks;
pub mod topology;

pub use autocommit::*;
pub use bugs::*;
pub use claude_md::*;
pub use codex::*;
pub use fs::*;
pub use gitattributes::*;
pub use gitignore::*;
pub use peer_channels::*;
pub use project_md::*;
pub use project_sync::*;
pub use requirements::*;
pub use skills::*;
pub use tasks::*;
