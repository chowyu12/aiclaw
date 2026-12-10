use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Notify, Runtime};
use crate::{
    approval::Approvals,
    channels::{Route, Store},
    session,
};

impl Runtime {
    pub async fn run_desktop_channels(&self, notify: Notify) {
        if let Some(store) = &self.channels {
            tokio::join!(
                store.run_telegram(self.clone(), notify.clone()),
                store.run_wechat(self.clone(), notify)
            );
        }
    }

    pub(crate) async fn channel_reply(
        &self,
        store: &Store,
        route: &mut Route,
        text: &str,
        message: &str,
        stop: &CancellationToken,
        notify: Notify,
    ) -> Result<Option<String>, &'static str> {
        if stop.is_cancelled() {
            return Ok(None);
        }
        let mut scoped = self.clone();
        scoped.external_text = true;
        scoped.approvals = Approvals::default();
        scoped.attachments = None;
        scoped.mobile_attachments = None;
        scoped.mail = None;
        scoped.desktop_mail = None;
        scoped.mcp = None;
        scoped.schedules = None;
        scoped.skills = None;
        scoped.desktop_roles = Default::default();
        let store = store.clone();
        let binding = route.clone();
        let input = text.to_owned();
        let message = message.to_owned();
        let cancel = stop.clone();
        let admission = tokio::task::spawn_blocking(move || {
            scoped.admit_channel(&store, binding, input, &message, &cancel)
        })
        .await
        .map_err(|_| "无法启动渠道对话")??;
        let Some((session, pending)) = admission else {
            return Ok(None);
        };
        route.session = session.clone();
        // If cancellation won before the pending turn started, Drop retires the admission.
        if stop.is_cancelled() {
            return Ok(None);
        }
        let response = Arc::new(Mutex::new((None::<String>, false)));
        let capture = response.clone();
        let relay: Notify = Arc::new(move |event| {
            let params = &event["params"];
            match event["method"].as_str() {
                Some("item/completed") if params["item"]["kind"] == "agentMessage" => {
                    capture.lock().unwrap().0 = params["item"]["text"].as_str().map(str::to_owned);
                }
                Some("turn/completed") if params["error"].is_string() => {
                    capture.lock().unwrap().1 = true
                }
                _ => {}
            }
            notify(event);
        });
        let running = pending.run(relay);
        tokio::pin!(running);
        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                let stop_runtime = self.clone();
                tokio::task::spawn_blocking(move || {
                    let _admission = stop_runtime.admission.lock().unwrap();
                    if let Some(active) = stop_runtime.active.lock().unwrap().get_mut(&session) {
                        active.stop();
                    }
                }).await.ok();
                running.await;
                return Ok(None);
            }
            _ = &mut running => {}
        }
        let (text, failed) = &mut *response.lock().unwrap();
        if *failed {
            return Err("渠道对话执行失败，请在桌面查看会话记录");
        }
        Ok(text.take().filter(|text| !text.trim().is_empty()))
    }

    fn admit_channel(
        &self,
        store: &Store,
        route: Route,
        text: String,
        update: &str,
        stop: &CancellationToken,
    ) -> Result<Option<(String, super::PendingTurn)>, &'static str> {
        let model = json!({"providerId":route.provider,"model":route.model});
        let existing = route.session.starts_with("c_");
        let configured = if existing {
            // A desktop user can still open the same history. The normal runtime
            // admission lock and idle-only mode arbitrate competing turns.
            if self.active.lock().unwrap().contains_key(&route.session) {
                return Ok(None);
            }
            match session::configure(
                &self.data_home,
                self.app_db.as_deref(),
                json!({
                    "sessionId":route.session,"model":model
                }),
            ) {
                Ok(_) => true,
                Err(session::SessionError::Invalid("session is archived, missing or closing")) => {
                    false
                }
                Err(_) => return Err("渠道会话模型不可用"),
            }
        } else {
            false
        };
        let session = if configured {
            route.session.clone()
        } else {
            let created = session::start_channel(
                &self.data_home,
                json!({
                    "model":model,"title":route.title,"approvalPolicy":"never",
                }),
            )
            .map_err(|_| "无法创建渠道会话")?;
            created["sessionId"]
                .as_str()
                .ok_or("无法创建渠道会话")?
                .to_owned()
        };
        if stop.is_cancelled()
            || !store
                .attach_session(&route, &session)
                .map_err(|_| "无法保存渠道会话关联")?
        {
            return Ok(None);
        }
        let mut dispatch = self.start_turn(
            &Value::Null,
            json!({
                "sessionId":session,"text":text,"idleOnly":true,
                "requestId":format!("{}-{}-{update}",route.channel,route.connection)
            }),
            &session,
        );
        if let Some(turn) = dispatch.pending.take() {
            Ok(Some((session, turn)))
        } else if dispatch
            .response
            .as_ref()
            .is_some_and(|response| response["error"].is_object())
        {
            Err("渠道会话忙碌或模型不可用")
        } else {
            // Retried update, already admitted by the request ledger.
            Ok(None)
        }
    }
}
