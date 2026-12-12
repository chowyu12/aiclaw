use std::{collections::HashMap, sync::Mutex, time::Duration};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

const MAX_DEPTH: usize = 2;
const MAX_LIVE: usize = 6;
const MAX_RESULT_BYTES: usize = 24_000;

#[derive(Default)]
pub(crate) struct Hub {
    nodes: Mutex<HashMap<String, Node>>,
    changed: watch::Sender<u64>,
}

#[derive(Clone)]
pub(crate) struct Node {
    pub session: String,
    pub parent: String,
    pub path: String,
    root: String,
    depth: usize,
    status: &'static str,
    result: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Spawn {
    pub task_name: String,
    pub message: String,
    pub fork_turns: Option<String>,
}

impl Spawn {
    pub(crate) fn history_turns(&self) -> Result<Option<usize>, String> {
        let name = self.task_name.as_bytes();
        if name.is_empty()
            || name.len() > 40
            || name
                .iter()
                .any(|byte| !byte.is_ascii_lowercase() && !byte.is_ascii_digit() && *byte != b'_')
        {
            return Err("task_name 只能使用小写字母、数字和下划线，最长 40 个字符".into());
        }
        if self.message.trim().is_empty() || self.message.len() > 32 * 1024 {
            return Err("子 Agent 任务为空或过长".into());
        }
        match self.fork_turns.as_deref().unwrap_or("all").trim() {
            "" | "all" => Ok(None),
            "none" => Ok(Some(0)),
            count => count
                .parse::<usize>()
                .ok()
                .filter(|n| *n > 0)
                .map(Some)
                .ok_or_else(|| "fork_turns 应为 all、none 或正整数".into()),
        }
    }
}

pub(crate) fn definitions() -> [Value; 4] {
    [
        json!({"name":"spawn_agent",
            "description":"Start a background sub-agent when the user or a selected skill explicitly asks for delegation or parallel work. Give it a self-contained, non-overlapping task. It inherits this model and workspace. Use wait_agent if you need its result.",
            "parameters":{"type":"object","properties":{
                "task_name":{"type":"string","description":"Up to 40 lowercase letters, digits and underscores"},
                "message":{"type":"string","description":"Plain-text task and background"},
                "fork_turns":{"type":"string","description":"all (default), none, or a positive integer string"}
            },"required":["task_name","message"],"additionalProperties":false}}),
        json!({"name":"list_agents","description":"List agents in the current collaboration tree, optionally filtered by canonical path.",
            "parameters":{"type":"object","properties":{"path_prefix":{"type":"string"}},"additionalProperties":false}}),
        json!({"name":"wait_agent","description":"Wait for a direct child agent's result. Returns on completion, timeout, or a user interruption.",
            "parameters":{"type":"object","properties":{"timeout_ms":{"type":"integer","description":"Default 120000 milliseconds, range 10000 to 1800000"}},"additionalProperties":false}}),
        json!({"name":"interrupt_agent","description":"Stop a sub-agent's current turn and its running descendants.",
            "parameters":{"type":"object","properties":{"target":{"type":"string","description":"Task name or canonical agent path"}},"required":["target"],"additionalProperties":false}}),
    ]
}

pub(crate) fn matches(name: &str) -> bool {
    matches!(
        name,
        "spawn_agent" | "list_agents" | "wait_agent" | "interrupt_agent"
    )
}

impl Node {
    fn root(session: &str) -> Self {
        Self {
            session: session.into(),
            parent: String::new(),
            path: "/root".into(),
            root: session.into(),
            depth: 0,
            status: "running",
            result: None,
        }
    }

    fn view(&self) -> Value {
        json!({"agent_name":self.path,"agent_status":self.status,"sessionId":self.session})
    }
}

impl Hub {
    pub(crate) fn path(&self, session: &str) -> String {
        self.nodes
            .lock()
            .unwrap()
            .get(session)
            .map_or_else(|| "/root".into(), |node| node.path.clone())
    }

    pub(crate) fn reserve(&self, parent: &str, name: &str) -> Result<Node, String> {
        let mut nodes = self.nodes.lock().unwrap();
        let parent = nodes
            .get(parent)
            .cloned()
            .unwrap_or_else(|| Node::root(parent));
        let path = format!("{}/{name}", parent.path);
        if parent.depth >= MAX_DEPTH {
            return Err("子 Agent 最多嵌套两层".into());
        }
        let tree = nodes.values().filter(|node| node.root == parent.root);
        if tree.clone().any(|node| node.path == path) {
            return Err("已有同名子 Agent".into());
        }
        if tree.filter(|node| node.status == "running").count() >= MAX_LIVE {
            return Err("当前协作树已有六个正在运行的子 Agent".into());
        }
        let node = Node {
            session: format!("s_{}", Uuid::new_v4().simple()),
            parent: parent.session,
            path,
            root: parent.root,
            depth: parent.depth + 1,
            status: "running",
            result: None,
        };
        nodes.insert(node.session.clone(), node.clone());
        Ok(node)
    }

    pub(crate) fn complete(&self, session: &str, error: Option<&str>, text: &str) {
        let status = match error {
            None => "completed",
            Some("已中断") => "interrupted",
            Some(_) => "errored",
        };
        let mut nodes = self.nodes.lock().unwrap();
        if let Some(node) = nodes.get_mut(session) {
            let text = error.unwrap_or(text);
            node.result =
                Some(text[..text.floor_char_boundary(MAX_RESULT_BYTES.min(text.len()))].to_owned());
            node.status = status;
            self.changed
                .send_modify(|revision| *revision = revision.wrapping_add(1));
        }
    }

    pub(crate) fn retire(&self, sessions: &[String]) {
        let mut nodes = self.nodes.lock().unwrap();
        nodes.retain(|session, _| !sessions.contains(session));
        self.changed
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    pub(crate) fn descendants(&self, current: &str) -> Vec<String> {
        let nodes = self.nodes.lock().unwrap();
        let caller = nodes
            .get(current)
            .cloned()
            .unwrap_or_else(|| Node::root(current));
        let prefix = format!("{}/", caller.path);
        nodes
            .values()
            .filter(|node| node.root == caller.root && node.path.starts_with(&prefix))
            .map(|node| node.session.clone())
            .collect()
    }

    pub(crate) fn list(&self, caller: &str, prefix: &str) -> Value {
        let nodes = self.nodes.lock().unwrap();
        let root = nodes.get(caller).map_or(caller, |node| &node.root);
        let root = Node::root(root);
        let prefix = prefix.trim().trim_end_matches('/');
        let mut agents = std::iter::once(&root)
            .chain(nodes.values().filter(|node| node.root == root.root))
            .filter(|node| {
                prefix.is_empty()
                    || node.path == prefix
                    || node
                        .path
                        .strip_prefix(prefix)
                        .is_some_and(|suffix| suffix.starts_with('/'))
            })
            .collect::<Vec<_>>();
        agents.sort_unstable_by_key(|node| &node.path);
        json!({"agents":agents.into_iter().map(Node::view).collect::<Vec<_>>()})
    }

    pub(crate) fn target(&self, caller: &str, path: &str) -> Result<Node, String> {
        let nodes = self.nodes.lock().unwrap();
        let caller = nodes
            .get(caller)
            .cloned()
            .unwrap_or_else(|| Node::root(caller));
        let path = path.trim().trim_end_matches('/');
        let canonical = if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("{}/{path}", caller.path)
        };
        nodes
            .values()
            .find(|node| node.root == caller.root && node.path == canonical)
            .cloned()
            .ok_or_else(|| "没有找到当前协作树中的子 Agent".into())
    }

    pub(crate) fn previous_status(node: &Node) -> Value {
        json!({"previous_status":node.status})
    }

    pub(crate) async fn wait(&self, parent: &str, timeout: Duration) -> Value {
        let mut changed = self.changed.subscribe();
        let wait = async {
            loop {
                {
                    let mut nodes = self.nodes.lock().unwrap();
                    let mut results = Vec::new();
                    let mut running = false;
                    for node in nodes.values_mut().filter(|node| node.parent == parent) {
                        running |= node.status == "running";
                        if let Some(answer) = node.result.take() {
                            results.push(json!({"agent_path":node.path,"status":node.status,"answer":answer}));
                        }
                    }
                    if !results.is_empty() {
                        return json!({"message":"Wait completed.","timed_out":false,"results":results});
                    }
                    if !running {
                        return json!({"message":"No child agents are running.","timed_out":false,"results":[]});
                    }
                }
                let _ = changed.changed().await;
            }
        };
        time_result(tokio::time::timeout(timeout, wait).await)
    }
}

fn time_result(result: Result<Value, tokio::time::error::Elapsed>) -> Value {
    result.unwrap_or_else(|_| json!({"message":"Wait timed out.","timed_out":true,"results":[]}))
}
