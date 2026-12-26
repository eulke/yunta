//! The calls of an agent in words, for the pages and for the window of a run. A call nobody said
//! the end of is no success.

use yunta_protocol::views::ToolCallView;

/// How a call of a tool stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallStatus {
    Running,
    Finished,
    Failed,
    /// Its turn is over and nobody said how it ended.
    Incomplete,
}

impl CallStatus {
    /// By the kind of the frame that carries the call.
    #[must_use]
    pub fn of(kind: &str) -> Self {
        match kind {
            "tool_finished" => Self::Finished,
            "tool_error" => Self::Failed,
            "tool_started" => Self::Running,
            _ => Self::Incomplete,
        }
    }

    #[must_use]
    pub const fn words(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Incomplete => "incomplete",
        }
    }
}

#[must_use]
pub fn duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        let tenths = ms.saturating_add(50) / 100;
        format!("{}.{:01} s", tenths / 10, tenths % 10)
    }
}

#[must_use]
pub fn preview(tool: &ToolCallView) -> String {
    if let Some(command) = &tool.command {
        return command.lines().next().unwrap_or_default().to_owned();
    }
    let Some(args) = &tool.arguments else {
        return String::new();
    };
    if !args.starts_with(['[', '{']) {
        return args.lines().next().unwrap_or_default().to_owned();
    }
    // Truncated JSON still belongs in details, never in a file or search label.
    let Ok(value) = serde_json::from_str::<serde_json::Value>(args) else {
        return String::new();
    };
    if let Some(paths) = value.as_array() {
        return paths
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>()
            .join(", ");
    }
    ["file_path", "filePath", "pattern", "query", "path", "url"]
        .iter()
        .find_map(|key| value.get(key)?.as_str())
        .and_then(|s| s.lines().next())
        .unwrap_or_default()
        .to_owned()
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Group {
    pub count: usize,
    pub failed: usize,
    pub running: usize,
    pub incomplete: usize,
}

impl Group {
    pub fn add(&mut self, status: CallStatus) {
        self.count += 1;
        match status {
            CallStatus::Failed => self.failed += 1,
            CallStatus::Running => self.running += 1,
            CallStatus::Finished => {}
            CallStatus::Incomplete => self.incomplete += 1,
        }
    }

    #[must_use]
    pub fn summary(self) -> String {
        let mut summary = format!("{} tools", self.count);
        for (n, status) in [
            (self.failed, CallStatus::Failed),
            (self.running, CallStatus::Running),
            (self.incomplete, CallStatus::Incomplete),
            (
                self.count
                    .saturating_sub(self.failed + self.running + self.incomplete),
                CallStatus::Finished,
            ),
        ] {
            if n > 0 {
                summary.push_str(&format!(" · {n} {}", status.words()));
            }
        }
        summary
    }
}
