use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use serde_json::{Value, json};
use tokio::sync::oneshot;
use uuid::Uuid;

#[derive(Clone, Default)]
pub(crate) struct Approvals {
    pending: Arc<Mutex<HashMap<String, Pending>>>,
    desktop_policy: Arc<RwLock<Option<Policy>>>,
}

struct Pending {
    payload: Value,
    answer: oneshot::Sender<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Policy {
    Auto,
    OnWrite,
    Always,
    Never,
    Bypass,
}

impl Policy {
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "auto" => Ok(Self::Auto),
            "" | "on-write" => Ok(Self::OnWrite),
            "always" => Ok(Self::Always),
            "never" => Ok(Self::Never),
            "bypass" => Ok(Self::Bypass),
            _ => Err("无效的审批策略".into()),
        }
    }
}

impl Approvals {
    pub(crate) fn desktop_policy(&self, policy: Policy) {
        *self.desktop_policy.write().unwrap() = Some(policy);
    }

    pub(crate) fn with_policy<T>(&self, fallback: Policy, action: impl FnOnce(Policy) -> T) -> T {
        let guard = self.desktop_policy.read().unwrap();
        action(guard.unwrap_or(fallback))
    }

    pub(crate) fn pending(&self) -> Vec<Value> {
        self.pending
            .lock()
            .unwrap()
            .values()
            .map(|entry| entry.payload.clone())
            .collect()
    }

    pub(crate) fn respond(&self, id: &str, approved: bool) -> bool {
        self.pending
            .lock()
            .unwrap()
            .remove(id)
            .is_some_and(|entry| entry.answer.send(approved).is_ok())
    }

    fn request(&self, payload: Value) -> Request {
        let id = format!("approval_{}", Uuid::new_v4().simple());
        let (answer, response) = oneshot::channel();
        let mut pending = payload.clone();
        pending["id"] = json!(id);
        self.pending.lock().unwrap().insert(
            id.clone(),
            Pending {
                payload: pending,
                answer,
            },
        );
        Request {
            id,
            payload,
            response,
            approvals: self.clone(),
        }
    }
}

struct Request {
    id: String,
    payload: Value,
    response: oneshot::Receiver<bool>,
    approvals: Approvals,
}

impl Drop for Request {
    fn drop(&mut self) {
        self.approvals.pending.lock().unwrap().remove(&self.id);
    }
}

pub(crate) struct TurnApproval {
    approvals: Approvals,
    stopped: Arc<AtomicBool>,
    pub(crate) session: String,
    pub(crate) turn: String,
}

impl TurnApproval {
    pub(crate) fn new(
        approvals: Approvals,
        stopped: Arc<AtomicBool>,
        session: String,
        turn: String,
    ) -> Self {
        Self {
            approvals,
            stopped,
            session,
            turn,
        }
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(crate) fn with_policy<T>(&self, fallback: Policy, action: impl FnOnce(Policy) -> T) -> T {
        self.approvals.with_policy(fallback, action)
    }

    pub(crate) async fn confirm_write(
        &self,
        title: &str,
        path: &str,
        cwd: &str,
        stop: &mut oneshot::Receiver<()>,
        notify: &(dyn Fn(Value) + Sync),
    ) -> Result<bool, ()> {
        self.confirm("write", title, path, cwd, stop, notify).await
    }

    pub(crate) async fn confirm_tool(
        &self,
        title: &str,
        detail: &str,
        stop: &mut oneshot::Receiver<()>,
        notify: &(dyn Fn(Value) + Sync),
    ) -> Result<bool, ()> {
        self.confirm("tool", title, detail, "", stop, notify).await
    }

    async fn confirm(
        &self,
        kind: &str,
        title: &str,
        detail: &str,
        cwd: &str,
        stop: &mut oneshot::Receiver<()>,
        notify: &(dyn Fn(Value) + Sync),
    ) -> Result<bool, ()> {
        if self.stopped() {
            return Err(());
        }
        let mut request = self
            .approvals
            .request(json!({"sessionId":self.session,"turnId":self.turn,
            "kind":kind,"title":title,"detail":detail,"cwd":cwd}));
        notify(
            json!({"jsonrpc":"2.0","id":request.id,"method":"approval/request","params":request.payload}),
        );
        tokio::select! {
            biased;
            _ = stop => {
                let id = request.id.clone();
                drop(request);
                notify(json!({"jsonrpc":"2.0","method":"host/requestCancelled","params":{"id":id,"method":"approval/request"}}));
                Err(())
            }
            response = &mut request.response => Ok(response.unwrap_or(false)),
        }
    }
}
