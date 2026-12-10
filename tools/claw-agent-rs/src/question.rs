use std::{collections::HashSet, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::host_request::{Requests, WaitError};

pub(crate) type Questions = Requests<Answer>;
pub(crate) const METHOD: &str = "userInput/request";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Question {
    question: String,
    #[serde(default)]
    options: Vec<OptionItem>,
    #[serde(default)]
    multi_select: bool,
}

#[derive(Serialize, Deserialize)]
struct OptionItem {
    label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    description: String,
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct Answer {
    #[serde(default)]
    selected: Vec<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    skipped: bool,
}

pub(crate) fn definition() -> Value {
    json!({
        "name":"ask_user",
        "description":"Pause this turn to ask the user one question only when a decision is required and cannot be inferred. Offer 2–4 options when useful. Users may choose, write their own answer, or skip.",
        "parameters":{"type":"object","required":["question"],"additionalProperties":false,"properties":{
            "question":{"type":"string","description":"The question to answer"},
            "options":{"type":"array","maxItems":6,"items":{"type":"object","required":["label"],"additionalProperties":false,
                "properties":{"label":{"type":"string"},"description":{"type":"string"}}}},
            "multiSelect":{"type":"boolean"}
        }}
    })
}

impl Question {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let mut args: Self = serde_json::from_str(raw).map_err(|_| "提问参数无效")?;
        args.question = shorten(args.question.trim(), 500);
        if args.question.is_empty() {
            return Err("问题（question）不能为空".into());
        }
        let mut seen = HashSet::new();
        args.options.retain_mut(|option| {
            option.label = shorten(option.label.trim(), 200);
            option.description = shorten(option.description.trim(), 500);
            !option.label.is_empty() && seen.insert(option.label.clone())
        });
        args.options.truncate(6);
        args.multi_select &= args.options.len() > 1;
        Ok(args)
    }

    pub(crate) async fn ask(
        &self,
        requests: &Questions,
        session: &str,
        turn: &str,
        stop: &mut oneshot::Receiver<()>,
        notify: &(dyn Fn(Value) + Sync),
    ) -> Result<String, WaitError> {
        let answer = requests.ask(
            "question", METHOD,
            json!({"sessionId":session,"turnId":turn,"question":self.question,"options":self.options,
                "multiSelect":self.multi_select,"at":chrono::Utc::now().timestamp_millis()}),
            Some(Duration::from_secs(30 * 60)), stop, notify,
        ).await?;
        Ok(self.describe(answer))
    }

    fn describe(&self, answer: Answer) -> String {
        if answer.skipped {
            return "用户跳过了这个问题，没有回答。按你的最佳判断继续，并说明你的假设。".into();
        }
        let mut selections = Vec::new();
        for label in &answer.selected {
            if self.options.iter().any(|option| &option.label == label)
                && !selections.contains(&label.as_str())
            {
                selections.push(label.as_str());
                if !self.multi_select {
                    break;
                }
            }
        }
        let mut parts = Vec::new();
        if !selections.is_empty() {
            parts.push(format!("用户选了：{}", selections.join("、")));
        }
        let text = shorten(answer.text.trim(), 4000);
        if !text.is_empty() {
            parts.push(format!("用户写道：{text}"));
        }
        if parts.is_empty() {
            return "用户没有给出回答。按你的最佳判断继续，并说明你的假设。".into();
        }
        parts.join("\n")
    }
}

fn shorten(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.into(),
    }
}
