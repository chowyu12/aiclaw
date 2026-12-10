mod rule;

use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use chrono::{DateTime, Utc};
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use rule::{Due, Rule};

#[derive(Clone)]
pub(crate) struct Store {
    path: PathBuf,
    gate: Arc<Mutex<HashMap<String, Report>>>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Cron,
    Followup,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Running,
    Ok,
    Failed,
    Missed,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Notification {
    All,
    Changes,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Task {
    id: String,
    name: String,
    prompt: String,
    rule: Rule,
    enabled: bool,
    workspace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<Mode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    notification_policy: Option<Notification>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_when: Option<String>,
    created_at: DateTime<Utc>,
    anchor_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_run_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_status: Option<Status>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_result_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stopped_reason: Option<String>,
    #[serde(flatten)]
    other_fields: HashMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Input {
    id: Option<String>,
    name: String,
    prompt: String,
    rule: Rule,
    enabled: Option<bool>,
    workspace: Option<String>,
    mode: Option<Mode>,
    session_id: Option<String>,
    notification_policy: Option<Notification>,
    stop_when: Option<String>,
}

pub(crate) struct Run {
    task: Task,
    pub(crate) id: String,
}

#[derive(Deserialize)]
struct Report {
    id: String,
    run_id: String,
    result: String,
    result_key: String,
    #[serde(default)]
    complete: bool,
}

pub(crate) fn definitions(can_modify: bool) -> Vec<Value> {
    let tool = |name, description, properties: Value, required: &[&str]| {
        json!({"name":name,"description":description,"parameters":{"type":"object",
            "properties":properties,"required":required,"additionalProperties":false}})
    };
    let mut tools = vec![
        tool(
            "schedule_list",
            "List scheduled tasks and their next run times.",
            json!({}),
            &[],
        ),
        tool(
            "schedule_report",
            "Record a follow-up result for the scheduled run currently executing. Use the supplied task ID and run ID. Keep the comparison key stable across unchanged observations.",
            json!({"id":{"type":"string"},"run_id":{"type":"string"},"result":{"type":"string"},
                 "result_key":{"type":"string"},"complete":{"type":"boolean"}}),
            &["id", "run_id", "result", "result_key"],
        ),
    ];
    if can_modify {
        tools.extend([
            tool("schedule_create", "Schedule a task explicitly requested by the user. Followup continues the current chat. Cron uses a dedicated chat. Local clock rules only run while the app is open.",
                 json!({"name":{"type":"string"},"prompt":{"type":"string"},
                     "kind":{"type":"string","enum":["daily","weekdays","weekly","interval","once"]},
                     "time":{"type":"string"},"days":{"type":"array","items":{"type":"integer","minimum":0,"maximum":6}},
                     "every_minutes":{"type":"integer","minimum":5},"at":{"type":"string","description":"ISO 8601 time with a UTC offset"},
                     "mode":{"type":"string","enum":["cron","followup"]},"notification_policy":{"type":"string","enum":["changes","all"]},
                     "stop_when":{"type":"string"},"use_workspace":{"type":"boolean"}}),
                 &["name","prompt","kind"]),
            tool("schedule_delete", "Delete a scheduled task by ID after the user's request.", json!({"id":{"type":"string"}}), &["id"]),
        ]);
    }
    tools
}

pub(crate) fn model_input(value: &Value, session: &str, workdir: &str) -> Result<Value, String> {
    let input = json!({"name":value["name"],"prompt":value["prompt"],
        "mode":value["mode"].as_str().unwrap_or("followup"),"sessionId":session,
        "workspace":if value["use_workspace"] == false { "" } else { workdir },
        "notificationPolicy":value["notification_policy"],"stopWhen":value["stop_when"],
        "rule":{"kind":value["kind"],"time":value["time"],"days":value["days"],
            "at":value["at"],"everyMinutes":value["every_minutes"]}});
    let parsed: Input = serde_json::from_value(input.clone()).map_err(|_| "定时任务参数无效")?;
    let mut rule = parsed.rule;
    rule.normalize()?;
    Ok(input)
}

impl Store {
    pub(crate) fn open(path: PathBuf) -> Self {
        let store = Self {
            path,
            gate: Arc::default(),
        };
        // Keep corrupt storage untouched and let the settings page expose the error.
        let _ = store.recover_interrupted();
        store
    }

    fn recover_interrupted(&self) -> Result<(), String> {
        let _guard = self.gate.lock().unwrap();
        let mut tasks = self.read()?;
        let mut changed = false;
        for task in tasks
            .iter_mut()
            .filter(|task| task.last_status == Some(Status::Running))
        {
            task.enabled = false;
            task.last_status = Some(Status::Failed);
            task.last_error = Some("上次执行结果不确定，请检查原会话后再启用".into());
            changed = true;
        }
        if changed {
            self.write(&tasks)?;
        }
        Ok(())
    }

    fn read(&self) -> Result<Vec<Task>, String> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("无法读取定时任务文件：{error}")),
        };
        let mut tasks: Vec<Task> =
            serde_json::from_slice(&bytes).map_err(|_| "定时任务文件格式无效，已保留原文件")?;
        let mut ids = std::collections::HashSet::new();
        for task in &mut tasks {
            if task.id.is_empty() || !ids.insert(task.id.clone()) || task.rule.normalize().is_err()
            {
                return Err("定时任务文件格式无效，已保留原文件".into());
            }
        }
        Ok(tasks)
    }

    fn write(&self, tasks: &[Task]) -> Result<(), String> {
        let parent = self.path.parent().ok_or("定时任务目录不存在")?;
        fs::create_dir_all(parent).map_err(|_| "无法创建定时任务目录")?;
        let mut temp =
            tempfile::NamedTempFile::new_in(parent).map_err(|_| "无法创建定时任务暂存文件")?;
        serde_json::to_writer_pretty(&mut temp, tasks).map_err(|_| "无法编码定时任务")?;
        temp.write_all(b"\n")
            .and_then(|_| temp.as_file().sync_all())
            .map_err(|_| "无法保存定时任务")?;
        temp.persist(&self.path)
            .map_err(|_| "无法替换定时任务文件")?;
        Ok(())
    }

    pub(crate) fn list(&self) -> Result<Vec<Value>, String> {
        let _guard = self.gate.lock().unwrap();
        let now = Utc::now();
        let zone = TimeZone::system();
        let mut tasks = self.read()?;
        tasks.sort_by_cached_key(|task| {
            let next = task.next(now, &zone);
            (next.is_none(), next)
        });
        Ok(tasks.iter().map(|task| task.view(now, &zone)).collect())
    }

    pub(crate) fn save(&self, value: Value) -> Result<Value, String> {
        let mut input: Input = serde_json::from_value(value).map_err(|_| "定时任务参数无效")?;
        let name = input.name.trim();
        let prompt = input.prompt.trim();
        if name.is_empty() || prompt.is_empty() {
            return Err("任务名称和提示词不能为空".into());
        }
        input.rule.normalize()?;
        let _guard = self.gate.lock().unwrap();
        let mut tasks = self.read()?;
        let now = Utc::now();
        let task = if let Some(id) = input.id.as_deref().filter(|id| !id.is_empty()) {
            tasks
                .iter_mut()
                .find(|task| task.id == id)
                .ok_or("没有这个任务")?
        } else {
            tasks.push(Task::new(now, input.rule.clone()));
            tasks.last_mut().unwrap()
        };
        if task.last_status == Some(Status::Running) {
            return Err("任务执行中，请结束后再修改".into());
        }
        let mode = input.mode.or(task.mode).unwrap_or_default();
        let session = input
            .session_id
            .or_else(|| task.session_id.clone())
            .filter(|id| !id.trim().is_empty())
            .map(|id| id.trim().to_owned());
        let session = match mode {
            Mode::Followup => Some(session.ok_or("请选择跟进的会话")?),
            Mode::Cron => None,
        };
        if task.mode != Some(mode) || task.session_id != session {
            task.last_result = None;
            task.last_result_key = None;
        }
        task.name = name.into();
        task.prompt = prompt.into();
        task.mode = Some(mode);
        task.session_id = session;
        task.notification_policy = Some(match mode {
            Mode::Cron => Notification::All,
            Mode::Followup => input
                .notification_policy
                .or(task.notification_policy)
                .unwrap_or(Notification::Changes),
        });
        if let Some(workspace) = input.workspace {
            task.workspace = workspace.trim().into();
        }
        if let Some(stop_when) = input.stop_when {
            task.stop_when = Some(stop_when.trim().into());
        }
        if task.rule != input.rule {
            task.rule = input.rule;
            task.anchor_at = now;
        }
        if let Some(enabled) = input.enabled {
            task.set_enabled(enabled, now);
        }
        let result = task.view(now, &TimeZone::system());
        self.write(&tasks)?;
        Ok(result)
    }

    pub(crate) fn toggle(&self, id: &str, enabled: bool) -> Result<bool, String> {
        self.modify(id, |task| {
            task.set_enabled(enabled, Utc::now());
            Ok(())
        })
        .map(|result| result.is_some())
    }

    pub(crate) fn delete(&self, id: &str) -> Result<bool, String> {
        let _guard = self.gate.lock().unwrap();
        let mut tasks = self.read()?;
        let Some(index) = tasks.iter().position(|task| task.id == id) else {
            return Ok(false);
        };
        if tasks[index].last_status == Some(Status::Running) {
            return Err("任务执行中，请结束后再删除".into());
        }
        tasks.remove(index);
        self.write(&tasks)?;
        Ok(true)
    }

    pub(crate) fn due(&self, now: DateTime<Utc>) -> Result<(Vec<String>, bool), String> {
        let _guard = self.gate.lock().unwrap();
        let mut tasks = self.read()?;
        let zone = TimeZone::system();
        let mut due = Vec::new();
        let mut changed = false;
        for task in tasks
            .iter_mut()
            .filter(|task| task.enabled && task.last_status != Some(Status::Running))
        {
            match task.rule.due(task.anchor_at, now, &zone) {
                Due::Run => due.push(task.id.clone()),
                Due::Missed => {
                    task.anchor_at = now;
                    task.last_status = Some(Status::Missed);
                    task.last_error = Some("应用未运行，错过时间过长，本次未补跑".into());
                    changed = true;
                }
                Due::Wait => {}
            }
        }
        if changed {
            self.write(&tasks)?;
        }
        Ok((due, changed))
    }

    pub(crate) fn claim(
        &self,
        id: &str,
        automatic: bool,
        now: DateTime<Utc>,
    ) -> Result<Run, String> {
        let _guard = self.gate.lock().unwrap();
        let mut tasks = self.read()?;
        let index = tasks
            .iter()
            .position(|task| task.id == id)
            .ok_or("没有这个任务")?;
        let task = &tasks[index];
        if task.last_status == Some(Status::Running) {
            return Err("任务已经在执行".into());
        }
        if automatic
            && (!task.enabled
                || task.rule.due(task.anchor_at, now, &TimeZone::system()) != Due::Run)
        {
            return Err("任务尚未到运行时间".into());
        }
        if task.followup()
            && tasks.iter().any(|other| {
                other.last_status == Some(Status::Running)
                    && other.last_session_id == task.session_id
            })
        {
            return Err("原会话已有跟进任务在执行".into());
        }
        let task = &mut tasks[index];
        let id = format!("run_{}", Uuid::new_v4().simple());
        task.last_run_id = Some(id.clone());
        task.last_run_at = Some(now);
        task.last_status = Some(Status::Running);
        task.last_turn_id = None;
        task.last_error = None;
        if task.followup() {
            task.last_session_id.clone_from(&task.session_id);
        }
        if automatic {
            task.anchor_at = now;
            if matches!(task.rule, Rule::Once { .. }) {
                task.enabled = false;
            }
        }
        let run = Run {
            task: task.clone(),
            id,
        };
        self.write(&tasks)?;
        Ok(run)
    }

    pub(crate) fn bind(&self, run: &Run, session: &str, turn: &str) -> Result<(), String> {
        self.modify(&run.task.id, |task| {
            if task.last_run_id.as_deref() != Some(run.id.as_str())
                || task.last_status != Some(Status::Running)
            {
                return Err("定时任务已取消".into());
            }
            task.last_session_id = Some(session.into());
            task.last_turn_id = (!turn.is_empty()).then(|| turn.into());
            Ok(())
        })?
        .ok_or_else(|| "没有这个任务".into())
    }

    pub(crate) fn fail_start(&self, run: &Run, error: &str) {
        let _ = self.modify(&run.task.id, |task| {
            if task.last_run_id.as_deref() == Some(run.id.as_str()) {
                task.finish(Some(error), None);
            }
            Ok(())
        });
    }

    pub(crate) fn complete(
        &self,
        session: &str,
        turn: &str,
        error: Option<&str>,
    ) -> Result<Option<Value>, String> {
        let mut reports = self.gate.lock().unwrap();
        let mut tasks = self.read()?;
        let Some(task) = tasks.iter_mut().find(|task| {
            task.last_status == Some(Status::Running)
                && task.last_session_id.as_deref() == Some(session)
                && task.last_turn_id.as_deref() == Some(turn)
        }) else {
            return Ok(None);
        };
        let report = task.last_run_id.as_deref().and_then(|id| reports.get(id));
        let error = error.or_else(|| {
            (task.followup() && report.is_none()).then_some("跟进没有返回检查结果，请检查会话")
        });
        let old_key = task.last_result_key.clone();
        task.finish(error, report);
        let announce = error.is_some()
            || task.notification_policy != Some(Notification::Changes)
            || report.is_some_and(|report| Some(&report.result_key) != old_key.as_ref())
            || report.is_some_and(|report| report.complete)
                && task
                    .stop_when
                    .as_ref()
                    .is_some_and(|condition| !condition.is_empty());
        let result = json!({
            "id":task.id,"name":task.name,"sessionId":session,"ok":error.is_none(),
            "detail":error.or_else(|| report.map(|report| report.result.as_str())).unwrap_or_default(),
            "announce":announce
        });
        let run_id = task.last_run_id.clone();
        self.write(&tasks)?;
        if let Some(id) = run_id {
            reports.remove(&id);
        }
        Ok(Some(result))
    }

    pub(crate) fn report(&self, session: &str, turn: &str, raw: &str) -> Result<String, String> {
        let mut report: Report = serde_json::from_str(raw).map_err(|_| "跟进结果参数无效")?;
        report.result = report.result.trim().into();
        report.result_key = report.result_key.trim().into();
        if report.result.is_empty()
            || report.result_key.is_empty()
            || report.result.len() > 16_000
            || report.result_key.len() > 4_000
        {
            return Err("检查结果与比较标识不能为空或过长".into());
        }
        let mut reports = self.gate.lock().unwrap();
        if !self.read()?.iter().any(|task| {
            task.followup()
                && task.id == report.id
                && task.last_status == Some(Status::Running)
                && task.last_run_id.as_deref() == Some(report.run_id.as_str())
                && task.last_session_id.as_deref() == Some(session)
                && task.last_turn_id.as_deref() == Some(turn)
        }) {
            return Err("检查结果不属于当前执行".into());
        }
        reports.insert(report.run_id.clone(), report);
        Ok("已记录本次检查结果".into())
    }

    fn modify(
        &self,
        id: &str,
        update: impl FnOnce(&mut Task) -> Result<(), String>,
    ) -> Result<Option<()>, String> {
        let _guard = self.gate.lock().unwrap();
        let mut tasks = self.read()?;
        let Some(task) = tasks.iter_mut().find(|task| task.id == id) else {
            return Ok(None);
        };
        update(task)?;
        self.write(&tasks)?;
        Ok(Some(()))
    }
}

impl Run {
    pub(crate) fn name(&self) -> &str {
        &self.task.name
    }
    pub(crate) fn workspace(&self) -> &str {
        &self.task.workspace
    }
    pub(crate) fn followup(&self) -> bool {
        self.task.followup()
    }
    pub(crate) fn previous(&self) -> Option<&str> {
        self.task.last_session_id.as_deref()
    }

    pub(crate) fn prompt(&self) -> String {
        let task = &self.task;
        let text = format!(
            "(Scheduled check {}; task ID {}; run ID {}. The user may be away.)\n\n{}",
            json!(task.name),
            task.id,
            self.id,
            task.prompt
        );
        if !task.followup() {
            return text;
        }
        format!(
            "{text}\n\nPrevious result: {}\nStop condition: {}\nAfter checking, call schedule_report with id={} and run_id={}, a concise result and a stable result_key describing observed state. Keep timestamps out of result_key. Set complete only when you have verified the stop condition.",
            json!(task.last_result),
            json!(
                task.stop_when
                    .as_deref()
                    .filter(|condition| !condition.is_empty())
                    .unwrap_or("none; keep monitoring")
            ),
            json!(task.id),
            json!(self.id)
        )
    }
}

impl Task {
    fn new(now: DateTime<Utc>, rule: Rule) -> Self {
        Self {
            id: format!("t_{}", Uuid::new_v4().simple()),
            name: String::new(),
            prompt: String::new(),
            rule,
            enabled: true,
            workspace: String::new(),
            mode: None,
            session_id: None,
            notification_policy: None,
            stop_when: None,
            created_at: now,
            anchor_at: now,
            last_run_at: None,
            last_status: None,
            last_error: None,
            last_session_id: None,
            last_turn_id: None,
            last_run_id: None,
            last_result: None,
            last_result_key: None,
            stopped_reason: None,
            other_fields: HashMap::new(),
        }
    }

    fn followup(&self) -> bool {
        self.mode == Some(Mode::Followup)
    }

    fn next(&self, now: DateTime<Utc>, zone: &TimeZone) -> Option<DateTime<Utc>> {
        if self.enabled {
            self.rule
                .next(self.anchor_at.max(now), self.anchor_at, zone)
        } else {
            None
        }
    }

    fn view(&self, now: DateTime<Utc>, zone: &TimeZone) -> Value {
        let mut value = json!(self);
        value["nextRunAt"] = json!(self.next(now, zone));
        value
    }

    fn set_enabled(&mut self, enabled: bool, now: DateTime<Utc>) {
        if enabled && !self.enabled {
            self.anchor_at = now;
        }
        self.enabled = enabled;
        if enabled {
            self.stopped_reason = None;
        }
    }

    fn finish(&mut self, error: Option<&str>, report: Option<&Report>) {
        self.last_status = Some(if error.is_some() {
            Status::Failed
        } else {
            Status::Ok
        });
        self.last_error = error.map(str::to_owned);
        if error.is_some() && self.followup() {
            self.enabled = false;
        }
        if let Some(report) = report.filter(|_| error.is_none()) {
            self.last_result = Some(report.result.clone());
            self.last_result_key = Some(report.result_key.clone());
            if let Some(condition) = self
                .stop_when
                .as_ref()
                .filter(|condition| !condition.is_empty() && report.complete)
            {
                self.enabled = false;
                self.stopped_reason = Some(condition.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_tasks_recover_without_replaying_an_uncertain_execution() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("schedules.json");
        let prior = json!([{
            "id":"t_old","name":"日报","prompt":"汇总","enabled":true,"workspace":"",
            "rule":{"kind":"daily","time":"09:00"},"createdAt":"2026-01-01T00:00:00.000Z",
            "anchorAt":"2026-01-01T00:00:00.000Z","lastStatus":"running","lastRunId":"run_old",
            "lastSessionId":"s_original","otherVersion":true
        }]);
        fs::write(&path, prior.to_string()).unwrap();
        let store = Store::open(path.clone());
        let tasks = store.list().unwrap();
        assert_eq!(tasks[0]["enabled"], false);
        assert_eq!(tasks[0]["lastStatus"], "failed");
        assert_eq!(tasks[0]["lastSessionId"], "s_original");
        assert_eq!(tasks[0]["otherVersion"], true);
        assert!(store.due(Utc::now()).unwrap().0.is_empty());
        assert!(store.toggle("t_old", true).unwrap());
        fs::write(&path, "{ damaged }").unwrap();
        assert!(store.delete("t_old").is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "{ damaged }");
    }

    #[test]
    fn once_and_interval_reservations_coalesce_and_preserve_manual_schedule() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("schedules.json");
        let prior = json!([
            {"id":"t_once","name":"提醒","prompt":"提醒","enabled":true,"workspace":"",
             "rule":{"kind":"once","at":"2026-12-10T09:30:00Z"},"createdAt":"2026-12-10T09:00:00Z","anchorAt":"2026-12-10T09:00:00Z"},
            {"id":"t_often","name":"同步","prompt":"同步","enabled":true,"workspace":"",
             "rule":{"kind":"interval","everyMinutes":5},"createdAt":"2026-12-10T09:00:00Z","anchorAt":"2026-12-10T09:00:00Z"},
            {"id":"t_expired","name":"旧任务","prompt":"日报","enabled":true,"workspace":"",
             "rule":{"kind":"interval","everyMinutes":5},"createdAt":"2026-12-08T09:00:00Z","anchorAt":"2026-12-08T09:00:00Z"}
        ]);
        fs::write(&path, prior.to_string()).unwrap();
        let store = Store::open(path);
        let now = "2026-12-10T10:00:00Z".parse::<DateTime<Utc>>().unwrap();
        assert_eq!(
            store.due(now).unwrap(),
            (vec!["t_once".into(), "t_often".into()], true)
        );
        let once = store.claim("t_once", true, now).unwrap();
        assert!(store.claim("t_once", true, now).is_err());
        store.bind(&once, "s_one", "turn_one").unwrap();
        assert!(
            store
                .complete("s_one", "turn_other", None)
                .unwrap()
                .is_none()
        );
        assert!(store.complete("s_one", "turn_one", None).unwrap().is_some());
        let manual = store.claim("t_often", false, now).unwrap();
        assert_eq!(
            manual.task.anchor_at,
            "2026-12-10T09:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        store.bind(&manual, "s_auto", "turn_two").unwrap();
        assert!(
            store
                .complete("s_auto", "turn_two", None)
                .unwrap()
                .is_some()
        );
        let tasks = store.read().unwrap();
        assert!(!tasks[0].enabled);
        assert_eq!(tasks[2].anchor_at, now);
        assert!(tasks[2].last_status == Some(Status::Missed));
        assert_eq!(store.due(now).unwrap(), (vec!["t_often".into()], false));
    }
}
