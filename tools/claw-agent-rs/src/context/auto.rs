// Local reduction of the model checkpoint only. The transcript is immutable.
use super::{
    Connection, Path, TransactionBehavior, Value, archivable, json, open_existing_for_write,
    params, snapshot,
};
use std::collections::{HashMap, HashSet};

fn screenshot(message: &Value) -> bool {
    if message["contextPreviewsArchived"] == true {
        return false;
    }
    if message["Role"] != "tool" {
        return message["Shown"]["Hidden"] == true
            && crate::chat_model::is_legacy_tool_preview(message);
    }
    // Preview suppression is per message. Keep mixed groups containing other images.
    let sampling = &message["sampling"];
    let children = sampling["codeChildren"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|child| (child, &child["content"]));
    let mut found = false;
    for (source, items) in std::iter::once((sampling, &message["outputContent"])).chain(children) {
        for item in items.as_array().into_iter().flatten() {
            match item["type"].as_str() {
                Some("image")
                    if matches!(
                        source["toolName"].as_str(),
                        Some(
                            "browser_screenshot" | "computer_observe" | "computer_get_window_state"
                        )
                    ) =>
                {
                    found = true
                }
                Some("image" | "generatedImage") => return false,
                _ => {}
            }
        }
    }
    found
}

fn read_only(item: &Value) -> bool {
    item["toolFailed"] == false
        && matches!(
            item["toolName"].as_str(),
            Some(
                "read_file"
                    | "search_files"
                    | "list_dir"
                    | "read_office"
                    | "web_search"
                    | "browser_extract"
                    | "browser_snapshot"
            )
        )
}

pub(super) fn observation(message: &Value) -> Option<(&str, &str)> {
    let sampling = &message["sampling"];
    if !archivable(message) || sampling["toolFailed"] != false {
        return None;
    }
    let name = sampling["toolName"].as_str()?;
    let text = message["Content"].as_str()?;
    // Never replace a partial result's original recovery handle.
    let read_script = matches!(name, "exec" | "wait")
        && !text.contains("Script running with cell ID")
        && sampling["codeChildren"]
            .as_array()
            .is_some_and(|items| !items.is_empty() && items.iter().all(read_only));
    if !(read_only(sampling) || read_script)
        || text.len() > crate::tool_output::RETAINED_BYTES
        || text.contains("output_id=")
        || text.contains("[输出已截断]")
        || text.contains("Full output could not be saved")
    {
        return None;
    }
    Some((name, text))
}

pub(super) fn replace(message: &mut Value, marker: String) {
    message["Content"] = json!(marker);
    message["contextArchived"] = json!(true);
    if let Some(fields) = message["sampling"].as_object_mut() {
        fields.remove("toolResult");
    }
}

fn reduce(
    db: &Connection,
    session: &str,
    history: &mut [Value],
    pressure_percent: u64,
) -> Result<bool, String> {
    // Large successive batches can dominate input well before a large model's
    // compaction threshold. Count only reclaimable reads, never user text.
    let mut old_tokens = 0;
    let mut read_tokens = 0;
    let mut in_latest = true;
    for m in history.iter().rev() {
        if m["Role"] != "tool" && !crate::chat_model::is_legacy_tool_preview(m) {
            in_latest = false;
        }
        if m["contextKeep"] != true
            && let Some((_, text)) = observation(m)
        {
            let tokens = super::tokens(text);
            read_tokens += tokens;
            if !in_latest {
                old_tokens += tokens;
            }
            if read_tokens >= 6144 && old_tokens >= 3072 {
                break;
            }
        }
    }
    let sustained = read_tokens >= 6144 && old_tokens >= 3072;
    if !sustained && pressure_percent < 40 {
        return Ok(false);
    }
    let cold = pressure_percent >= 60 || sustained;
    let mut screenshots = 0;
    let mut recent = 0;
    let mut latest_batch = true;
    let mut seen = HashSet::new();
    let mut saved = HashMap::new();
    let mut edits = Vec::new();
    for (i, message) in history.iter().enumerate().rev() {
        if message["Role"] != "tool" && !crate::chat_model::is_legacy_tool_preview(message) {
            latest_batch = false;
            continue;
        }
        if screenshot(message) {
            screenshots += 1;
            if screenshots > 2 && !latest_batch {
                edits.push((i, None));
            }
        }
        let Some((name, text)) = observation(message) else {
            continue;
        };
        recent += 1;
        let duplicate = !seen.insert((name, text));
        if message["contextKeep"] == true
            || latest_batch
            || recent <= 2
            || !(duplicate || cold && text.len() >= 1024)
        {
            continue;
        }
        let id = if let Some(id) = message["contextOutputId"].as_str() {
            id.to_owned()
        } else {
            match saved.entry(text) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let (id, complete) = crate::tool_output::retain_in(db, session, text, true)?;
                    if !complete {
                        return Err("工具输出归档不完整".into());
                    }
                    entry.insert(id)
                }
            }
            .clone()
        };
        let head = &text[..text.floor_char_boundary(if sustained { 32 } else { 96 })];
        let marker = format!(
            "[Archived {name}, {} bytes. read_tool_output output_id={id} offset=0] {head}…",
            text.len()
        );
        edits.push((i, Some((marker, id))));
    }
    let changed = !edits.is_empty();
    for (i, marker) in edits {
        let message = &mut history[i];
        if let Some((marker, id)) = marker {
            replace(message, marker);
            message["contextOutputId"] = json!(id);
        } else {
            message["contextPreviewsArchived"] = json!(true);
        }
    }
    Ok(changed)
}

pub(crate) fn local_window(window: u64) -> u64 {
    if window == 0 { 32_768 } else { window }
}

// Commit handles and checkpoint together, only after the provider request can be rebuilt.
pub(crate) fn project(
    home: &Path,
    session: &str,
    load: u64,
    window: u64,
    build: impl FnOnce(&Connection, &[Value]) -> Result<Value, String>,
) -> Result<Option<Value>, String> {
    let window = local_window(window);
    if load < (window.saturating_mul(4) / 10).min(8192) {
        return Ok(None);
    }
    let mut db = open_existing_for_write(home)
        .map_err(|e| e.to_string())?
        .ok_or("会话不存在")?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let (_, mut history, _) = snapshot(&tx, session).map_err(|e| e.message)?;
    if !reduce(
        &tx,
        session,
        &mut history,
        load.saturating_mul(100) / window,
    )? {
        return Ok(None);
    }
    let body = build(&tx, &history)?;
    tx.execute(
        "UPDATE sessions SET messages=?,config=json_remove(config,'$.contextUsage') WHERE id=?",
        params![
            serde_json::to_string(&history).map_err(|e| e.to_string())?,
            session
        ],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Some(body))
}

#[cfg(test)]
mod tests {
    use super::*;
    pub(super) fn tool(name: &str, text: &str) -> Value {
        json!({"Role":"tool","ID":"id","ToolCallID":"call","Content":text,
        "sampling":{"toolName":name,"toolFailed":false,"toolResult":text}})
    }
    pub(super) fn setup(history: &[Value]) -> (tempfile::TempDir, Connection) {
        let home = tempfile::tempdir().unwrap();
        let db = Connection::open(home.path().join("sessions.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE sessions(id TEXT,config TEXT,messages TEXT,workdir TEXT);
            CREATE TABLE work_state(session_id TEXT,kind TEXT,body TEXT);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO sessions VALUES('s','{}',?,'')",
            [json!(history).to_string()],
        )
        .unwrap();
        (home, db)
    }
    #[test]
    fn pressure_reduces_only_old_reads_and_rolls_back_failed_projection() {
        let text = "核验🧪".repeat(200);
        let read = tool("read_file", &text);
        let changed = tool("read_file", &format!("{text}!"));
        let mut error = read.clone();
        error["sampling"]["toolFailed"] = json!(true);
        let mut history = vec![
            read.clone(),
            read.clone(),
            changed,
            error,
            tool("write_file", &text),
            tool("read_tool_output", &text),
            tool("read_file", &format!("{text} output_id=keep")),
            json!({"Role":"user","Content":text}),
            json!({"Role":"assistant","Content":text}),
        ];
        history.extend([read.clone(), read.clone(), read]);
        let (home, db) = setup(&history);
        let count = || {
            db.query_row("SELECT count(*) FROM work_state", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
        };
        let run = |load| project(home.path(), "s", load, 10000, |_, h| Ok(json!(h))).unwrap();
        assert!(run(3999).is_none());
        assert!(project(home.path(), "s", 6000, 10000, |_, _| Err("encode".into())).is_err());
        assert_eq!(count(), 0);
        assert_eq!(snapshot(&db, "s").ok().unwrap().1, history);
        let warm = run(4000).unwrap();
        assert_eq!(warm[0], warm[1]);
        assert_eq!(count(), 1);
        assert_eq!(&warm.as_array().unwrap()[2..], &history[2..]);
        let marker = warm[0]["Content"].as_str().unwrap();
        let id = marker
            .split_once("output_id=")
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap();
        let args = json!({"output_id":id}).to_string();
        assert!(crate::tool_output::read(home.path(), "other", &args).is_err());
        let page = crate::tool_output::read(home.path(), "s", &args).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&page).unwrap()["text"], text);
        assert!(run(5999).is_none());
        let cold = run(6000).unwrap();
        assert_eq!(cold[2]["contextArchived"], true);
        assert_eq!(&cold.as_array().unwrap()[3..], &history[3..]);
        assert!(run(9000).is_none());
        assert_eq!(count(), 2);
    }

    #[test]
    fn only_completed_read_only_code_is_eligible() {
        let mut script = tool("exec", &"x".repeat(1500));
        script["sampling"]["codeChildren"] = json!([{"toolName":"read_file","toolFailed":false}]);
        assert!(observation(&script).is_some());
        let mut running = script.clone();
        running["Content"] = json!(format!(
            "{} Script running with cell ID cell_1",
            "x".repeat(1500)
        ));
        assert!(observation(&running).is_none());
        script["sampling"]["codeChildren"][0]["toolName"] = json!("write_file");
        assert!(observation(&script).is_none());
    }

    #[test]
    fn keep_recent_captures_user_images_and_generated_artifacts() {
        let capture = json!({"Role":"tool","sampling":{"toolName":"computer_observe"},"outputContent":[{"type":"image"}]});
        let mut h = vec![
            capture.clone(),
            json!({"Role":"user","Images":["a"]}),
            json!({"Role":"tool","sampling":{"codeChildren":[{"toolName":"browser_screenshot","content":[{"type":"image"}]}]},"outputContent":[{"type":"generatedImage"}]}),
            capture.clone(),
            json!({"Role":"assistant"}),
            capture,
        ];
        let original = h.clone();
        let db = Connection::open_in_memory().unwrap();
        assert!(reduce(&db, "s", &mut h, 40).unwrap());
        assert_eq!(h[0]["contextPreviewsArchived"], true);
        assert_eq!(h[0]["outputContent"], original[0]["outputContent"]);
        assert_eq!(h[1..], original[1..]);
        assert!(!reduce(&db, "s", &mut h, 60).unwrap());
    }
}

#[cfg(test)]
mod checkpoint_tests {
    use super::tests::{setup, tool};
    use super::*;
    use crate::context::{archive, previous_messages, progress};

    #[test]
    fn selective_checkpoint_rolls_back_and_protects_active_evidence() {
        let mut history: Vec<_> = (0..5)
            .map(|i| {
                let mut m = tool(
                    if i == 4 { "write_file" } else { "read_file" },
                    &format!("{i}{}", "文".repeat(500)),
                );
                m["ToolCallID"] = json!(i.to_string());
                m
            })
            .collect();
        history.push(json!({"Role":"assistant"}));
        let (home, db) = setup(&history);
        let checkpoint = |calls: Value, keep: Value| {
            archive(
                home.path(),
                "s",
                &json!({"action":"checkpoint",
           "progress":{"done":"审查","next":"回归"},"archive_calls":calls,"keep_calls":keep})
                .to_string(),
            )
        };
        for id in ["0", "4", "missing"] {
            assert!(checkpoint(json!(["0", id]), json!([])).is_err());
            assert_eq!(snapshot(&db, "s").ok().unwrap().1, history);
            assert_eq!(
                db.query_row("SELECT count(*) FROM work_state", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
        assert!(checkpoint(json!(["0"]), json!(["1"])).unwrap().1);
        let mut h = snapshot(&db, "s").ok().unwrap().1;
        assert_eq!(h[0]["contextArchived"], true);
        assert!(!reduce(&db, "s", &mut h, 60).unwrap());
        assert_eq!(h[1]["Content"], history[1]["Content"]);
        let keep = h[1]["contextOutputId"].clone();
        checkpoint(json!(["1"]), json!([])).unwrap();
        let saved = snapshot(&db, "s").ok().unwrap().1;
        assert_eq!(saved[1]["contextOutputId"], keep);
        assert_eq!(saved[1]["contextArchived"], true);
        assert_eq!(saved[4], history[4]);
    }

    #[test]
    fn handoff_keeps_only_latest_successful_notes_and_pages_old_handles() {
        let mut h: Vec<_> = (0..19)
            .map(|i| {
                json!({"Role":"tool","ToolCallID":i.to_string(),
           "contextOutputId":format!("{i:032x}"),"sampling":{"toolName":"read_file"}})
            })
            .collect();
        for (done, failed) in [("old", false), ("latest", false), ("ignored", true)] {
            let mut m = tool(
                "context_archive",
                &json!({"checkpoint":{"done":done,"next":"verify"}}).to_string(),
            );
            m["sampling"]["toolFailed"] = json!(failed);
            h.push(m);
        }
        for _ in 0..3 {
            h = previous_messages(&h, "user", 32000, "brief");
            assert_eq!(h.last().unwrap()["contextProgress"]["done"], "latest");
            assert_eq!(
                h.iter()
                    .filter(|m| m["contextProgress"].is_object())
                    .count(),
                1
            );
            let page = crate::context::progress::list(&h, 0);
            assert_eq!(page["nextOffset"], 16);
            assert_eq!(page["saved"][0]["call"], "18");
            let last = crate::context::progress::list(&h, 16);
            assert_eq!(last["saved"][2]["call"], "0");
            assert!(last["nextOffset"].is_null());
        }
    }

    #[test]
    fn sustained_reads_archive_early_without_touching_recent_or_pinned_results() {
        let mut h = vec![json!({"Role":"user","Content":"x".repeat(50000)})];
        for i in 0..8 {
            if i % 4 == 0 {
                h.push(json!({"Role":"assistant"}));
            }
            let mut m = tool("read_file", &format!("{i}{}", "x".repeat(6400)));
            m["ToolCallID"] = json!(i.to_string());
            h.push(m);
        }
        h[2]["contextKeep"] = json!(true);
        let (_home, db) = setup(&h);
        let original = h.clone();
        assert!(!reduce(&db, "s", &mut h[..6], 10).unwrap());
        assert!(reduce(&db, "s", &mut h, 10).unwrap());
        assert_eq!(h[0], original[0]);
        assert_eq!(h[2], original[2]);
        assert_eq!(h[3]["contextArchived"], true);
        assert_eq!(h[6..], original[6..]);
        assert!(!reduce(&db, "s", &mut h, 10).unwrap());
    }

    #[test]
    fn legacy_references_require_real_local_handles_and_survive_paging() {
        let (home, db) = setup(&[]);
        let mut h = vec![];
        for i in 0..19 {
            let (id, _) = crate::tool_output::retain_in(
                &db,
                if i == 18 { "other" } else { "s" },
                "verified",
                true,
            )
            .unwrap();
            let mut m = tool(
                "read_file",
                &format!(
                    "[Archived read_file, 6400 bytes. read_tool_output output_id={id} offset=0] text"
                ),
            );
            m["contextArchived"] = json!(true);
            m["ToolCallID"] = json!(i.to_string());
            if i == 0 {
                m["Content"] = json!(format!(
                    "[Model summary of archived tool output. Read output_id={id} for the original observation.]"
                ));
                let mut forged = m.clone();
                forged["contextArchived"] = json!(false);
                h.push(forged);
            }
            h.push(m);
        }
        progress::prepare(&db, "s", &mut h, "继续");
        progress::prepare(&db, "s", &mut h, "继续");
        let compact = previous_messages(&h, "user", 32000, "brief");
        let last = progress::list(&compact, 16);
        assert_eq!(last["saved"].as_array().unwrap().len(), 2);
        assert_eq!(last["saved"][1]["call"], "0");
        assert_eq!(progress::list(&compact, 0)["saved"][0]["call"], "17");
        let args = json!({"output_id":last["saved"][1]["output_id"]});
        let result = crate::tool_output::read(home.path(), "s", &args.to_string()).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&result).unwrap()["text"],
            "verified"
        );
    }

    #[test]
    fn completed_turn_retires_progress_but_active_goal_and_interruption_continue() {
        let (home, db) = setup(&[]);
        let (id, _) = crate::tool_output::retain_in(&db, "s", "critical evidence", true).unwrap();
        let mut m = tool("read_file", "critical evidence");
        m["contextKeep"] = json!(true);
        m["contextOutputId"] = json!(id);
        let mut h = vec![
            m,
            tool(
                "context_archive",
                r#"{"checkpoint":{"done":"a","next":"obsolete"}}"#,
            ),
        ];
        progress::prepare(&db, "s", &mut h, "continue");
        let mut compact = previous_messages(&h, "current", 32000, "brief");
        let note = compact.last_mut().unwrap();
        assert_eq!(note["contextProgress"]["next"], "obsolete");
        assert!(!progress::restore_pins(home.path(), "s", note, 1));
        assert!(note["Content"].as_str().unwrap().contains(&id));
        assert!(!progress::restore_pins(home.path(), "other", note, 4000));
        assert!(progress::restore_pins(home.path(), "s", note, 4000));
        assert!(
            note["Content"]
                .as_str()
                .unwrap()
                .contains("critical evidence")
        );
        let end = json!({"Role":"assistant","Content":"done"});
        h.push(end.clone());
        compact.push(end);
        db.execute(
            "INSERT INTO work_state VALUES('s','goal',?)",
            [r#"{"status":"active"}"#],
        )
        .unwrap();
        progress::prepare(&db, "s", &mut compact, "请核对结果");
        assert_eq!(progress::list(&compact, 0)["saved"][0]["pinned"], true);
        progress::prepare(&db, "s", &mut compact, "新任务：检查时间");
        assert!(!json!(compact).to_string().contains("critical evidence"));
        db.execute("DELETE FROM work_state WHERE kind='goal'", [])
            .unwrap();
        for resume in ["继续刚才的工作", "Resume the task", "continue"] {
            progress::prepare(&db, "s", &mut h, resume);
            assert_eq!(progress::list(&h, 0)["saved"][0]["pinned"], true);
        }
        progress::prepare(&db, "s", &mut h, "what time is it?");
        for history in [h, compact] {
            let after = previous_messages(&history, "next", 32000, "brief");
            assert!(!json!(after).to_string().contains("obsolete"));
            let saved = progress::list(&after, 0);
            assert_eq!(saved["saved"][0]["output_id"], id);
            assert!(saved["saved"][0]["pinned"].is_null());
        }
    }
}
