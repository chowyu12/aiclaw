use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use serde_json::{Value, json};

use crate::{approval::Approvals, attachments::mobile::Mobile, history};

#[derive(Clone, Default)]
pub(crate) struct Timeline {
    enabled: Arc<AtomicBool>,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    generation: u64,
    turns: HashMap<String, LiveTurn>,
}

#[derive(Default)]
struct LiveTurn {
    id: String,
    items: Vec<Value>,
    indexes: HashMap<String, usize>,
}

impl Timeline {
    pub(crate) fn enable(&self) {
        self.enabled.store(true, Ordering::Release);
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub(crate) fn publish(&self, event: Value, sink: &dyn Fn(Value), retired: Option<&AtomicBool>) {
        let allowed = || {
            !retired.is_some_and(|flag| flag.load(Ordering::Acquire))
                || event["method"] == "host/requestCancelled"
        };
        if !self.enabled() {
            if allowed() {
                sink(event);
            }
            return;
        }
        let mut state = self.state.lock().unwrap();
        if allowed() {
            state.capture(&event);
            sink(event);
        }
    }

    pub(crate) fn forget(&self, sessions: &[String]) {
        if self.enabled() {
            let mut state = self.state.lock().unwrap();
            for session in sessions {
                if state.turns.remove(session).is_some() {
                    state.generation = state.generation.wrapping_add(1);
                }
            }
        }
    }

    // The sink must be the same ordered host transport used for notifications.
    // Hold its ordering lock for the response, but never across the history read.
    pub(crate) fn write_snapshot(
        &self,
        data_home: &Path,
        session: &str,
        id: &Value,
        approvals: &Approvals,
        attachments: Option<&Mobile>,
        sink: &dyn Fn(Value),
    ) {
        loop {
            let generation = self.state.lock().unwrap().generation;
            let items = history::stored_history(data_home, session);
            let state = self.state.lock().unwrap();
            if generation != state.generation {
                continue;
            }
            let frame = match items {
                Ok(Some(mut items)) => {
                    let mut result = json!({"items":[]});
                    if let Some(turn) = state.turns.get(session) {
                        turn.remove_duplicates(&mut items);
                        result["turnId"] = json!(turn.id);
                        result["liveItems"] = json!(turn.items);
                        result["approvals"] = json!(pending_requests(
                            approvals.pending(),
                            "approval/request",
                            session,
                            &turn.id,
                        ));
                        if let Some(attachments) = attachments {
                            result["attachmentRequests"] = json!(pending_requests(
                                attachments.pending(),
                                "attachment/request",
                                session,
                                &turn.id,
                            ));
                        }
                    }
                    result["items"] = json!(items);
                    json!({"jsonrpc":"2.0","id":id,"result":result})
                }
                Ok(None) => {
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"会话不存在"}})
                }
                Err(error) => {
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":error.to_string()}})
                }
            };
            sink(frame);
            return;
        }
    }
}

impl State {
    fn capture(&mut self, event: &Value) {
        let params = &event["params"];
        let (Some(session), Some(turn)) = (params["sessionId"].as_str(), params["turnId"].as_str())
        else {
            return;
        };
        match event["method"].as_str() {
            Some("turn/started") => {
                self.turns.insert(
                    session.into(),
                    LiveTurn {
                        id: turn.into(),
                        ..LiveTurn::default()
                    },
                );
                self.generation = self.generation.wrapping_add(1);
            }
            Some("turn/completed") => {
                if self.turns.get(session).is_some_and(|live| live.id == turn) {
                    self.turns.remove(session);
                    self.generation = self.generation.wrapping_add(1);
                }
            }
            Some("item/started" | "item/completed" | "item/delta" | "item/progress") => {
                if let Some(live) = self.turns.get_mut(session).filter(|live| live.id == turn) {
                    if event["method"] == "item/progress" {
                        if let Some(index) = params["itemId"]
                            .as_str()
                            .and_then(|id| live.indexes.get(id))
                        {
                            live.items[*index]["progress"] = params["message"].clone();
                        }
                    } else if event["method"] == "item/delta" {
                        live.delta(params);
                    } else {
                        live.item(&params["item"]);
                    }
                }
            }
            _ => {}
        }
    }
}

impl LiveTurn {
    fn item(&mut self, item: &Value) {
        let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) else {
            return;
        };
        if let Some(index) = self.indexes.get(id) {
            self.items[*index] = item.clone();
        } else {
            self.indexes.insert(id.into(), self.items.len());
            self.items.push(item.clone());
        }
    }

    fn delta(&mut self, params: &Value) {
        let (Some(id), Some(delta)) = (params["itemId"].as_str(), params["delta"].as_str()) else {
            return;
        };
        if let Some(index) = self.indexes.get(id) {
            let text = &mut self.items[*index]["text"];
            match text {
                Value::String(text) => text.push_str(delta),
                _ => *text = json!(delta),
            }
        }
    }

    fn remove_duplicates(&self, items: &mut Vec<Value>) {
        // A provider can reuse the same call identifier in a later turn.
        // Only match synthetic IDs after the current turn's durable user item.
        let start = items.iter().rposition(|item| {
            item["kind"] == "userMessage"
                && item["id"]
                    .as_str()
                    .is_some_and(|id| self.indexes.contains_key(id))
        });
        let current_calls = self
            .items
            .iter()
            .filter(|item| item["kind"] == "toolCall")
            .filter_map(|item| item["callId"].as_str())
            .collect::<HashSet<_>>();
        let mut index = 0;
        items.retain(|item| {
            let original = index;
            index += 1;
            let duplicate_id = item["id"]
                .as_str()
                .is_some_and(|id| self.indexes.contains_key(id));
            let duplicate_call = start.is_some_and(|start| original > start)
                && item["kind"] == "toolCall"
                && item["callId"]
                    .as_str()
                    .is_some_and(|call| current_calls.contains(call));
            !duplicate_id && !duplicate_call
        });
    }
}

fn pending_requests(pending: Vec<Value>, method: &str, session: &str, turn: &str) -> Vec<Value> {
    let mut results = pending
        .into_iter()
        .filter(|entry| entry["sessionId"] == session && entry["turnId"] == turn)
        .filter_map(|mut params| {
            let id = params.as_object_mut()?.remove("id")?;
            Some(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
        })
        .collect::<Vec<_>>();
    results.sort_by_key(|request| request["id"].as_str().unwrap_or_default().to_owned());
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_tool_ids_are_only_removed_from_the_active_turn() {
        let mut turn = LiveTurn::default();
        turn.item(&json!({"id":"new-user","kind":"userMessage"}));
        turn.item(&json!({"id":"live-tool","kind":"toolCall","callId":"same-call"}));
        let mut history = vec![
            json!({"id":"old-user","kind":"userMessage"}),
            json!({"id":"old-tool","kind":"toolCall","callId":"same-call"}),
            json!({"id":"new-user","kind":"userMessage"}),
            json!({"id":"synthetic-tool","kind":"toolCall","callId":"same-call"}),
        ];
        turn.remove_duplicates(&mut history);
        assert_eq!(
            history
                .iter()
                .map(|item| item["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["old-user", "old-tool"]
        );
    }
}
