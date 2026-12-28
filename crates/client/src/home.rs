//! Where Yunta keeps what is of one person on this computer.

use std::path::PathBuf;

/// The folder of the person's settings and workflows: `$YUNTA_HOME`, or `~/.yunta`.
#[must_use]
pub fn default_person_dir() -> PathBuf {
    if let Ok(yunta_home) = std::env::var("YUNTA_HOME") {
        let trimmed = yunta_home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Some(dirs) = directories::BaseDirs::new() {
        return dirs.home_dir().join(".yunta");
    }
    std::env::temp_dir().join("yunta-person")
}

/// What the daemon and the bridges of this computer keep to work: `data` in the person's folder.
#[must_use]
pub fn default_data_dir() -> PathBuf {
    default_person_dir().join("data")
}
