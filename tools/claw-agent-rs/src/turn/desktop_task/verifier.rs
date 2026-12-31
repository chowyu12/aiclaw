//! Only explicit, exact transitions on a unique control count. Missing or
//! ambiguous evidence falls back to the existing visual verification request.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Expected {
    Checked {
        title: String,
        checked: bool,
    },
    Tab {
        title: String,
    },
    Choice {
        title: String,
        value: String,
    },
    Input {
        title: String,
        value: String,
    },
    Search {
        title: String,
        query: String,
        result: String,
    },
    Window {
        title: String,
        open: bool,
    },
}

fn digest(text: &str) -> String {
    STANDARD.encode(Sha256::digest(text.as_bytes()))
}

pub(super) fn sanitize(rows: &mut [Value]) {
    for row in rows {
        if let Some(map) = row.as_object_mut() {
            map.retain(|k, _| !k.starts_with('_'));
        }
    }
}

fn unique<'a>(rows: &'a [Value], title: &str) -> Option<&'a Value> {
    if title.trim().is_empty() || title.chars().count() >= 96 {
        return None;
    }
    let mut matches = rows.iter().filter(|r| r["title"] == title);
    let row = matches.next()?;
    (matches.next().is_none() && row["enabled"] == true).then_some(row)
}

fn windows(rows: &[Value], title: &str) -> Option<usize> {
    let names = rows.first()?["_windows"].as_array()?;
    if names.is_empty() || names.iter().any(|n| !n.is_string()) {
        return None;
    }
    let hash = digest(title);
    Some(names.iter().filter(|n| **n == hash).count())
}

pub(super) fn verify(goal: &str, before: &[Value], after: &[Value], action: &str) -> bool {
    if before.is_empty() || after.is_empty() || before.len() >= 80 || after.len() >= 80 {
        return false;
    }
    let Some((_, raw)) = goal.rsplit_once("Expected AX:") else {
        return ax_result(goal, before, after);
    };
    let Ok(expected) = serde_json::from_str::<Expected>(raw.trim()) else {
        return false;
    };
    let title = match &expected {
        Expected::Window { title, open } => {
            return !title.trim().is_empty()
                && windows(before, title) == Some(usize::from(!open))
                && windows(after, title) == Some(usize::from(*open));
        }
        Expected::Checked { title, .. }
        | Expected::Tab { title }
        | Expected::Search { title, .. }
        | Expected::Choice { title, .. }
        | Expected::Input { title, .. } => title,
    };
    let (Some(old), Some(new)) = (unique(before, title), unique(after, title)) else {
        return false;
    };
    if old["role"] != new["role"] {
        return false;
    }
    let role = old["role"].as_str().unwrap_or_default();
    let transition = |key: &str, state: bool| old[key] == !state && new[key] == state;
    let changed = |key: &str, text: &str| {
        !text.is_empty() && old[key].is_string() && old[key] != new[key] && new[key] == digest(text)
    };
    match expected {
        Expected::Checked { checked, .. } => {
            matches!(role, "AXSwitch" | "AXCheckBox" | "AXRadioButton")
                && hit(old, action)
                && transition("checked", checked)
        }
        Expected::Tab { .. } => {
            matches!(role, "AXTab" | "AXRadioButton" | "AXButton")
                && hit(old, action)
                && transition("selected", true)
        }
        Expected::Choice { value, .. } => role == "AXPopUpButton" && changed("_choiceHash", &value),
        Expected::Input { value, .. } => {
            focused_field(before) == Some(old)
                && focused_field(after) == Some(new)
                && action
                    .strip_prefix("type ")
                    .and_then(|s| serde_json::from_str::<String>(s).ok())
                    .as_ref()
                    == Some(&value)
                && changed("_inputHash", &value)
        }
        Expected::Search { query, result, .. } => {
            let found = |r: &&Value| {
                r["role"] == "AXStaticText"
                    && r["value"].as_str().or_else(|| r["title"].as_str()) == Some(result.as_str())
            };
            role == "AXSearchField"
                && !query.is_empty()
                && !result.is_empty()
                && result.chars().count() < 96
                && new["_inputHash"] == digest(&query)
                && !before.iter().any(|r| found(&r))
                && after.iter().filter(found).count() == 1
        }
        Expected::Window { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn search_requires_query_and_new_result() {
        let field = json!({"role":"AXSearchField","title":"Find","enabled":true,"_inputHash":digest("cat")});
        let result = json!({"role":"AXStaticText","value":"Cat.png"});
        let goal =
            r#"Expected AX: {"kind":"search","title":"Find","query":"cat","result":"Cat.png"}"#;
        let after = [field.clone(), result];
        assert!(verify(
            goal,
            std::slice::from_ref(&field),
            &after,
            "press Return"
        ));
        assert!(!verify(goal, &after, &after, "press Return"));
        assert!(!verify(
            &goal.replace("cat", "dog"),
            std::slice::from_ref(&field),
            &after,
            "press Return"
        ));
    }

    #[test]
    fn exact_control_and_private_input_transitions() {
        let check = |expected: Value, a: Value, b: Value, action: &str| {
            verify(
                &format!("Task. Expected AX: {expected}"),
                &[a],
                &[b],
                action,
            )
        };
        let row = json!({"role":"AXSwitch","title":"Sync","enabled":true,"x":2,"y":2,"w":5,"h":5,"checked":false});
        let mut new = row.clone();
        new["checked"] = json!(true);
        let switch = json!({"kind":"checked","title":"Sync","checked":true});
        assert!(check(switch.clone(), row.clone(), new.clone(), "click 3 3"));
        assert!(!check(
            switch.clone(),
            row.clone(),
            new.clone(),
            "click 30 3"
        ));
        assert!(!verify(
            &format!("Expected AX: {switch}"),
            &[row.clone(), row.clone()],
            &[new.clone()],
            "click 3 3"
        ));
        let mut tab = row.clone();
        tab["role"] = json!("AXTab");
        tab["selected"] = json!(false);
        let mut selected = tab.clone();
        selected["selected"] = json!(true);
        assert!(check(
            json!({"kind":"tab","title":"Sync"}),
            tab,
            selected,
            "click 3 3"
        ));
        let mut field = json!({"role":"AXTextField","title":"City","enabled":true,"focused":true,"_inputHash":digest("")});
        let mut filled = field.clone();
        filled["_inputHash"] = json!(digest("杭州"));
        let input = json!({"kind":"input","title":"City","value":"杭州"});
        assert!(check(
            input.clone(),
            field.clone(),
            filled.clone(),
            "type \"杭州\""
        ));
        assert!(!check(
            input,
            field.clone(),
            filled.clone(),
            "type \"上海\""
        ));
        field["role"] = json!("AXPopUpButton");
        filled["role"] = json!("AXPopUpButton");
        field["_choiceHash"] = json!(digest("NY"));
        filled["_choiceHash"] = json!(digest("LA"));
        assert!(check(
            json!({"kind":"choice","title":"City","value":"LA"}),
            field,
            filled.clone(),
            "press Return"
        ));
        let a = json!({"_windows":[digest("Main")]});
        let b = json!({"_windows":[digest("Main"),digest("Settings")]});
        assert!(check(
            json!({"kind":"window","title":"Settings","open":true}),
            a.clone(),
            b.clone(),
            "click 1 1"
        ));
        assert!(check(
            json!({"kind":"window","title":"Settings","open":false}),
            b.clone(),
            a,
            "press Escape"
        ));
        let mut rows = [filled, b];
        sanitize(&mut rows);
        assert!(
            rows.iter()
                .all(|r| r.as_object().unwrap().keys().all(|k| !k.starts_with('_')))
        );
    }
}
