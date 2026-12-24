//! Where a run works, in one line.

use yunta_protocol::views::RunTargetView;

pub(super) fn destination(target: &RunTargetView) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(workspace) = &target.workspace {
        parts.push(workspace.clone());
    }
    parts.push(target.project_id.clone());
    match &target.repository {
        Some(repository) if repository != &target.project_id => parts.push(repository.clone()),
        Some(_) => {}
        None => {
            let raw = target.repository_id.as_str();
            let hex = raw.strip_prefix("sha256:").unwrap_or(raw);
            let short = hex.chars().take(12).collect::<String>();
            parts.push(format!("local:{short}"));
        }
    }
    if let Some(item) = &target.work_item {
        parts.push(item.clone());
    }
    parts.join("  /  ")
}
