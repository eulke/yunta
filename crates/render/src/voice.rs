//! Native clients share live tool summaries. A missing result is not a success.

use yunta_protocol::views::ToolCallView;

#[must_use]
pub fn status(kind: &str) -> &'static str {
    match kind {
        "tool_finished" => "finished",
        "tool_error" => "failed",
        "tool_started" => "running",
        _ => "incomplete",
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

#[must_use]
pub fn details(tool: &ToolCallView, status: &str) -> String {
    let mut lines = vec![tool.name.clone()];
    if let Some(command) = &tool.command {
        lines.push(format!("Command\n{command}"));
    }
    if let Some(args) = &tool.arguments {
        lines.push(format!("Arguments\n{args}"));
    }
    if let Some(code) = tool.exit_code {
        lines.push(format!("Exit code {code}"));
    }
    let label = if status == "failed" {
        "Error"
    } else {
        "Result"
    };
    let result = tool.result.as_deref().unwrap_or(match status {
        "running" => "Waiting for the tool…",
        "incomplete" => "No final status received.",
        _ => "No output provided.",
    });
    lines.push(format!("{label}\n{result}"));
    lines.join("\n\n")
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Group {
    pub count: usize,
    pub failed: usize,
    pub running: usize,
    pub incomplete: usize,
}

impl Group {
    pub fn add(&mut self, status: &str) {
        self.count += 1;
        match status {
            "failed" => self.failed += 1,
            "running" => self.running += 1,
            "finished" => {}
            _ => self.incomplete += 1,
        }
    }

    #[must_use]
    pub fn summary(self) -> String {
        let mut summary = format!("{} tools", self.count);
        for (n, label) in [
            (self.failed, "failed"),
            (self.running, "running"),
            (self.incomplete, "incomplete"),
            (
                self.count
                    .saturating_sub(self.failed + self.running + self.incomplete),
                "finished",
            ),
        ] {
            if n > 0 {
                summary.push_str(&format!(" · {n} {label}"));
            }
        }
        summary
    }
}
