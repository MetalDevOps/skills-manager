use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use tauri::State;

use crate::core::{error::AppError, installer, project_scanner, sync_engine};
use crate::core::skill_store::{ProjectRecord, SkillRecord, SkillStore};

const PROJECT_LAYOUTS: [&str; 2] = [".claude", ".agents"];

#[derive(Serialize)]
pub struct ProjectDto {
    pub id: String,
    pub name: String,
    pub path: String,
    pub sort_order: i32,
    pub skill_count: usize,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Serialize)]
pub struct ProjectSkillDocumentDto {
    pub skill_name: String,
    pub filename: String,
    pub content: String,
}

#[derive(Debug, Clone)]
struct ProjectLayoutRoots {
    skills_root: PathBuf,
    disabled_root: PathBuf,
}

fn project_to_dto(rec: &ProjectRecord) -> ProjectDto {
    let skill_count = project_scanner::read_project_skills(Path::new(&rec.path)).len();
    ProjectDto {
        id: rec.id.clone(),
        name: rec.name.clone(),
        path: rec.path.clone(),
        sort_order: rec.sort_order,
        skill_count,
        created_at: rec.created_at,
        updated_at: rec.updated_at,
    }
}

fn project_layout_roots(project_path: &Path) -> Vec<ProjectLayoutRoots> {
    PROJECT_LAYOUTS
        .iter()
        .map(|layout| {
            let root = project_path.join(layout);
            ProjectLayoutRoots {
                skills_root: root.join("skills"),
                disabled_root: root.join("skills-disabled"),
            }
        })
        .collect()
}

fn first_existing_skills_root(project_path: &Path) -> Option<ProjectLayoutRoots> {
    project_layout_roots(project_path)
        .into_iter()
        .find(|roots| roots.skills_root.is_dir())
}

fn find_skill_dir_in_project(
    project_path: &Path,
    skill_dir_name: &str,
) -> Result<(PathBuf, PathBuf), AppError> {
    let roots = project_layout_roots(project_path);
    for root in &roots {
        let enabled = root.skills_root.join(skill_dir_name);
        if enabled.is_dir() {
            ensure_dir_within_root(&enabled, &root.skills_root)?;
            return Ok((enabled, root.skills_root.clone()));
        }
    }
    for root in &roots {
        let disabled = root.disabled_root.join(skill_dir_name);
        if disabled.is_dir() {
            ensure_dir_within_root(&disabled, &root.disabled_root)?;
            return Ok((disabled, root.disabled_root.clone()));
        }
    }
    Err(AppError::not_found("Skill directory not found"))
}

fn ensure_safe_skill_dir_name(skill_dir_name: &str) -> Result<(), AppError> {
    if skill_dir_name.trim().is_empty() {
        return Err(AppError::invalid_input("Invalid skill directory name"));
    }
    let mut components = Path::new(skill_dir_name).components();
    let only = components
        .next()
        .ok_or_else(|| AppError::invalid_input("Invalid skill directory name"))?;
    if components.next().is_some() {
        return Err(AppError::invalid_input("Invalid skill directory name"));
    }
    if !matches!(only, Component::Normal(_)) {
        return Err(AppError::invalid_input("Invalid skill directory name"));
    }
    Ok(())
}

fn ensure_dir_within_root(path: &Path, root: &Path) -> Result<(), AppError> {
    let abs_path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let abs_root = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()?.join(root)
    };
    if !abs_path.starts_with(&abs_root) {
        return Err(AppError::invalid_input("Invalid skill directory path"));
    }
    Ok(())
}

fn slugify_skill_dir_name(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in name.chars().flat_map(|c| c.to_lowercase()) {
        let valid = ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.';
        if valid {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '_' || c == '.');
    if trimmed.is_empty() {
        "skill".to_string()
    } else {
        trimmed.to_string()
    }
}

fn source_ref_matches_skill_path(skill_path: &str, skill_canonical: Option<&PathBuf>, managed: &SkillRecord) -> bool {
    let Some(source_ref) = managed.source_ref.as_deref() else {
        return false;
    };
    if source_ref == skill_path {
        return true;
    }
    let Some(skill_canonical) = skill_canonical else {
        return false;
    };
    let Ok(source_canonical) = std::fs::canonicalize(source_ref) else {
        return false;
    };
    source_canonical == *skill_canonical
}

fn find_best_center_match<'a>(
    skill: &project_scanner::ProjectSkillInfo,
    all_managed: &'a [SkillRecord],
) -> Option<&'a SkillRecord> {
    let skill_hash = skill.content_hash.as_deref();
    let canonical_skill_path = std::fs::canonicalize(&skill.path).ok();

    all_managed
        .iter()
        .filter_map(|managed| {
            if source_ref_matches_skill_path(&skill.path, canonical_skill_path.as_ref(), managed) {
                return Some((managed, 3));
            }
            if skill_hash.is_some() && managed.content_hash.as_deref() == skill_hash {
                return Some((managed, 2));
            }
            let managed_dir_name = slugify_skill_dir_name(&managed.name);
            if managed_dir_name.eq_ignore_ascii_case(&skill.dir_name) {
                return Some((managed, 1));
            }
            None
        })
        .max_by_key(|(_, score)| *score)
        .map(|(managed, _)| managed)
}

fn find_source_ref_match<'a>(
    skill: &project_scanner::ProjectSkillInfo,
    all_managed: &'a [SkillRecord],
) -> Option<&'a SkillRecord> {
    find_best_center_match(skill, all_managed)
}

fn classify_sync_status(
    skill: &project_scanner::ProjectSkillInfo,
    managed: Option<&SkillRecord>,
) -> String {
    let Some(managed) = managed else {
        return "project_only".to_string();
    };

    if skill.content_hash.is_some() && managed.content_hash.as_deref() == skill.content_hash.as_deref() {
        return "in_sync".to_string();
    }

    let Some(project_modified_at) = skill.last_modified_at else {
        return "diverged".to_string();
    };

    let center_updated_at = managed.updated_at;
    let threshold_ms = 1_000;
    if project_modified_at > center_updated_at + threshold_ms {
        "project_newer".to_string()
    } else if center_updated_at > project_modified_at + threshold_ms {
        "center_newer".to_string()
    } else {
        "diverged".to_string()
    }
}

#[tauri::command]
pub async fn get_projects(store: State<'_, Arc<SkillStore>>) -> Result<Vec<ProjectDto>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let records = store.get_all_projects().map_err(AppError::db)?;
        Ok(records.iter().map(project_to_dto).collect())
    })
    .await?
}

#[tauri::command]
pub async fn add_project(store: State<'_, Arc<SkillStore>>, path: String) -> Result<ProjectDto, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let project_path = Path::new(&path);
        if !project_scanner::has_supported_project_skills_dir(project_path) {
            return Err(AppError::invalid_input(
                "Directory does not contain .claude/skills/ or .agents/skills/",
            ));
        }

        let name = project_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "unknown".to_string());

        let now = chrono::Utc::now().timestamp_millis();
        let record = ProjectRecord {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            path: path.clone(),
            sort_order: 0,
            created_at: now,
            updated_at: now,
        };

        store.insert_project(&record).map_err(AppError::db)?;
        Ok(project_to_dto(&record))
    })
    .await?
}

#[tauri::command]
pub async fn remove_project(store: State<'_, Arc<SkillStore>>, id: String) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        store.delete_project(&id).map_err(AppError::db)
    })
    .await?
}

#[tauri::command]
pub async fn scan_projects(root: String) -> Result<Vec<String>, AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        let root_path = Path::new(&root);
        if !root_path.is_dir() {
            return Err(AppError::invalid_input("Directory does not exist"));
        }
        Ok(project_scanner::scan_projects_in_dir(root_path, 4))
    })
    .await?
}

#[tauri::command]
pub async fn get_project_skills(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
) -> Result<Vec<project_scanner::ProjectSkillInfo>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let record = store
            .get_project_by_id(&project_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Project not found"))?;

        let mut skills = project_scanner::read_project_skills(Path::new(&record.path));

        let all_managed = store.get_all_skills().unwrap_or_default();
        for skill in &mut skills {
            let matched = find_best_center_match(skill, &all_managed);
            skill.in_center = matched.is_some();
            skill.center_skill_id = matched.map(|m| m.id.clone());
            skill.sync_status = classify_sync_status(skill, matched);
        }

        Ok(skills)
    })
    .await?
}

#[tauri::command]
pub async fn get_project_skill_document(
    project_path: String,
    skill_dir_name: String,
) -> Result<ProjectSkillDocumentDto, AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_safe_skill_dir_name(&skill_dir_name)?;
        let (skill_dir, _) = find_skill_dir_in_project(Path::new(&project_path), &skill_dir_name)?;

        let candidates = ["SKILL.md", "skill.md", "CLAUDE.md", "README.md"];
        for candidate in &candidates {
            let file_path = skill_dir.join(candidate);
            if file_path.is_file() {
                let content = std::fs::read_to_string(&file_path)?;
                return Ok(ProjectSkillDocumentDto {
                    skill_name: skill_dir_name,
                    filename: candidate.to_string(),
                    content,
                });
            }
        }

        Err(AppError::not_found("No document file found in skill directory"))
    })
    .await?
}

#[tauri::command]
pub async fn import_project_skill_to_center(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
    skill_dir_name: String,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        ensure_safe_skill_dir_name(&skill_dir_name)?;

        let record = store
            .get_project_by_id(&project_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Project not found"))?;

        let skills = project_scanner::read_project_skills(Path::new(&record.path));
        let skill = skills
            .iter()
            .find(|s| s.dir_name == skill_dir_name)
            .ok_or_else(|| AppError::not_found("Skill not found in project"))?;

        let source_path = PathBuf::from(&skill.path);
        let all_managed = store.get_all_skills().unwrap_or_default();
        if let Some(existing) = find_source_ref_match(skill, &all_managed) {
            let result =
                installer::install_from_local_to_destination(&source_path, Some(&existing.name), Path::new(&existing.central_path))
                    .map_err(AppError::io)?;
            store
                .update_skill_after_install(
                    &existing.id,
                    &existing.name,
                    result.description.as_deref(),
                    existing.source_revision.as_deref(),
                    existing.remote_revision.as_deref(),
                    Some(&result.content_hash),
                    "local_only",
                )
                .map_err(AppError::db)?;
            return Ok(());
        }

        let result = installer::install_from_local(&source_path, Some(&skill.name)).map_err(AppError::io)?;

        let active = store.get_active_scenario_id().ok().flatten();
        let now = chrono::Utc::now().timestamp_millis();
        let id = uuid::Uuid::new_v4().to_string();

        let skill_record = SkillRecord {
            id: id.clone(),
            name: result.name.clone(),
            description: result.description.clone(),
            source_type: "local".to_string(),
            source_ref: Some(skill.path.clone()),
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: result.central_path.to_string_lossy().to_string(),
            content_hash: Some(result.content_hash.clone()),
            enabled: true,
            created_at: now,
            updated_at: now,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: Some(now),
            last_check_error: None,
        };

        store.insert_skill(&skill_record).map_err(AppError::db)?;

        if let Some(scenario_id) = active.as_deref() {
            store
                .add_skill_to_scenario(scenario_id, &id)
                .map_err(AppError::db)?;
        }

        Ok(())
    })
    .await?
}

#[tauri::command]
pub async fn update_project_skill_to_center(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
    skill_dir_name: String,
) -> Result<(), AppError> {
    import_project_skill_to_center(store, project_id, skill_dir_name).await
}

#[tauri::command]
pub fn slugify_skill_names(names: Vec<String>) -> Vec<String> {
    names.iter().map(|n| slugify_skill_dir_name(n)).collect()
}

#[tauri::command]
pub async fn export_skill_to_project(
    store: State<'_, Arc<SkillStore>>,
    skill_id: String,
    project_id: String,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let project = store
            .get_project_by_id(&project_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Project not found"))?;

        let skill = store
            .get_skill_by_id(&skill_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Skill not found"))?;

        let dir_name = slugify_skill_dir_name(&skill.name);
        ensure_safe_skill_dir_name(&dir_name)?;

        let project_path = Path::new(&project.path);
        let preferred_roots = first_existing_skills_root(project_path)
            .ok_or_else(|| AppError::invalid_input("Project does not contain a supported skills directory"))?;

        let target_dir = preferred_roots.skills_root.join(&dir_name);

        ensure_dir_within_root(&target_dir, &preferred_roots.skills_root)?;

        for roots in project_layout_roots(project_path) {
            if roots.skills_root.join(&dir_name).exists() || roots.disabled_root.join(&dir_name).exists() {
                return Err(AppError::invalid_input(format!(
                    "Skill \"{}\" already exists in this project",
                    skill.name
                )));
            }
        }

        if target_dir.exists() {
            return Err(AppError::invalid_input(format!("Skill \"{}\" already exists in this project", skill.name)));
        }

        let source = PathBuf::from(&skill.central_path);
        sync_engine::sync_skill(&source, &target_dir, sync_engine::SyncMode::Copy)
            .map_err(AppError::io)?;

        Ok(())
    })
    .await?
}

#[tauri::command]
pub async fn update_project_skill_from_center(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
    skill_dir_name: String,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        ensure_safe_skill_dir_name(&skill_dir_name)?;

        let record = store
            .get_project_by_id(&project_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Project not found"))?;

        let skills = project_scanner::read_project_skills(Path::new(&record.path));
        let skill = skills
            .iter()
            .find(|s| s.dir_name == skill_dir_name)
            .ok_or_else(|| AppError::not_found("Skill not found in project"))?;

        let all_managed = store.get_all_skills().unwrap_or_default();
        let managed =
            find_best_center_match(skill, &all_managed).ok_or_else(|| AppError::not_found("No matching skill in center"))?;

        let target_path = PathBuf::from(&skill.path);
        let mut path_is_valid = false;
        for roots in project_layout_roots(Path::new(&record.path)) {
            if target_path.starts_with(&roots.skills_root) {
                ensure_dir_within_root(&target_path, &roots.skills_root)?;
                path_is_valid = true;
                break;
            }
            if target_path.starts_with(&roots.disabled_root) {
                ensure_dir_within_root(&target_path, &roots.disabled_root)?;
                path_is_valid = true;
                break;
            }
        }
        if !path_is_valid {
            return Err(AppError::invalid_input("Invalid skill directory path"));
        }

        let source = PathBuf::from(&managed.central_path);
        sync_engine::sync_skill(&source, &target_path, sync_engine::SyncMode::Copy).map_err(AppError::io)?;
        Ok(())
    })
    .await?
}

#[tauri::command]
pub async fn toggle_project_skill(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
    skill_dir_name: String,
    enabled: bool,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        ensure_safe_skill_dir_name(&skill_dir_name)?;

        let record = store
            .get_project_by_id(&project_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Project not found"))?;

        let roots = project_layout_roots(Path::new(&record.path));

        if enabled {
            let maybe_roots = roots
                .iter()
                .find(|r| r.disabled_root.join(&skill_dir_name).is_dir())
                .ok_or_else(|| AppError::not_found("Skill directory not found in skills-disabled"))?;
            let from = maybe_roots.disabled_root.join(&skill_dir_name);
            let to = maybe_roots.skills_root.join(&skill_dir_name);
            ensure_dir_within_root(&from, &maybe_roots.disabled_root)?;
            if to.exists() {
                return Err(AppError::invalid_input("Skill already exists in skills directory"));
            }
            std::fs::rename(&from, &to)?;
        } else {
            let maybe_roots = roots
                .iter()
                .find(|r| r.skills_root.join(&skill_dir_name).is_dir())
                .ok_or_else(|| AppError::not_found("Skill directory not found"))?;
            let from = maybe_roots.skills_root.join(&skill_dir_name);
            let to = maybe_roots.disabled_root.join(&skill_dir_name);
            ensure_dir_within_root(&from, &maybe_roots.skills_root)?;
            std::fs::create_dir_all(&maybe_roots.disabled_root)?;
            if to.exists() {
                return Err(AppError::invalid_input("Skill already exists in skills-disabled directory"));
            }
            std::fs::rename(&from, &to)?;
        }

        Ok(())
    })
    .await?
}

#[tauri::command]
pub async fn delete_project_skill(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
    skill_dir_name: String,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        ensure_safe_skill_dir_name(&skill_dir_name)?;

        let record = store
            .get_project_by_id(&project_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Project not found"))?;

        let (target, target_root) = find_skill_dir_in_project(Path::new(&record.path), &skill_dir_name)?;

        ensure_dir_within_root(&target, &target_root)?;
        std::fs::remove_dir_all(&target)?;
        Ok(())
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::{find_skill_dir_in_project, first_existing_skills_root, project_layout_roots};
    use std::fs;

    #[test]
    fn first_existing_skills_root_prefers_claude_then_agents() {
        let temp = tempfile::tempdir().expect("tempdir should be created");
        let project = temp.path().join("project");

        fs::create_dir_all(project.join(".agents").join("skills")).expect("agents skills root should exist");
        let agents_root = first_existing_skills_root(&project).expect("agents root should be selected");
        assert!(agents_root.skills_root.ends_with(".agents/skills"));

        fs::create_dir_all(project.join(".claude").join("skills")).expect("claude skills root should exist");
        let preferred_root = first_existing_skills_root(&project).expect("claude root should be selected");
        assert!(preferred_root.skills_root.ends_with(".claude/skills"));
    }

    #[test]
    fn find_skill_dir_supports_agents_and_disabled_roots() {
        let temp = tempfile::tempdir().expect("tempdir should be created");
        let project = temp.path().join("project");
        fs::create_dir_all(project.join(".agents").join("skills-disabled").join("demo"))
            .expect("disabled agents skill dir should exist");

        let (dir, root) = find_skill_dir_in_project(&project, "demo").expect("skill should be found");
        assert!(dir.ends_with(".agents/skills-disabled/demo"));
        assert!(root.ends_with(".agents/skills-disabled"));
    }

    #[test]
    fn project_layout_roots_includes_claude_and_agents() {
        let temp = tempfile::tempdir().expect("tempdir should be created");
        let roots = project_layout_roots(temp.path());
        assert_eq!(roots.len(), 2);
        assert!(roots[0].skills_root.ends_with(".claude/skills"));
        assert!(roots[1].skills_root.ends_with(".agents/skills"));
    }
}
