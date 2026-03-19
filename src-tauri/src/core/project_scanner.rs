use serde::Serialize;
use std::path::Path;

use super::{content_hash, skill_metadata};

const PROJECT_SKILL_LAYOUTS: [&str; 2] = [".claude", ".agents"];

#[derive(Debug, Clone, Serialize)]
pub struct ProjectSkillInfo {
    pub name: String,
    pub dir_name: String,
    pub description: Option<String>,
    pub path: String,
    pub files: Vec<String>,
    pub enabled: bool,
    #[serde(default)]
    pub in_center: bool,
    #[serde(default)]
    pub sync_status: String,
    #[serde(default)]
    pub center_skill_id: Option<String>,
    #[serde(skip_serializing)]
    pub last_modified_at: Option<i64>,
    #[serde(skip_serializing)]
    pub content_hash: Option<String>,
}

/// Read all skills under supported project skill roots:
/// - `<project_path>/.claude/{skills,skills-disabled}`
/// - `<project_path>/.agents/{skills,skills-disabled}`
pub fn read_project_skills(project_path: &Path) -> Vec<ProjectSkillInfo> {
    let mut skills = Vec::new();
    for layout in PROJECT_SKILL_LAYOUTS {
        let root = project_path.join(layout);
        let skills_dir = root.join("skills");
        let disabled_dir = root.join("skills-disabled");

        read_skills_from_dir(&skills_dir, true, &mut skills);
        read_skills_from_dir(&disabled_dir, false, &mut skills);
    }

    skills.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.path.to_lowercase().cmp(&b.path.to_lowercase()))
    });
    skills
}

fn read_skills_from_dir(dir: &Path, enabled: bool, skills: &mut Vec<ProjectSkillInfo>) {
    if !dir.is_dir() {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let dir_name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "unknown".to_string());

            let meta = skill_metadata::parse_skill_md(&path);
            let name = meta
                .name
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| dir_name.clone());

            let files = list_files(&path);

            skills.push(ProjectSkillInfo {
                name,
                dir_name: dir_name.clone(),
                description: meta.description,
                path: path.to_string_lossy().to_string(),
                files,
                enabled,
                in_center: false,
                sync_status: "project_only".to_string(),
                center_skill_id: None,
                last_modified_at: latest_modified_millis(&path),
                content_hash: content_hash::hash_directory(&path).ok(),
            });
        }
    }
}

pub fn has_supported_project_skills_dir(project_path: &Path) -> bool {
    PROJECT_SKILL_LAYOUTS
        .iter()
        .any(|layout| project_path.join(layout).join("skills").is_dir())
}

/// Scan a root directory for projects containing a supported project skills directory.
pub fn scan_projects_in_dir(root: &Path, max_depth: usize) -> Vec<String> {
    let mut results = Vec::new();
    scan_recursive(root, 0, max_depth, &mut results);
    results.sort();
    results
}

fn scan_recursive(dir: &Path, depth: usize, max_depth: usize, results: &mut Vec<String>) {
    if depth > max_depth {
        return;
    }

    if has_supported_project_skills_dir(dir) {
        results.push(dir.to_string_lossy().to_string());
        return; // don't recurse into subdirectories of a matched project
    }

    if depth == max_depth {
        return;
    }

    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            // Skip hidden directories and common non-project dirs
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with('.') || name == "node_modules" || name == "target" || name == "__pycache__" {
                continue;
            }
            scan_recursive(&path, depth + 1, max_depth, results);
        }
    }
}

fn list_files(dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_file() {
                if let Some(name) = path.file_name() {
                    files.push(name.to_string_lossy().to_string());
                }
            }
        }
    }
    files.sort();
    files
}

fn latest_modified_millis(dir: &Path) -> Option<i64> {
    fn walk(path: &Path, current: &mut Option<i64>) {
        let Ok(meta) = std::fs::metadata(path) else {
            return;
        };
        if let Ok(modified) = meta.modified() {
            if let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH) {
                let ts = duration.as_millis() as i64;
                if current.map_or(true, |value| ts > value) {
                    *current = Some(ts);
                }
            }
        }

        if !meta.is_dir() {
            return;
        }

        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            walk(&entry.path(), current);
        }
    }

    let mut latest = None;
    walk(dir, &mut latest);
    latest
}

#[cfg(test)]
mod tests {
    use super::{has_supported_project_skills_dir, read_project_skills, scan_projects_in_dir};
    use std::fs;

    #[test]
    fn detects_agents_layout_as_project() {
        let temp = tempfile::tempdir().expect("tempdir should be created");
        let root = temp.path().join("codex-project");
        fs::create_dir_all(root.join(".agents").join("skills").join("my-skill"))
            .expect("agents skills dir should be created");

        assert!(has_supported_project_skills_dir(&root));
    }

    #[test]
    fn read_project_skills_combines_claude_and_agents() {
        let temp = tempfile::tempdir().expect("tempdir should be created");
        let root = temp.path().join("mixed-project");

        let claude_skill = root.join(".claude").join("skills").join("claude-skill");
        fs::create_dir_all(&claude_skill).expect("claude skill dir should be created");
        fs::write(claude_skill.join("SKILL.md"), "# Claude Skill")
            .expect("claude skill file should be created");

        let agents_skill = root.join(".agents").join("skills").join("agents-skill");
        fs::create_dir_all(&agents_skill).expect("agents skill dir should be created");
        fs::write(agents_skill.join("SKILL.md"), "# Agents Skill")
            .expect("agents skill file should be created");

        let skills = read_project_skills(&root);
        let paths: Vec<String> = skills.iter().map(|s| s.path.clone()).collect();

        assert_eq!(skills.len(), 2);
        assert!(paths.iter().any(|p| p.contains(".claude")));
        assert!(paths.iter().any(|p| p.contains(".agents")));
    }

    #[test]
    fn scan_projects_finds_projects_with_supported_layouts() {
        let temp = tempfile::tempdir().expect("tempdir should be created");
        let root = temp.path();

        let claude_project = root.join("claude-project");
        fs::create_dir_all(claude_project.join(".claude").join("skills").join("a"))
            .expect("claude project should be created");

        let agents_project = root.join("agents-project");
        fs::create_dir_all(agents_project.join(".agents").join("skills").join("b"))
            .expect("agents project should be created");

        let results = scan_projects_in_dir(root, 2);
        assert_eq!(results.len(), 2);
        assert!(results.iter().any(|p| p.contains("claude-project")));
        assert!(results.iter().any(|p| p.contains("agents-project")));
    }
}
