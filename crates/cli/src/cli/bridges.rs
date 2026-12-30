//! Subcommand enums for `yunta bridge` and `yunta identity`.

#[cfg(unix)]
use std::ffi::OsString;

use clap::Subcommand;
use yunta_domain::id::BridgeName;

/// Subcommands under `yunta bridge`.
///
/// Yunta has no list of bridges, so whatever is not one of these is the name of one, and what
/// follows it goes to its program as it is. No bridge runs on Windows, which only asks a server.
#[derive(Debug, Clone, Subcommand)]
pub enum BridgeAction {
    /// List the bridges installed here and the ones the server knows.
    List,
    /// Print a candidate Settings catalog for review without running any connector.
    #[cfg(unix)]
    Catalog {
        /// Author or organization to show in Settings.
        #[arg(long)]
        publisher: String,
        /// Directories with connector.json and the corresponding program.
        #[arg(required = true)]
        directories: Vec<std::path::PathBuf>,
    },
    /// Install a bridge of this release, or a program of your own.
    #[cfg(unix)]
    Install {
        /// Name of a bridge of this release, or the path of a program named `yunta-bridge-<name>`.
        bridge: String,
    },
    /// Remove the program of a bridge from this computer.
    #[cfg(unix)]
    Remove {
        /// Name of the bridge.
        name: BridgeName,
    },
    /// Have the server forget a bridge and every account linked to it.
    Forget {
        /// Name of the bridge.
        name: BridgeName,
    },
    /// Run a bridge with options of its own.
    #[cfg(unix)]
    #[command(external_subcommand)]
    Run(Vec<OsString>),
}

/// Subcommands under `yunta identity`.
#[derive(Debug, Clone, Subcommand)]
pub enum IdentityAction {
    /// List whose each linked account is.
    List {
        /// Only the accounts of this bridge.
        #[arg(long, value_name = "BRIDGE")]
        bridge: Option<BridgeName>,
        /// Only the accounts of this person.
        #[arg(long, value_name = "PERSON")]
        person: Option<String>,
    },
    /// Link an account of a bridge's tool to a person of this server.
    Link {
        /// Name of the bridge.
        bridge: BridgeName,
        /// The account, as the bridge writes it. `yunta bridge list` has an example.
        account: String,
        /// The person, by the name the server has for them.
        person: String,
    },
    /// Unlink an account, which then acts for nobody.
    Unlink {
        /// Name of the bridge.
        bridge: BridgeName,
        /// The account, as the bridge writes it.
        account: String,
    },
}
