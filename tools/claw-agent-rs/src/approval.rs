use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use crate::host_request::{Requests, WaitError};
use serde_json::{Value, json};
use tokio::sync::oneshot;

#[derive(Clone, Default)]
pub(crate) struct Approvals {
    pending: Requests<bool>,
    desktop_policy: Arc<RwLock<Option<Policy>>>,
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
        self.pending.pending()
    }

    pub(crate) fn respond(&self, id: &str, approved: bool) -> bool {
        self.pending.respond(id, Some(approved))
    }
}

pub(crate) struct TurnApproval {
    approvals: Approvals,
    stopped: Arc<AtomicBool>,
    computer_actions: Arc<AtomicUsize>,
    pub(crate) session: String,
    pub(crate) turn: String,
}

pub(crate) struct ComputerAction<'a> {
    count: &'a AtomicUsize,
    notify: &'a (dyn Fn(Value) + Sync),
}

impl Drop for ComputerAction<'_> {
    fn drop(&mut self) {
        if self.count.fetch_sub(1, Ordering::AcqRel) == 1 {
            (self.notify)(json!({"jsonrpc":"2.0","method":"computer/activityChanged","params":{}}));
        }
    }
}

impl TurnApproval {
    pub(crate) fn new(
        approvals: Approvals,
        stopped: Arc<AtomicBool>,
        computer_actions: Arc<AtomicUsize>,
        session: String,
        turn: String,
    ) -> Self {
        Self {
            approvals,
            stopped,
            computer_actions,
            session,
            turn,
        }
    }

    pub(crate) fn begin_computer_action<'a>(
        &'a self,
        notify: &'a (dyn Fn(Value) + Sync),
    ) -> ComputerAction<'a> {
        if self.computer_actions.fetch_add(1, Ordering::AcqRel) == 0 {
            notify(json!({"jsonrpc":"2.0","method":"computer/activityChanged","params":{}}));
        }
        ComputerAction {
            count: &self.computer_actions,
            notify,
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
        match self
            .approvals
            .pending
            .ask(
                "approval",
                "approval/request",
                json!({"sessionId":self.session,"turnId":self.turn,
                "kind":kind,"title":title,"detail":detail,"cwd":cwd}),
                None,
                stop,
                notify,
            )
            .await
        {
            Ok(approved) => Ok(approved),
            Err(WaitError::Unavailable) => Ok(false),
            Err(WaitError::Stopped | WaitError::TimedOut) => Err(()),
        }
    }
}
