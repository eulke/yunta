//! Shared CLI value enums and key-value argument parsers.

use clap::ValueEnum;
use clap_complete::Shell;
use surco_cli::ColorWhen;
use yunta_domain::event::CapKind;

/// Color output preference for `--color`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ColorArg {
    #[default]
    Auto,
    Always,
    Never,
}

impl From<ColorArg> for ColorWhen {
    fn from(value: ColorArg) -> Self {
        match value {
            ColorArg::Auto => Self::Auto,
            ColorArg::Always => Self::Always,
            ColorArg::Never => Self::Never,
        }
    }
}

/// Terminal glyph set preference for `--glyphs`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum GlyphsArg {
    #[default]
    Auto,
    Unicode,
    Ascii,
}

impl GlyphsArg {
    /// Converts explicit `--glyphs` choices into a [`surco_term::GlyphSet`] override.
    #[must_use]
    pub const fn to_glyph_set(self) -> Option<surco_term::GlyphSet> {
        match self {
            Self::Auto => None,
            Self::Unicode => Some(surco_term::GlyphSet::Unicode),
            Self::Ascii => Some(surco_term::GlyphSet::Ascii),
        }
    }
}

/// Starter workflow shape for `yunta new`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum WorkflowShape {
    #[default]
    #[value(name = "one-node")]
    OneNode,
    #[value(name = "lint-fix")]
    LintFix,
    Tasks,
}

impl WorkflowShape {
    /// Canonical shape name string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OneNode => "one-node",
            Self::LintFix => "lint-fix",
            Self::Tasks => "tasks",
        }
    }
}

/// Output format for `yunta graph`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum GraphFormat {
    #[default]
    Diagram,
    Mermaid,
    Dot,
    Json,
}

/// Static check profile for `yunta check`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum CheckProfileArg {
    #[default]
    Standard,
    #[value(name = "untrusted-safe")]
    UntrustedSafe,
}

impl CheckProfileArg {
    /// Canonical wire profile string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::UntrustedSafe => "untrusted-safe",
        }
    }
}

/// Gate asking override for `yunta run --ask`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AskArg {
    #[value(name = "when-needed")]
    WhenNeeded,
    Always,
}

/// Reads `--cap` of `yunta grant` and `yunta resume --grant` through `CapKind`'s own reader, so
/// every spelling it takes (`wall-time` for `wall_time`) holds here as on every other surface,
/// while help and completions list the canonical names. Not clap's `PossibleValuesParser`: it
/// refuses any spelling but the listed names.
#[derive(Debug, Clone, Copy)]
pub struct CapParser;

impl clap::builder::TypedValueParser for CapParser {
    type Value = CapKind;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<CapKind, clap::Error> {
        let raw = value.to_string_lossy();
        raw.parse::<CapKind>().map_err(|message| {
            let arg = arg.map_or_else(|| "--cap".to_string(), ToString::to_string);
            clap::Error::raw(
                clap::error::ErrorKind::InvalidValue,
                format!("invalid value '{raw}' for '{arg}': {message}\n"),
            )
            .with_cmd(cmd)
        })
    }

    fn possible_values(
        &self,
    ) -> Option<Box<dyn Iterator<Item = clap::builder::PossibleValue> + '_>> {
        Some(Box::new(
            CapKind::ALL
                .into_iter()
                .map(|cap| clap::builder::PossibleValue::new(cap.as_str())),
        ))
    }
}

/// Configuration layer scope for `yunta config save` and `yunta check --config`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ConfigScopeArg {
    #[default]
    Project,
    Person,
}

impl ConfigScopeArg {
    /// Canonical wire scope string matching `ConfigSaveParams.scope`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Person => "person",
        }
    }
}

/// Role argument for `yunta token create`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum RoleArg {
    #[default]
    Viewer,
    Runner,
    Approver,
    Admin,
    Worker,
    #[value(name = "bridge_relay", alias = "bridge-relay")]
    BridgeRelay,
    Deployer,
}

impl RoleArg {
    /// Canonical wire role string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Runner => "runner",
            Self::Approver => "approver",
            Self::Admin => "admin",
            Self::Worker => "worker",
            Self::BridgeRelay => "bridge_relay",
            Self::Deployer => "deployer",
        }
    }
}

/// Token purpose for `yunta token create`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum TokenPurposeArg {
    #[default]
    Service,
    #[value(name = "gate_link", alias = "gate-link")]
    GateLink,
    Web,
}

impl TokenPurposeArg {
    /// Canonical wire purpose string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Service => "service",
            Self::GateLink => "gate_link",
            Self::Web => "web",
        }
    }
}

/// Schedule overlap policy for `yunta schedule set`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ScheduleOverlapArg {
    #[default]
    Skip,
    Queue,
    Allow,
}

impl ScheduleOverlapArg {
    /// Canonical wire overlap string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Queue => "queue",
            Self::Allow => "allow",
        }
    }
}

/// Schedule catchup policy for `yunta schedule set`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ScheduleCatchupArg {
    #[default]
    Skip,
    Once,
}

impl ScheduleCatchupArg {
    /// Canonical wire catchup string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Once => "once",
        }
    }
}

/// Deployment outcome for `yunta deployment status`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum DeploymentOutcomeArg {
    #[default]
    Deployed,
    #[value(name = "rolled_back", alias = "rolled-back")]
    RolledBack,
    Failed,
}

impl DeploymentOutcomeArg {
    /// Canonical wire outcome string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deployed => "deployed",
            Self::RolledBack => "rolled_back",
            Self::Failed => "failed",
        }
    }
}

/// Shell target for `yunta completions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    #[value(name = "powershell", alias = "pwsh")]
    PowerShell,
    Elvish,
}

impl From<CompletionShell> for Shell {
    fn from(value: CompletionShell) -> Self {
        match value {
            CompletionShell::Bash => Self::Bash,
            CompletionShell::Zsh => Self::Zsh,
            CompletionShell::Fish => Self::Fish,
            CompletionShell::PowerShell => Self::PowerShell,
            CompletionShell::Elvish => Self::Elvish,
        }
    }
}

/// Validated `KEY=VALUE` pair for repeatable CLI flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyValue {
    pub key: String,
    pub value: String,
}

/// Parses a `KEY=VALUE` flag argument, rejecting missing `=` or empty keys.
pub fn parse_key_value(raw: &str) -> Result<KeyValue, String> {
    let Some((key, value)) = raw.split_once('=') else {
        return Err(format!("expected `KEY=VALUE`, got `{raw}`"));
    };
    if key.trim().is_empty() {
        return Err(format!("empty key in `{raw}`"));
    }
    Ok(KeyValue {
        key: key.to_string(),
        value: value.to_string(),
    })
}
