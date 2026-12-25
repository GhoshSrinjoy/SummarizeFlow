//! Saves a finished summary as JSON or Markdown.

use crate::scan::Project;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// The folder tree as nested objects, each file holding its summary.
pub fn to_json(project: &Project, summaries: &HashMap<usize, String>, overview: &str) -> String {
    let mut tree = Map::new();
    for (i, file) in project.files.iter().enumerate() {
        let Some(summary) = summaries.get(&i) else { continue };
        let mut at = &mut tree;
        let (dirs, name) = file.rel.rsplit_once('/').unwrap_or(("", &file.rel));
        for dir in dirs.split('/').filter(|d| !d.is_empty()) {
            at = at.entry(dir).or_insert_with(|| json!({})).as_object_mut().expect("a folder is never also a file");
        }
        at.insert(name.into(), Value::String(summary.clone()));
    }
    let all = json!({ "project": project.name, "overview": overview, "files": tree });
    serde_json::to_string_pretty(&all).unwrap_or_default()
}

pub fn to_markdown(project: &Project, summaries: &HashMap<usize, String>, overview: &str) -> String {
    let mut out = format!("# {}\n\n{}\n\n## Files\n", project.name, overview.trim());
    for (i, file) in project.files.iter().enumerate() {
        if let Some(summary) = summaries.get(&i) {
            out.push_str(&format!("\n### `{}`\n\n{}\n", file.rel, summary.trim()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::FileNode;

    #[test]
    fn json_follows_the_folders() {
        let file = |rel: &str| FileNode { rel: rel.into(), text: String::new(), hash: String::new(), imports: vec![], used_by: 0 };
        let project = Project {
            root: "/".into(), name: "demo".into(), order: vec![], links: 0, skipped: Default::default(),
            files: vec![file("a/b/c.py"), file("a/d.py"), file("main.py"), file("failed.py")],
        };
        let summaries = HashMap::from([(0, "C".into()), (1, "D".into()), (2, "M".into())]);
        let value: Value = serde_json::from_str(&to_json(&project, &summaries, "O")).unwrap();
        assert_eq!(value, json!({"project": "demo", "overview": "O",
            "files": {"a": {"b": {"c.py": "C"}, "d.py": "D"}, "main.py": "M"}}));
        assert!(to_markdown(&project, &summaries, "O").contains("### `a/b/c.py`\n\nC\n"));
    }
}
