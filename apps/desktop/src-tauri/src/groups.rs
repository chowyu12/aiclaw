use std::{
    collections::HashSet,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Map, Value, json};

pub(crate) fn mark_scheduled(saved: &mut Value, session: &str) -> bool {
    let assignments = record(saved, "assignments");
    if assignments.contains_key(session) {
        return false;
    }
    assignments.insert(session.into(), json!("__scheduled__"));
    true
}

pub(crate) fn normalize(mut saved: Map<String, Value>) -> Value {
    if !saved.get("groups").is_some_and(Value::is_array) {
        saved.insert("groups".into(), json!([]));
    }
    for key in ["assignments", "collapsed", "seenAt"] {
        if !saved.get(key).is_some_and(Value::is_object) {
            saved.insert(key.into(), json!({}));
        }
    }
    Value::Object(saved)
}

pub(crate) fn adopt_workspace<'a>(saved: &Value, request: &'a Value) -> Option<&'a str> {
    let id = request["id"].as_str()?;
    (request["action"] == "saveProject" && !groups(saved).iter().any(|group| group["id"] == id))
        .then(|| id.strip_prefix("workspace:"))
        .flatten()
        .filter(|path| Path::new(path).is_absolute())
}

pub(crate) fn project_workspace<'a>(
    saved: &'a Value,
    project: &str,
    chosen: &'a Value,
    default: &'a Path,
) -> Result<&'a Path, String> {
    let group = groups(saved)
        .iter()
        .find(|group| group["id"] == project)
        .ok_or("项目不存在")?;
    let directories = group["directories"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let selected = match chosen {
        Value::Null => "",
        Value::String(path) => path.trim(),
        _ => return Err("项目工作区无效".into()),
    };
    if !selected.is_empty() {
        if !directories.iter().any(|directory| directory == selected) {
            return Err("请选择此项目已配置的目录".into());
        }
        return Ok(Path::new(selected));
    }
    Ok(directories
        .first()
        .and_then(Value::as_str)
        .map(Path::new)
        .unwrap_or(default))
}

pub(crate) fn apply(saved: &mut Value, request: &Value, sessions: &[Value]) -> Result<(), String> {
    match request["action"].as_str() {
        Some("saveProject") => {
            let name = required_string(request, "name", 200)?.trim();
            let mut seen = HashSet::new();
            let directories = request["directories"].as_array().ok_or("项目目录无效")?;
            let mut paths = Vec::new();
            for path in directories {
                let path = path.as_str().ok_or("项目目录无效")?.trim();
                if path.is_empty() || !seen.insert(path) {
                    continue;
                }
                if !Path::new(path).is_absolute() || path.contains('\0') {
                    return Err("项目目录必须使用绝对路径".into());
                }
                paths.push(path);
            }
            if paths.len() > 30 {
                return Err("一个项目最多支持 30 个目录".into());
            }
            let id = match &request["id"] {
                Value::Null => fresh_id("p")?,
                Value::String(id)
                    if id.starts_with("p_")
                        || id.starts_with("g_")
                        || id
                            .strip_prefix("workspace:")
                            .is_some_and(|path| Path::new(path).is_absolute()) =>
                {
                    required_string(request, "id", 8192)?.to_owned()
                }
                _ => return Err("项目 ID 无效".into()),
            };
            if let Some(workspace) = adopt_workspace(saved, request) {
                let projects: HashSet<_> = groups(saved)
                    .iter()
                    .filter(|group| group["directories"].is_array())
                    .filter_map(|group| group["id"].as_str().map(str::to_owned))
                    .collect();
                let assignments = record(saved, "assignments");
                for session in sessions
                    .iter()
                    .filter(|session| session["workdir"] == workspace)
                {
                    if let Some(session_id) = session["id"].as_str()
                        && !assignments
                            .get(session_id)
                            .and_then(Value::as_str)
                            .is_some_and(|group| projects.contains(group))
                    {
                        assignments.insert(session_id.into(), json!(id));
                    }
                }
            }
            let project = json!({"id":id,"name":name,"directories":paths});
            let list = saved["groups"].as_array_mut().unwrap();
            if let Some(entry) = list.iter_mut().find(|entry| entry["id"] == id) {
                *entry = project;
            } else {
                list.push(project);
            }
        }
        Some("create") => {
            let name = required_string(request, "name", 200)?.trim();
            saved["groups"]
                .as_array_mut()
                .unwrap()
                .push(json!({"id":fresh_id("g")?,"name":name}));
        }
        Some("rename") => {
            let id = required_string(request, "groupId", 8192)?;
            let name = request["name"].as_str().ok_or("分组名称无效")?.trim();
            if !name.is_empty() {
                required_string(request, "name", 200)?;
                if let Some(group) = saved["groups"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|entry| entry["id"] == id)
                {
                    group["name"] = json!(name);
                }
            }
        }
        Some("remove") => {
            let id = required_string(request, "groupId", 8192)?;
            saved["groups"]
                .as_array_mut()
                .unwrap()
                .retain(|group| group["id"] != id);
            record(saved, "assignments").retain(|_, group| group != id);
            record(saved, "collapsed").remove(id);
            record(saved, "seenAt").remove(id);
        }
        Some("collapse") => {
            let id = required_string(request, "groupId", 8192)?;
            let collapsed = request["collapsed"].as_bool().ok_or("折叠状态无效")?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|error| error.to_string())?;
            record(saved, "collapsed").insert(id.into(), json!(collapsed));
            record(saved, "seenAt").insert(id.into(), json!(now.as_millis() as u64));
        }
        Some("assign") => {
            let session = required_string(request, "sessionId", 512)?;
            if request.get("groupId") == Some(&Value::Null) {
                record(saved, "assignments").remove(session);
            } else {
                let id = required_string(request, "groupId", 8192)?;
                if !groups(saved).iter().any(|group| group["id"] == id) {
                    return Err("分组不存在".into());
                }
                record(saved, "assignments").insert(session.into(), json!(id));
            }
        }
        _ => return Err("未知分组操作".into()),
    }
    Ok(())
}

fn groups(saved: &Value) -> &[Value] {
    saved["groups"].as_array().unwrap()
}

fn record<'a>(saved: &'a mut Value, key: &str) -> &'a mut Map<String, Value> {
    saved[key].as_object_mut().unwrap()
}

fn required_string<'a>(request: &'a Value, field: &str, max: usize) -> Result<&'a str, String> {
    request[field]
        .as_str()
        .filter(|value| {
            !value.trim().is_empty()
                && !value.contains('\0')
                && value.trim().encode_utf16().count() <= max
        })
        .ok_or_else(|| format!("分组参数无效：{field}"))
}

fn fresh_id(prefix: &str) -> Result<String, String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    Ok(format!("{prefix}_{}", hex::encode(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduled_session_label_does_not_replace_a_project() {
        let mut saved = normalize(Map::new());
        record(&mut saved, "assignments").insert("in_project".into(), json!("p_keep"));
        assert!(mark_scheduled(&mut saved, "scheduled"));
        assert!(!mark_scheduled(&mut saved, "scheduled"));
        assert!(!mark_scheduled(&mut saved, "in_project"));
        assert_eq!(
            saved["assignments"],
            json!({"scheduled":"__scheduled__", "in_project":"p_keep"})
        );
    }

    #[test]
    fn desktop_groups_adopt_sessions_and_preserve_existing_project_membership() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().to_str().unwrap();
        let id = format!("workspace:{workspace}");
        let mut saved = normalize(
            json!({
                "groups":[{"id":"p_keep","name":"Keep","directories":[]}],
                "assignments":{"s_assigned":"p_keep"},
                "collapsed":{"p_keep":true}
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let request = json!({"action":"saveProject","id":id,"name":" Project ","directories":[workspace, workspace]});
        assert_eq!(adopt_workspace(&saved, &request), Some(workspace));
        apply(
            &mut saved,
            &request,
            &[
                json!({"id":"s_new","workdir":workspace}),
                json!({"id":"s_assigned","workdir":workspace}),
                json!({"id":"s_other","workdir":"unrelated"}),
            ],
        )
        .unwrap();
        assert_eq!(
            saved["assignments"],
            json!({"s_new":id,"s_assigned":"p_keep"})
        );
        assert_eq!(saved["groups"][1]["directories"], json!([workspace]));
        assert_eq!(saved["groups"][1]["name"], "Project");
        assert_eq!(
            project_workspace(&saved, &id, &Value::Null, Path::new("fallback")).unwrap(),
            Path::new(workspace)
        );
        assert!(project_workspace(&saved, &id, &json!("another"), Path::new("fallback")).is_err());
        assert!(project_workspace(&saved, "missing", &Value::Null, Path::new("fallback")).is_err());
        assert_eq!(adopt_workspace(&saved, &request), None);
        apply(
            &mut saved,
            &json!({"action":"collapse","groupId":id,"collapsed":true}),
            &[],
        )
        .unwrap();
        assert!(saved["seenAt"][&id].as_u64().unwrap() > 0);
        apply(&mut saved, &json!({"action":"remove","groupId":id}), &[]).unwrap();
        assert_eq!(saved["groups"].as_array().unwrap().len(), 1);
        assert_eq!(saved["assignments"], json!({"s_assigned":"p_keep"}));
        assert_eq!(saved["collapsed"], json!({"p_keep":true}));
    }
}
