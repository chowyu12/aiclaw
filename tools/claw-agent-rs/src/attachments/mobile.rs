use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::host_request::{Requests, WaitError};

const MAX_PAGINATED_BYTES: usize = 32 * 1024;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

#[derive(Clone, Default)]
pub(crate) struct Mobile(Requests<Result<String, String>>);

#[derive(Deserialize, Serialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Query {
    #[serde(skip_serializing_if = "Option::is_none")]
    attachment_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    member: Option<String>,
    mode: Mode,
    #[serde(skip_serializing_if = "Option::is_none")]
    section: Option<usize>,
    offset: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Index,
    Read,
}

impl Mobile {
    pub(crate) async fn read(
        &self,
        session: &str,
        turn: &str,
        arguments: &str,
        stop: &mut oneshot::Receiver<()>,
        notify: &(dyn Fn(Value) + Sync),
    ) -> Result<Result<String, String>, WaitError> {
        let Ok(query) = serde_json::from_str::<Query>(arguments) else {
            return Ok(Err("附件读取参数无效".into()));
        };
        if query.section == Some(0)
            || u32::try_from(query.offset).is_err()
            || query
                .limit
                .is_some_and(|limit| !(1..=MAX_PAGINATED_BYTES).contains(&limit))
            || query
                .attachment_id
                .as_ref()
                .is_some_and(|id| id.is_empty() || id.len() > 128)
            || query
                .member
                .as_ref()
                .is_some_and(|member| member.len() > 4096)
        {
            return Ok(Err("附件读取参数无效".into()));
        }
        let mut params = json!(query);
        // The owning session comes from the accepted turn, never from model input.
        params["sessionId"] = json!(session);
        params["turnId"] = json!(turn);
        self.0
            .ask(
                "attachment",
                "attachment/request",
                params,
                Some(Duration::from_secs(120)),
                stop,
                notify,
            )
            .await
    }

    pub(crate) fn respond(&self, id: &str, frame: &Value) {
        let result = if let Some(text) = frame["result"]["text"].as_str() {
            if text.len() <= MAX_RESPONSE_BYTES {
                Ok(text.to_owned())
            } else {
                Err("附件内容超过读取限制，请缩小分页范围".into())
            }
        } else {
            Err(frame["error"]["message"]
                .as_str()
                .filter(|message| message.len() <= 1024)
                .unwrap_or("手机端无法读取此附件")
                .to_owned())
        };
        self.0.respond(id, Some(result));
    }

    pub(crate) fn pending(&self) -> Vec<Value> {
        self.0.pending()
    }
}
