use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use crate::{
    computer::{Activity, ActivityPhase},
    host_request::{Requests, WaitError},
};
use serde_json::{Value, json};
use tokio::sync::oneshot;

#[derive(Clone, Default)]
pub(crate) struct Approvals {
    pending: Requests<Decision>,
    desktop_policy: Arc<RwLock<Option<Policy>>>,
    write_grants: Arc<Mutex<HashMap<String, HashSet<PathBuf>>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    Denied,
    Once,
    Session,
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

    pub(crate) fn respond(&self, id: &str, approved: bool, scope: &Value) -> bool {
        let Ok(_) = self.pending.respond_with(id, |request| {
            Ok(if !approved {
                Decision::Denied
            } else if scope == "session" && request["scopePath"].is_string() {
                Decision::Session
            } else {
                Decision::Once
            })
        }) else {
            return false;
        };
        true
    }

    pub(crate) fn forget_write_grants(&self, sessions: &[String]) {
        let mut grants = self.write_grants.lock().unwrap();
        for session in sessions {
            grants.remove(session);
        }
    }
}

pub(crate) struct TurnApproval {
    approvals: Approvals,
    stopped: Arc<AtomicBool>,
    computer_actions: Arc<ComputerActivities>,
    pub(crate) session: String,
    pub(crate) turn: String,
}

#[derive(Default)]
pub(crate) struct ComputerActivities {
    next_id: AtomicUsize,
    entries: Mutex<Vec<(usize, Activity)>>,
}

impl ComputerActivities {
    pub(crate) fn current(&self) -> Option<Activity> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .max_by(|(left_id, left), (right_id, right)| {
                left.phase
                    .cmp(&right.phase)
                    .then_with(|| left_id.cmp(right_id))
            })
            .map(|(_, activity)| activity.clone())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.lock().unwrap().is_empty()
    }
}

pub(crate) struct ComputerAction<'a> {
    activities: &'a ComputerActivities,
    id: usize,
    notify: &'a (dyn Fn(Value) + Sync),
}

impl ComputerAction<'_> {
    fn publish(&self) {
        (self.notify)(json!({"jsonrpc":"2.0","method":"computer/activityChanged","params":{}}));
    }

    pub(crate) fn executing(&self, phase: ActivityPhase) {
        if let Some((_, activity)) = self
            .activities
            .entries
            .lock()
            .unwrap()
            .iter_mut()
            .find(|(id, _)| *id == self.id)
        {
            activity.phase = phase;
        }
        self.publish();
    }
}

impl Drop for ComputerAction<'_> {
    fn drop(&mut self) {
        self.activities
            .entries
            .lock()
            .unwrap()
            .retain(|(id, _)| *id != self.id);
        self.publish();
    }
}

impl TurnApproval {
    pub(crate) fn new(
        approvals: Approvals,
        stopped: Arc<AtomicBool>,
        computer_actions: Arc<ComputerActivities>,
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
        activity: Activity,
        notify: &'a (dyn Fn(Value) + Sync),
    ) -> ComputerAction<'a> {
        let id = self
            .computer_actions
            .next_id
            .fetch_add(1, Ordering::Relaxed);
        self.computer_actions
            .entries
            .lock()
            .unwrap()
            .push((id, activity));
        let action = ComputerAction {
            activities: &self.computer_actions,
            id,
            notify,
        };
        action.publish();
        action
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
        self.confirm(
            json!({"kind":"write","title":title,"detail":path,"cwd":cwd}),
            stop,
            notify,
        )
        .await
        .map(|decision| decision != Decision::Denied)
    }

    pub(crate) async fn confirm_external_write(
        &self,
        title: &str,
        path: &str,
        cwd: &str,
        scope: Option<&Path>,
        stop: &mut oneshot::Receiver<()>,
        notify: &(dyn Fn(Value) + Sync),
    ) -> Result<Decision, ()> {
        let mut payload = json!({"kind":"write","title":title,"detail":path,"cwd":cwd});
        if let Some(scope) = scope {
            payload["scopePath"] = json!(scope);
        }
        self.confirm(payload, stop, notify).await
    }

    pub(crate) fn granted_write(&self, path: &Path) -> bool {
        self.approvals
            .write_grants
            .lock()
            .unwrap()
            .get(&self.session)
            .is_some_and(|scopes| scopes.iter().any(|scope| path.starts_with(scope)))
    }

    pub(crate) fn write_grants(&self) -> Vec<PathBuf> {
        self.approvals
            .write_grants
            .lock()
            .unwrap()
            .get(&self.session)
            .map(|scopes| scopes.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub(crate) fn grant_write(&self, scope: PathBuf) {
        let mut grants = self.approvals.write_grants.lock().unwrap();
        if !self.stopped() {
            grants
                .entry(self.session.clone())
                .or_default()
                .insert(scope);
        }
    }

    pub(crate) async fn confirm_command(
        &self,
        command: &str,
        cwd: &Path,
        reason: Option<&str>,
        sandboxed: bool,
        stop: &mut oneshot::Receiver<()>,
        notify: &(dyn Fn(Value) + Sync),
    ) -> Result<bool, ()> {
        self.confirm(
            json!({
                "kind":"exec","title":"执行命令","detail":command,
                "cwd":cwd.to_string_lossy(),"reason":reason,"sandboxed":sandboxed
            }),
            stop,
            notify,
        )
        .await
        .map(|decision| decision != Decision::Denied)
    }

    pub(crate) async fn confirm_tool(
        &self,
        title: &str,
        detail: &str,
        stop: &mut oneshot::Receiver<()>,
        notify: &(dyn Fn(Value) + Sync),
    ) -> Result<bool, ()> {
        self.confirm(
            json!({"kind":"tool","title":title,"detail":detail,"cwd":""}),
            stop,
            notify,
        )
        .await
        .map(|decision| decision != Decision::Denied)
    }

    async fn confirm(
        &self,
        mut payload: Value,
        stop: &mut oneshot::Receiver<()>,
        notify: &(dyn Fn(Value) + Sync),
    ) -> Result<Decision, ()> {
        if self.stopped() {
            return Err(());
        }
        payload["sessionId"] = json!(self.session);
        payload["turnId"] = json!(self.turn);
        match self
            .approvals
            .pending
            .ask("approval", "approval/request", payload, None, stop, notify)
            .await
        {
            Ok(approved) => Ok(approved),
            Err(WaitError::Unavailable) => Ok(Decision::Denied),
            Err(WaitError::Stopped | WaitError::TimedOut) => Err(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer::{Action, ElementOperation, ElementTarget};

    #[test]
    fn desktop_status_keeps_the_executing_target_and_omits_element_secrets() {
        let activities = Arc::<ComputerActivities>::default();
        let approval = TurnApproval::new(
            Approvals::default(),
            Arc::default(),
            activities.clone(),
            "session".into(),
            "turn".into(),
        );
        let operation = Action::Element(
            ElementTarget {
                pid: 76,
                window_id: 32,
                token: "private-element-token".into(),
            },
            ElementOperation::SetValue("private-field-text".into()),
        );
        let notify = |_| ();
        let running = approval.begin_computer_action(operation.activity(), &notify);
        running.executing(operation.execution_phase());
        let waiting = approval.begin_computer_action(
            Action::Windows {
                app: None,
                pid: Some(21),
            }
            .activity(),
            &notify,
        );
        assert_eq!(
            json!(activities.current()),
            json!({
                "action":"set_value","app":"","pid":76,"windowId":32,"phase":"controlling"
            })
        );
        drop(running);
        assert_eq!(json!(activities.current())["pid"], 21);
        assert_eq!(json!(activities.current())["phase"], "awaitingApproval");
        drop(waiting);
        assert!(activities.is_empty());
    }
}
