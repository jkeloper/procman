// Script CRUD commands — scripts live inline inside their parent project.
//
// LEARN (nested collection mutation):
//   - Scripts are `Vec<Script>` inside `Project`. To mutate, we find the
//     parent Project first via iter_mut().find(|p| p.id == project_id),
//     then manipulate its `scripts` Vec. This is simpler than a flat
//     `scripts: Vec<(project_id, Script)>` at the cost of one lookup.
//   - `Option::ok_or_else` converts `Option<T>` into `Result<T, E>` with
//     a lazily-constructed error — use over `.ok_or` when the error value
//     requires allocation (e.g. format!).

use crate::process::ProcessManager;
use crate::state::AppState;
use crate::types::{PortSpec, ScheduleSpec, Script};
use std::collections::HashSet;
use std::sync::Arc;
use uuid::Uuid;

/// S1: Validate and canonicalize a list of PortSpecs.
///
/// - Rejects empty or overly long names, rejects duplicates within one script.
/// - Rejects invalid characters. Defaults bind if empty.
///
/// Returns a normalized Vec (clone-with-defaults) or an error message.
pub(crate) fn validate_ports(input: &[PortSpec]) -> Result<Vec<PortSpec>, String> {
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut out = Vec::with_capacity(input.len());
    for p in input {
        let name = p.name.trim().to_string();
        if name.is_empty() {
            return Err("port name cannot be empty".into());
        }
        if name.len() > 32 {
            return Err(format!("port name '{name}' exceeds 32 chars"));
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(format!(
                "port name '{name}' has invalid chars (allowed: a-zA-Z0-9_-)"
            ));
        }
        if !seen_names.insert(name.clone()) {
            return Err(format!("duplicate port name '{name}'"));
        }
        if p.number == 0 {
            return Err("port number 0 is reserved".to_string());
        }
        let bind = if p.bind.trim().is_empty() {
            "127.0.0.1".to_string()
        } else {
            p.bind.clone()
        };
        out.push(PortSpec {
            name,
            number: p.number,
            bind,
            optional: p.optional,
            note: p.note.clone().filter(|s| !s.trim().is_empty()),
        });
    }
    Ok(out)
}

fn normalize_schedule(input: Option<ScheduleSpec>) -> Result<Option<ScheduleSpec>, String> {
    let Some(mut spec) = input else {
        return Ok(None);
    };
    spec.cron = spec.cron.trim().to_string();
    if spec.cron.is_empty() {
        return if spec.enabled {
            Err("schedule cron cannot be empty".to_string())
        } else {
            Ok(None)
        };
    }
    crate::scheduler::validate_cron_expr(&spec.cron)?;
    Ok(Some(spec))
}

#[tauri::command]
pub async fn list_scripts(
    project_id: String,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<Vec<Script>, String> {
    let guard = state.config.lock().await;
    let proj = guard
        .projects
        .iter()
        .find(|p| p.id == project_id)
        .ok_or_else(|| format!("project not found: {project_id}"))?;
    Ok(proj.scripts.clone())
}

#[tauri::command]
pub async fn create_script(
    project_id: String,
    name: String,
    command: String,
    ports: Option<Vec<PortSpec>>,
    auto_restart: bool,
    env_file: Option<String>,
    depends_on: Option<Vec<String>>,
    schedule: Option<ScheduleSpec>,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<Script, String> {
    if name.trim().is_empty() {
        return Err("name cannot be empty".into());
    }
    if command.trim().is_empty() {
        return Err("command cannot be empty".into());
    }
    let trimmed_name = name.trim().to_string();
    let trimmed_cmd = command.trim().to_string();

    // Dedup within the same project: same (name) OR same (command) is rejected.
    {
        let guard = state.config.lock().await;
        let proj = guard
            .projects
            .iter()
            .find(|p| p.id == project_id)
            .ok_or_else(|| format!("project not found: {project_id}"))?;
        if proj.scripts.iter().any(|s| s.name == trimmed_name) {
            return Err(format!("script with name '{trimmed_name}' already exists"));
        }
        if proj.scripts.iter().any(|s| s.command == trimmed_cmd) {
            return Err("script with identical command already exists".to_string());
        }
    }

    // `ports` is the single authoritative declared-port source.
    let validated_ports = validate_ports(&ports.unwrap_or_default())?;
    let schedule = normalize_schedule(schedule)?;

    let script = Script {
        id: Uuid::new_v4().to_string(),
        name: trimmed_name,
        command: trimmed_cmd,
        ports: validated_ports,
        auto_restart,
        auto_restart_policy: None,
        env_file: env_file.filter(|s| !s.trim().is_empty()),
        schedule,
        depends_on: depends_on.unwrap_or_default(),
    };
    let to_return = script.clone();
    let found = state
        .mutate(|cfg| {
            if let Some(proj) = cfg.projects.iter_mut().find(|p| p.id == project_id) {
                proj.scripts.push(script);
                true
            } else {
                false
            }
        })
        .await
        .map_err(|e| e.to_string())?;
    if !found {
        return Err(format!("project not found: {project_id}"));
    }
    Ok(to_return)
}

#[tauri::command]
pub async fn update_script(
    project_id: String,
    id: String,
    name: Option<String>,
    command: Option<String>,
    ports: Option<Vec<PortSpec>>, // S1: None = don't change, Some(vec) = replace (empty clears)
    auto_restart: Option<bool>,
    env_file: Option<Option<String>>, // Some(None) = clear, None = don't change
    depends_on: Option<Vec<String>>,  // S4: None = don't change, Some(vec) = replace
    schedule: Option<Option<ScheduleSpec>>, // Some(None) = clear, None = don't change
    state: tauri::State<'_, Arc<AppState>>,
    pm: tauri::State<'_, ProcessManager>,
) -> Result<Script, String> {
    // Validate ports up front so we can bail without mutating state.
    let validated_ports = match ports {
        Some(v) => Some(validate_ports(&v)?),
        None => None,
    };
    let validated_schedule = match schedule {
        Some(value) => Some(normalize_schedule(value)?),
        None => None,
    };

    let result = state
        .mutate(|cfg| {
            let proj = cfg.projects.iter_mut().find(|p| p.id == project_id)?;
            let script = proj.scripts.iter_mut().find(|s| s.id == id)?;
            if let Some(n) = name {
                script.name = n.trim().to_string();
            }
            if let Some(c) = command {
                script.command = c.trim().to_string();
            }
            if let Some(pts) = validated_ports {
                // Replace declared ports — ports[] is authoritative.
                script.ports = pts;
            }
            if let Some(a) = auto_restart {
                script.auto_restart = a;
            }
            if let Some(ef) = env_file {
                script.env_file = ef.filter(|s| !s.trim().is_empty());
            }
            if let Some(schedule) = validated_schedule {
                script.schedule = schedule;
            }
            if let Some(deps) = depends_on {
                script.depends_on = deps;
            }
            Some(script.clone())
        })
        .await
        .map_err(|e| e.to_string())?;
    let script = result.ok_or_else(|| format!("script not found: {project_id}/{id}"))?;
    pm.set_auto_restart(&id, script.auto_restarts());
    Ok(script)
}

#[tauri::command]
pub async fn reorder_scripts(
    project_id: String,
    ids: Vec<String>,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state
        .mutate(|cfg| {
            let Some(proj) = cfg.projects.iter_mut().find(|p| p.id == project_id) else {
                return;
            };
            let mut reordered = Vec::with_capacity(ids.len());
            for id in &ids {
                if let Some(pos) = proj.scripts.iter().position(|s| s.id == *id) {
                    reordered.push(proj.scripts.remove(pos));
                }
            }
            // Append any scripts not mentioned in ids (safety)
            reordered.append(&mut proj.scripts);
            proj.scripts = reordered;
        })
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn delete_script(
    project_id: String,
    id: String,
    state: tauri::State<'_, Arc<AppState>>,
    pm: tauri::State<'_, ProcessManager>,
) -> Result<(), String> {
    // Kill any running process for this script first (B4 orphan cleanup).
    let _ = pm.kill(&id).await;
    // WS5: the script is being deleted — drop it from the session-restore set
    // so a removed script is never proposed for restore next launch.
    pm.runtime_store().mark_running(&id, false).await;
    // Idempotent delete: if the script (or its parent project) is
    // already gone, treat as success.
    state
        .mutate(|cfg| {
            if let Some(proj) = cfg.projects.iter_mut().find(|p| p.id == project_id) {
                proj.scripts.retain(|s| s.id != id);
            }
            for group in cfg.groups.iter_mut() {
                group
                    .members
                    .retain(|m| !(m.project_id == project_id && m.script_id == id));
            }
        })
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Lab;
    use crate::types::AutoRestartPolicy;
    use serde_json::{json, Value};
    use tauri::test::{get_ipc_response, mock_builder, mock_context, noop_assets, INVOKE_KEY};

    /// A script with every optional field set.
    fn script(lab: &Lab) -> Script {
        Script {
            env_file: Some(".env.local".into()),
            schedule: Some(ScheduleSpec {
                enabled: true,
                cron: "0 2 * * *".into(),
            }),
            auto_restart_policy: Some(AutoRestartPolicy::default()),
            depends_on: vec!["db".into()],
            ..lab.script("nightly", "echo hi")
        }
    }

    /// Send `changes` the way the window does, and return the script as it is saved then.
    fn save(changes: Value) -> Script {
        let lab = Lab::new();
        let state = Arc::new(lab.state(lab.config(vec![script(&lab)])));
        let app = mock_builder()
            .enable_macos_default_menu(false)
            .manage(Arc::clone(&state))
            .manage(lab.pm.clone())
            .invoke_handler(tauri::generate_handler![update_script])
            .build(mock_context(noop_assets()))
            .unwrap();
        let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let mut body = json!({ "projectId": "lab", "id": "nightly" });
        let changes = changes.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(changes);
        let request = tauri::webview::InvokeRequest {
            cmd: "update_script".into(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            url: "tauri://localhost".parse().unwrap(),
            body: tauri::ipc::InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: INVOKE_KEY.to_string(),
        };
        get_ipc_response(&window, request).expect("the command must succeed");
        let saved = state.config.blocking_lock().projects[0].scripts[0].clone();
        saved
    }

    #[test]
    fn switching_the_schedule_off_is_saved() {
        assert_eq!(save(json!({ "schedule": null })).schedule, None);
    }

    #[test]
    fn emptying_the_env_file_is_saved() {
        assert_eq!(save(json!({ "envFile": null })).env_file, None);
    }

    #[test]
    fn a_restart_policy_is_saved() {
        let off = json!({ "enabled": false, "max_retries": 3, "backoff_ms": 200, "jitter_ms": 0 });
        let saved = save(json!({ "autoRestartPolicy": off }));
        assert_eq!(
            serde_json::to_value(saved.auto_restart_policy).unwrap(),
            off
        );

        assert_eq!(
            save(json!({ "autoRestartPolicy": null })).auto_restart_policy,
            None
        );
    }

    #[test]
    fn what_is_not_sent_stays_as_it_is() {
        let before = script(&Lab::new());
        let expected = Script {
            name: "weekly".into(),
            ..before
        };
        assert_eq!(save(json!({ "name": "weekly" })), expected);
    }
}
