use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use aiclaw_app_server::computer::{ElementOperation, ElementTarget};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const STALE: &str = "窗口或元素已变化，或元素编号已失效，请重新读取窗口";
const LIFETIME: Duration = Duration::from_secs(120);

#[derive(Serialize, Deserialize)]
pub(crate) struct Bound<T> {
    pub(crate) index: usize,
    pub(crate) click: bool,
    pub(crate) edit: bool,
    pub(crate) data: T,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Snapshot<T> {
    pub(crate) state: Value,
    pub(crate) bindings: Vec<Bound<T>>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Command<T> {
    pub(crate) pid: u32,
    pub(crate) window_id: u32,
    pub(crate) binding: T,
    pub(crate) operation: Operation,
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Operation {
    Click,
    SetValue(String),
}

struct Entry<T> {
    session: String,
    pid: u32,
    window_id: u32,
    token: String,
    bindings: Vec<Bound<T>>,
    created: Instant,
}

pub(crate) struct Snapshots<T>(VecDeque<Entry<T>>);

impl<T> Default for Snapshots<T> {
    fn default() -> Self {
        Self(VecDeque::new())
    }
}

impl<T> Snapshots<T> {
    pub(crate) fn remember(
        &mut self,
        session: &str,
        pid: u32,
        window_id: u32,
        mut snapshot: Snapshot<T>,
    ) -> Result<Value, String> {
        if session.is_empty() {
            return Ok(snapshot.state);
        }
        self.0
            .retain(|entry| entry.session != session && entry.created.elapsed() < LIFETIME);
        if snapshot.bindings.is_empty() {
            return Ok(snapshot.state);
        }
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|_| "无法生成窗口快照编号")?;
        let token = hex::encode(nonce);
        if let Some(rows) = snapshot.state["elements"].as_array_mut() {
            for row in rows {
                if let Some(binding) = snapshot
                    .bindings
                    .iter()
                    .find(|binding| row["element_index"] == binding.index)
                {
                    row["element_token"] = json!(format!("{token}:{}", binding.index));
                    row["can_click"] = json!(binding.click);
                    row["can_set_value"] = json!(binding.edit);
                }
            }
        }
        snapshot.state["snapshot_id"] = json!(token);
        if self.0.len() >= 12 {
            self.0.pop_front();
        }
        self.0.push_back(Entry {
            session: session.into(),
            pid,
            window_id,
            token,
            bindings: snapshot.bindings,
            created: Instant::now(),
        });
        Ok(snapshot.state)
    }

    pub(crate) fn take(
        &mut self,
        session: &str,
        target: ElementTarget,
        operation: ElementOperation,
    ) -> Result<Command<T>, String> {
        self.0.retain(|entry| entry.created.elapsed() < LIFETIME);
        let (id, index) = target.token.split_once(':').ok_or(STALE)?;
        let index = index.parse::<usize>().map_err(|_| STALE)?;
        let position = self
            .0
            .iter()
            .position(|entry| {
                entry.session == session
                    && entry.token == id
                    && entry.pid == target.pid
                    && entry.window_id == target.window_id
            })
            .ok_or(STALE)?;
        // Spend the snapshot before invoking the provider, including uncertain outcomes.
        let entry = self.0.remove(position).ok_or(STALE)?;
        let binding = entry
            .bindings
            .into_iter()
            .find(|binding| binding.index == index)
            .ok_or(STALE)?;
        let operation = match operation {
            ElementOperation::Click if binding.click => Operation::Click,
            ElementOperation::SetValue(value) if binding.edit => Operation::SetValue(value),
            _ => return Err("当前元素不支持此操作".into()),
        };
        Ok(Command {
            pid: target.pid,
            window_id: target.window_id,
            binding: binding.data,
            operation,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn element_tokens_are_scoped_expiring_and_single_use() {
        let mut snapshots = Snapshots::default();
        let snapshot = || Snapshot {
            state: json!({"elements":[{"element_index":1}]}),
            bindings: vec![Bound {
                index: 1,
                click: true,
                edit: false,
                data: 23,
            }],
        };
        let state = snapshots.remember("session", 10, 20, snapshot()).unwrap();
        let target = |window_id| ElementTarget {
            pid: 10,
            window_id,
            token: state["elements"][0]["element_token"]
                .as_str()
                .unwrap()
                .to_owned(),
        };
        assert!(
            snapshots
                .take("other", target(20), ElementOperation::Click)
                .is_err()
        );
        assert!(
            snapshots
                .take("session", target(21), ElementOperation::Click)
                .is_err()
        );
        assert_eq!(
            snapshots
                .take("session", target(20), ElementOperation::Click)
                .unwrap()
                .binding,
            23
        );
        assert!(
            snapshots
                .take("session", target(20), ElementOperation::Click)
                .is_err()
        );

        let state = snapshots.remember("session", 10, 20, snapshot()).unwrap();
        snapshots.0[0].created -= LIFETIME;
        let expired = ElementTarget {
            pid: 10,
            window_id: 20,
            token: state["elements"][0]["element_token"]
                .as_str()
                .unwrap()
                .to_owned(),
        };
        assert!(
            snapshots
                .take("session", expired, ElementOperation::Click)
                .is_err()
        );
    }
}
