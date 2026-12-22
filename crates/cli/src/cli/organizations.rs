//! Subcommand enums for `yunta organization` and `yunta team`.

use std::path::PathBuf;

use clap::Subcommand;

/// Subcommands under `yunta organization`.
///
/// Organizations, teams, and workspaces share one server-wide catalog. Creating
/// the first catalog record enables grant checks server-wide for unassigned
/// projects and stays active even after the last record is removed.
#[derive(Debug, Clone, Subcommand)]
pub enum OrganizationAction {
    /// List visible organizations.
    List,
    /// Create or update an organization from a JSON file or flags.
    ///
    /// Saving the first organization enables catalog access checks server-wide:
    /// non-admin callers immediately lose access to unassigned projects and to
    /// projects without workspace grants, and checks stay active even after the
    /// last organization, team, or workspace is removed. Before the first save,
    /// keep an unscoped administrator available, check `yunta workspace enabled`,
    /// and prepare the initial teams and workspace grants for active projects.
    Save {
        /// Path to an organization JSON file.
        #[arg(
            long,
            value_name = "FILE",
            conflicts_with_all = ["id", "name", "revision", "owner", "project"]
        )]
        file: Option<PathBuf>,
        /// Organization slug identifier.
        #[arg(long, value_name = "ID", required_unless_present = "file")]
        id: Option<String>,
        /// Organization display name.
        #[arg(long, value_name = "NAME", required_unless_present = "file")]
        name: Option<String>,
        /// Expected revision (`0` when creating a new organization).
        #[arg(long, value_name = "REV")]
        revision: Option<u64>,
        /// Owner subject (`<user>` or `group:<name>`, repeatable).
        #[arg(long = "owner", value_name = "SUBJECT")]
        owner: Vec<String>,
        /// Registered project owned by this organization (repeatable).
        #[arg(long = "project", value_name = "PROJECT")]
        project: Vec<String>,
    },
    /// Remove an organization at its current revision.
    Remove {
        /// Organization slug identifier.
        id: String,
        /// Current revision of the organization.
        #[arg(long, value_name = "REV")]
        revision: u64,
    },
}

/// Subcommands under `yunta team`.
#[derive(Debug, Clone, Subcommand)]
pub enum TeamAction {
    /// List visible teams.
    List {
        /// Filter teams by organization slug identifier.
        #[arg(long, value_name = "ORG")]
        organization: Option<String>,
    },
    /// Create or update a team from a JSON file or flags.
    Save {
        /// Path to a team JSON file.
        #[arg(
            long,
            value_name = "FILE",
            conflicts_with_all = ["id", "name", "organization", "revision", "member", "project"]
        )]
        file: Option<PathBuf>,
        /// Team slug identifier.
        #[arg(long, value_name = "ID", required_unless_present = "file")]
        id: Option<String>,
        /// Team display name.
        #[arg(long, value_name = "NAME", required_unless_present = "file")]
        name: Option<String>,
        /// Owning organization slug identifier.
        #[arg(long, value_name = "ORG", required_unless_present = "file")]
        organization: Option<String>,
        /// Expected revision (`0` when creating a new team).
        #[arg(long, value_name = "REV")]
        revision: Option<u64>,
        /// Team member subject (`<user>` or `group:<name>`, repeatable).
        #[arg(long = "member", value_name = "SUBJECT")]
        member: Vec<String>,
        /// Registered project owned by this team (repeatable).
        #[arg(long = "project", value_name = "PROJECT")]
        project: Vec<String>,
    },
    /// Remove a team at its current revision.
    Remove {
        /// Team slug identifier.
        id: String,
        /// Current revision of the team.
        #[arg(long, value_name = "REV")]
        revision: u64,
    },
}
