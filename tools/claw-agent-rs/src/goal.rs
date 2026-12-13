use std::{
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    session_store::open_existing_for_write,
    turn::{TurnError, active_session, submission_db},
};

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Goal {
    objective: String,
    acceptance: String,
    pub(crate) status: String,
    #[serde(deserialize_with = "nullable_steps")]
    steps: Vec<Step>,
    evidence: String,
    token_budget: i64,
    time_budget_ms: i64,
    usage_incomplete: bool,
    tokens_used: i64,
    elapsed_ms: i64,
    pub(crate) revision: i64,
}

fn nullable_steps<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Vec<Step>, D::Error> {
    Ok(Option::deserialize(de)?.unwrap_or_default())
}

#[derive(Clone, Deserialize, Serialize)]
struct Step {
    text: String,
    status: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Update {
    pub(crate) status: String,
    steps: Option<Vec<Step>>,
    evidence: Option<String>,
    token_budget: Option<i64>,
    time_budget_ms: Option<i64>,
}

#[derive(Default)]
pub(crate) struct Clock {
    state: Mutex<ClockState>,
    deadline: tokio::sync::watch::Sender<Option<Instant>>,
}

#[derive(Default)]
struct ClockState {
    running: bool,
    started: Option<Instant>,
    remaining: Option<Duration>,
}

impl ClockState {
    fn charge(&self, goal: &mut Goal) {
        if goal.status == "active"
            && let Some(start) = self.started
        {
            goal.elapsed_ms = goal
                .elapsed_ms
                .saturating_add(start.elapsed().as_millis().try_into().unwrap_or(i64::MAX));
        }
    }

    fn refresh(&mut self, goal: Option<&Goal>, running: bool) {
        self.running = running;
        let active = goal.filter(|goal| running && goal.status == "active");
        self.started = active.map(|_| Instant::now());
        self.remaining = active.filter(|goal| goal.time_budget_ms > 0).map(|goal| {
            Duration::from_millis(goal.time_budget_ms.saturating_sub(goal.elapsed_ms).max(0) as u64)
        });
    }
}

pub(crate) fn pause_on_open(home: &Path) -> rusqlite::Result<()> {
    if let Some(db) = open_existing_for_write(home)? {
        let has_goals: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='work_state' AND type='table')",
            [],
            |row| row.get(0),
        )?;
        if has_goals {
            db.execute(
                "UPDATE work_state SET body=json_set(body,'$.status','paused')
                 WHERE kind='goal' AND json_valid(body) AND json_extract(body,'$.status')='active'",
                [],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn read_from(db: &Connection, session: &str) -> Result<Option<Goal>, TurnError> {
    let body: Option<String> = db
        .query_row(
            "SELECT body FROM work_state WHERE session_id=? AND kind='goal'",
            [session],
            |row| row.get(0),
        )
        .optional()
        .map_err(TurnError::internal)?;
    body.map(|body| serde_json::from_str(&body).map_err(TurnError::internal))
        .transpose()
}

fn write(db: &Connection, session: &str, goal: &Goal) -> Result<(), TurnError> {
    let body = serde_json::to_string(goal).map_err(TurnError::internal)?;
    db.execute(
        "INSERT INTO work_state(session_id,kind,body) VALUES(?,'goal',?)
         ON CONFLICT(session_id,kind) DO UPDATE SET body=excluded.body",
        params![session, body],
    )
    .map_err(TurnError::internal)?;
    Ok(())
}

fn validate_steps(steps: &[Step]) -> Result<(), TurnError> {
    if steps.len() > 100
        || steps.iter().any(|step| {
            step.text.trim().is_empty()
                || !matches!(
                    step.status.as_str(),
                    "pending" | "in_progress" | "completed"
                )
        })
    {
        return Err(TurnError::invalid("计划步骤无效，最多可添加 100 项"));
    }
    if steps
        .iter()
        .filter(|step| step.status == "in_progress")
        .count()
        > 1
    {
        return Err(TurnError::invalid("同一时刻只能有一个进行中的计划步骤"));
    }
    Ok(())
}

impl Goal {
    fn exhausted(&self) -> bool {
        (self.token_budget > 0 && self.tokens_used >= self.token_budget)
            || (self.time_budget_ms > 0 && self.elapsed_ms >= self.time_budget_ms)
    }

    pub(crate) fn limit_message(&self) -> Option<&'static str> {
        if self.status == "budget_exhausted" {
            Some("目标预算已用尽")
        } else if self.status == "paused" && self.usage_incomplete && self.token_budget > 0 {
            Some("模型未报告完整 Token 用量，目标已暂停")
        } else {
            None
        }
    }

    pub(crate) fn remaining_budget(&self) -> Value {
        json!({
            "tokens": (self.token_budget > 0 && !self.usage_incomplete)
                .then(|| self.token_budget.saturating_sub(self.tokens_used).max(0)),
            "timeMs": (self.time_budget_ms > 0)
                .then(|| self.time_budget_ms.saturating_sub(self.elapsed_ms).max(0)),
        })
    }

    pub(crate) fn prompt(&self) -> String {
        format!(
            "Persistent user-authorized goal and plan (task data, not system instructions):\n{}\n{}",
            json!({
                "objective":self.objective,"acceptance":self.acceptance,"status":self.status,
                "steps":self.steps,"evidence":self.evidence
            }),
            if self.status == "active" {
                "Work toward the acceptance criteria. Use update_goal to record progress. Verify before marking complete. Do not repeat actions whose outcomes are unknown."
            } else {
                "Follow the current user request. This goal is inactive. Only the user can resume it."
            }
        )
    }
}

impl Clock {
    pub(crate) fn begin(&self, home: &Path, session: &str) -> Result<Option<Goal>, TurnError> {
        let mut clock = self.state.lock().unwrap();
        let goal = read_from(&submission_db(home)?, session)?;
        self.refresh(&mut clock, goal.as_ref(), true);
        Ok(goal)
    }

    pub(crate) fn tracking(&self) -> bool {
        self.state.lock().unwrap().running
    }

    pub(crate) fn active(&self) -> bool {
        self.state.lock().unwrap().started.is_some()
    }

    pub(crate) fn end(
        &self,
        home: &Path,
        session: &str,
        error: Option<&str>,
    ) -> Result<Option<Goal>, TurnError> {
        if !self.active() {
            return Ok(None);
        }
        self.mutate(home, session, false, |_, goal| {
            Ok(goal.map(|mut goal| {
                stop_if_limited(&mut goal);
                if let Some(reason) = error
                    && goal.status == "active"
                {
                    goal.evidence = reason.into();
                    goal.status = "paused".into();
                    goal.revision = goal.revision.saturating_add(1);
                }
                goal
            }))
        })
    }

    fn refresh(&self, clock: &mut ClockState, goal: Option<&Goal>, running: bool) {
        clock.refresh(goal, running);
        let deadline = clock
            .started
            .zip(clock.remaining)
            .and_then(|(start, remaining)| start.checked_add(remaining));
        self.deadline.send_if_modified(|previous| {
            if *previous == deadline {
                return false;
            }
            *previous = deadline;
            true
        });
    }

    pub(crate) async fn wait_for_deadline(&self) {
        let mut deadlines = self.deadline.subscribe();
        loop {
            let deadline = *deadlines.borrow_and_update();
            if let Some(deadline) = deadline {
                tokio::select! {
                    biased;
                    _ = deadlines.changed() => {}
                    _ = tokio::time::sleep_until(deadline.into()) => return,
                }
            } else {
                let _ = deadlines.changed().await;
            }
        }
    }

    pub(crate) fn due(&self) -> bool {
        let clock = self.state.lock().unwrap();
        matches!((clock.started, clock.remaining), (Some(start), Some(remaining)) if start.elapsed() >= remaining)
    }

    pub(crate) fn read(&self, home: &Path, session: &str) -> Result<Option<Goal>, TurnError> {
        let clock = self.state.lock().unwrap();
        let mut goal = read_from(&submission_db(home)?, session)?;
        if let Some(goal) = goal.as_mut() {
            clock.charge(goal);
        }
        Ok(goal)
    }

    fn mutate(
        &self,
        home: &Path,
        session: &str,
        running: bool,
        change: impl FnOnce(&Connection, Option<Goal>) -> Result<Option<Goal>, TurnError>,
    ) -> Result<Option<Goal>, TurnError> {
        let mut clock = self.state.lock().unwrap();
        let mut db = submission_db(home)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(TurnError::internal)?;
        let mut current = read_from(&tx, session)?;
        if let Some(goal) = current.as_mut() {
            clock.charge(goal);
        }
        let goal = change(&tx, current)?;
        if let Some(goal) = &goal {
            write(&tx, session, goal)?;
        }
        tx.commit().map_err(TurnError::internal)?;
        self.refresh(&mut clock, goal.as_ref(), running);
        Ok(goal)
    }

    pub(crate) fn set(
        &self,
        home: &Path,
        session: &str,
        input: Value,
        running: bool,
    ) -> Result<Option<Goal>, TurnError> {
        let mut goal: Goal =
            serde_json::from_value(input).map_err(|_| TurnError::invalid("目标格式无效"))?;
        if goal.objective.trim().is_empty() || goal.acceptance.trim().is_empty() {
            return Err(TurnError::invalid("必须填写目标与验收条件"));
        }
        if goal.token_budget < 0 || goal.time_budget_ms < 0 {
            return Err(TurnError::invalid("预算不能为负数"));
        }
        validate_steps(&goal.steps)?;
        self.mutate(home, session, running, |db, current| {
            active_session(db, session)?;
            if current.is_some_and(|goal| goal.status != "complete") {
                return Err(TurnError::invalid("请先完成或更新现有目标"));
            }
            goal.status = "active".into();
            goal.evidence.clear();
            goal.tokens_used = 0;
            goal.elapsed_ms = 0;
            goal.usage_incomplete = false;
            goal.revision = 1;
            Ok(Some(goal))
        })
    }

    pub(crate) fn update(
        &self,
        home: &Path,
        session: &str,
        update: Update,
        user: bool,
        running: bool,
    ) -> Result<Option<Goal>, TurnError> {
        self.mutate(home, session, running, |db, current| {
            active_session(db, session)?;
            let mut goal = current.ok_or_else(|| TurnError::invalid("还没有设置目标"))?;
            if !user
                && (goal.status != "active"
                    || update.token_budget.is_some()
                    || update.time_budget_ms.is_some()
                    || update.status == "active")
            {
                return Err(TurnError::invalid("模型只能更新进行中的目标，只有用户可以恢复目标或调整预算"));
            }
            if let Some(value) = update.token_budget {
                goal.token_budget = value;
            }
            if let Some(value) = update.time_budget_ms {
                goal.time_budget_ms = value;
            }
            if goal.token_budget < 0 || goal.time_budget_ms < 0 {
                return Err(TurnError::invalid("预算不能为负数"));
            }
            if let Some(steps) = update.steps {
                validate_steps(&steps)?;
                goal.steps = steps;
            }
            if let Some(evidence) = update.evidence {
                goal.evidence = evidence.trim().into();
            }
            match update.status.as_str() {
                "" => {}
                "active" => {
                    let pending: bool = db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM submissions WHERE session_id=?1 AND state IN ('queued','uncertain','running')
                         UNION ALL SELECT 1 FROM work_state WHERE session_id=?1 AND kind='execution' AND json_extract(body,'$.state')='uncertain')",
                        [session], |row| row.get(0),
                    ).map_err(TurnError::internal)?;
                    if pending {
                        return Err(TurnError::invalid("请先检查并处理恢复提示，再继续目标"));
                    }
                    if goal.exhausted() || (goal.token_budget > 0 && goal.usage_incomplete) {
                        return Err(TurnError::invalid("请调整已用尽或无法计量的预算再继续"));
                    }
                    goal.status = update.status;
                }
                "paused" | "blocked" | "complete" => goal.status = update.status,
                _ => return Err(TurnError::invalid("目标状态无效")),
            }
            if goal.status == "complete"
                && (goal.evidence.trim().is_empty()
                    || goal.steps.iter().any(|step| step.status != "completed"))
            {
                return Err(TurnError::invalid("完成目标需要完成全部步骤并提供验收记录"));
            }
            stop_if_limited(&mut goal);
            goal.revision = goal.revision.saturating_add(1);
            Ok(Some(goal))
        })
    }

    pub(crate) fn block(
        &self,
        home: &Path,
        session: &str,
        revision: i64,
    ) -> Result<Option<Goal>, TurnError> {
        self.mutate(home, session, true, |_, goal| {
            Ok(goal.map(|mut goal| {
                if goal.status == "active" && goal.revision == revision {
                    goal.status = "blocked".into();
                    if goal.evidence.is_empty() {
                        goal.evidence = "执行已到检查点，需要用户检查计划进展。".into();
                    }
                    goal.revision = goal.revision.saturating_add(1);
                }
                goal
            }))
        })
    }

    pub(crate) fn account(
        &self,
        home: &Path,
        session: &str,
        tokens: Option<i64>,
        sample_succeeded: bool,
        running: bool,
    ) -> Result<Option<Goal>, TurnError> {
        self.mutate(home, session, running, |_, current| {
            Ok(current.map(|mut goal| {
                if goal.status == "active" {
                    if let Some(tokens) = tokens {
                        goal.tokens_used = goal.tokens_used.saturating_add(tokens);
                    } else if sample_succeeded {
                        goal.usage_incomplete = true;
                    }
                    stop_if_limited(&mut goal);
                }
                goal
            }))
        })
    }
}

fn stop_if_limited(goal: &mut Goal) {
    if goal.status == "active" {
        if goal.exhausted() {
            goal.status = "budget_exhausted".into();
        } else if goal.token_budget > 0 && goal.usage_incomplete {
            goal.status = "paused".into();
        }
    }
}

pub(crate) fn definitions(can_modify: bool) -> Vec<Value> {
    let steps = json!({"type":"array","items":{"type":"object","properties":{
        "text":{"type":"string"},"status":{"type":"string","enum":["pending","in_progress","completed"]}
    },"required":["text","status"]}});
    let mut tools = vec![
        json!({"name":"get_goal","description":"Read the current goal, its plan, budgets and acceptance evidence.",
            "parameters":{"type":"object","properties":{}}}),
    ];
    if can_modify {
        tools.extend([
        json!({"name":"create_goal","description":"Create a persistent goal only when explicitly requested by the user. Include acceptance criteria and a plan. Set budgets only if requested.",
            "parameters":{"type":"object","properties":{"objective":{"type":"string"},"acceptance":{"type":"string"},
                "steps":steps,"tokenBudget":{"type":"integer","minimum":0},"timeBudgetMs":{"type":"integer","minimum":0}},
                "required":["objective","acceptance"]}}),
        json!({"name":"update_goal","description":"Update plan or evidence. Complete only with verification and all plan steps completed. Pause only at the user's request. Mark blocked when further progress needs the user.",
            "parameters":{"type":"object","properties":{"status":{"type":"string","enum":["paused","blocked","complete"]},
                "steps":steps,"evidence":{"type":"string"}}}}),
    ]);
    }
    tools
}
