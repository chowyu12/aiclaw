use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::{
    app_server::handle_frame,
    turn::{self, Admission, Turn},
};

type Notify = Arc<dyn Fn(Value) + Send + Sync>;

#[derive(Clone)]
pub struct Runtime {
    data_home: PathBuf,
    app_db: Option<PathBuf>,
    active: Arc<Mutex<HashMap<String, ActiveTurn>>>,
    admission: Arc<Mutex<()>>,
}

struct ActiveTurn {
    turn_id: String,
    cancel: Option<oneshot::Sender<()>>,
}

pub struct PendingTurn {
    turn: Option<Box<Turn>>,
    stop: Option<oneshot::Receiver<()>>,
    runtime: Runtime,
    session_id: String,
}

pub struct Dispatch {
    pub response: Option<Value>,
    pub shutdown: bool,
    pub pending: Option<PendingTurn>,
}

impl Runtime {
    pub fn new(data_home: PathBuf, app_db: Option<PathBuf>) -> Self {
        Self {
            data_home,
            app_db,
            active: Arc::new(Mutex::new(HashMap::new())),
            admission: Arc::new(Mutex::new(())),
        }
    }

    pub fn interrupt_all(&self) {
        for turn in self.active.lock().unwrap().values_mut() {
            if let Some(cancel) = turn.cancel.take() {
                let _ = cancel.send(());
            }
        }
    }

    /// Catalog HTTP requests run separately from turn admission and interruption.
    pub fn model_catalog_request(
        &self,
        line: &[u8],
    ) -> Option<impl Future<Output = Value> + Send + 'static> {
        let frame = serde_json::from_slice::<Value>(line).ok()?;
        if frame["method"] != "provider/models" {
            return None;
        }
        let id = frame
            .get("id")
            .filter(|id| id.is_i64() || id.is_string())?
            .clone();
        let provider_id = frame["params"]["id"].as_i64().filter(|id| *id > 0);
        let app_db = self.app_db.clone();
        Some(async move {
            let Some(provider) = provider_id else {
                return failure(&id, -32602, "无效的模型服务 ID");
            };
            match crate::providers::fetch(app_db, provider).await {
                Ok(result) => reply(&id, result),
                Err(message) => failure(&id, -32603, &message),
            }
        })
    }

    pub fn dispatch(&self, line: &[u8]) -> Dispatch {
        if let Ok(frame) = serde_json::from_slice::<Value>(line)
            && let Some(method) = frame["method"].as_str()
            && let Some(id) = frame.get("id").filter(|id| id.is_i64() || id.is_string())
        {
            let params = &frame["params"];
            let session = params["sessionId"].as_str().unwrap_or("");
            match method {
                "turn/start" => return self.start_turn(id, params.clone(), session),
                "turn/interrupt" => {
                    let scope = params["turnId"].as_str().unwrap_or("");
                    let interrupted = self
                        .active
                        .lock()
                        .unwrap()
                        .get_mut(session)
                        .filter(|turn| scope.is_empty() || scope == turn.turn_id)
                        .and_then(|turn| turn.cancel.take())
                        .is_some_and(|cancel| cancel.send(()).is_ok());
                    return answer(reply(id, json!({"interrupted":interrupted})));
                }
                "session/archive" => {
                    let _admission = self.admission.lock().unwrap();
                    if !self.active.lock().unwrap().is_empty() {
                        return answer(failure(id, -32602, "请先等待活动轮次结束"));
                    }
                    // Serialize archive with admission across all transports.
                    return self.dispatch_base(line);
                }
                "session/resume" => {
                    let turn_id = self
                        .active
                        .lock()
                        .unwrap()
                        .get(session)
                        .map(|turn| turn.turn_id.clone());
                    if let Some(turn_id) = turn_id {
                        if !params["refresh"]["recoveryModel"].is_null() {
                            return answer(failure(
                                id,
                                -32602,
                                "session is already active; configure its model instead",
                            ));
                        }
                        let request =
                            json!({"id":id,"method":method,"params":{"sessionId":session}});
                        let mut response = self.dispatch_base(request.to_string().as_bytes());
                        if let Some(frame) = response
                            .response
                            .as_mut()
                            .filter(|frame| frame["result"].is_object())
                        {
                            frame["result"]["turnId"] = json!(turn_id);
                        }
                        return response;
                    }
                }
                _ => {}
            }
        }
        self.dispatch_base(line)
    }

    fn dispatch_base(&self, line: &[u8]) -> Dispatch {
        let (response, shutdown) = handle_frame(line, &self.data_home, self.app_db.as_deref());
        Dispatch {
            response,
            shutdown,
            pending: None,
        }
    }

    fn start_turn(&self, id: &Value, params: Value, session: &str) -> Dispatch {
        let _admission = self.admission.lock().unwrap();
        let busy = self.active.lock().unwrap().contains_key(session);
        match turn::admit(&self.data_home, self.app_db.as_deref(), params, busy) {
            Ok(Admission::Replay { turn_id, queued }) => {
                let mut result = json!({"turnId":turn_id});
                if queued {
                    result["queued"] = json!(true);
                }
                answer(reply(id, result))
            }
            Ok(Admission::Start(turn)) => {
                let (cancel, stop) = oneshot::channel();
                let session_id = turn.session_id.clone();
                let response = reply(id, json!({"turnId":turn.turn_id}));
                self.active.lock().unwrap().insert(
                    session_id.clone(),
                    ActiveTurn {
                        turn_id: turn.turn_id.clone(),
                        cancel: Some(cancel),
                    },
                );
                Dispatch {
                    response: Some(response),
                    shutdown: false,
                    pending: Some(PendingTurn {
                        turn: Some(turn),
                        stop: Some(stop),
                        runtime: self.clone(),
                        session_id,
                    }),
                }
            }
            Err(error) => answer(failure(id, error.code, &error.message)),
        }
    }
}

impl PendingTurn {
    /// The host can send its RPC acknowledgement before starting the event stream.
    pub async fn run(mut self, notify: Notify) {
        let turn = self.turn.take().expect("unstarted turn");
        let stop = self.stop.take().expect("unstarted turn cancellation");
        let runtime = self.runtime.clone();
        let session = self.session_id.clone();
        turn.run(
            stop,
            Arc::new(move |event| {
                if event["method"] == "turn/completed" {
                    let mut active = runtime.active.lock().unwrap();
                    notify(event);
                    active.remove(&session);
                } else {
                    notify(event);
                }
            }),
        )
        .await;
    }
}

impl Drop for PendingTurn {
    fn drop(&mut self) {
        if let Some(turn) = self.turn.take() {
            // Transport disappeared between durable admission and acknowledgement.
            // Retain the user's text and expose the unfinished submission for recovery.
            turn.abandon();
            self.runtime.active.lock().unwrap().remove(&self.session_id);
        }
    }
}

fn answer(response: Value) -> Dispatch {
    Dispatch {
        response: Some(response),
        shutdown: false,
        pending: None,
    }
}

fn reply(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn failure(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
