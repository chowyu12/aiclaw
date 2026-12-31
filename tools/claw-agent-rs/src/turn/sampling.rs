use super::*;

pub(super) struct SamplingAttempt {
    pub(super) id: String,
    pub(super) at: i64,
    pub(super) started: Instant,
    pub(super) duration_ms: i64,
    pub(super) usage: TokenUsage,
    pub(super) output: String,
    pub(super) reasoning_summary: String,
    pub(super) item: Value,
    pub(super) oversized: bool,
    pub(super) receipt: Option<usage::Event>,
    pub(super) charged: bool,
    pub(super) closed: bool,
}

impl SamplingAttempt {
    pub(super) fn start(
        model: &str,
        sequence: u64,
        round: u64,
        emit: &impl Fn(&str, Value),
    ) -> Self {
        let at = Utc::now().timestamp_millis();
        let item = json!({"id":format!("llm_{}", Uuid::new_v4().simple()),"kind":"llm","model":model,
            "summary":model,"seq":sequence,"round":round,"startedAt":at});
        emit("item/started", json!({"item":item}));
        Self {
            id: format!("msg_{}", Uuid::new_v4().simple()),
            at,
            started: Instant::now(),
            duration_ms: 0,
            usage: TokenUsage::default(),
            output: String::new(),
            reasoning_summary: String::new(),
            item,
            oversized: false,
            receipt: None,
            charged: false,
            closed: false,
        }
    }

    pub(super) fn complete(&mut self, failed: bool, emit: &impl Fn(&str, Value)) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.item["durationMs"] = json!(self.duration_ms);
        if !self.reasoning_summary.is_empty() {
            self.item["text"] = json!(self.reasoning_summary);
            self.item["reasoningSummary"] = json!(true);
        }
        if self.usage.reported() {
            self.item["usage"] = json!(self.usage.tokens());
        }
        if failed {
            self.item["toolFailed"] = json!(true);
        }
        emit("item/completed", json!({"item":self.item}));
        if !self.output.is_empty() {
            emit(
                "item/completed",
                json!({"item":{"id":self.id,"kind":"agentMessage","text":self.output,"at":self.at}}),
            );
        }
    }

    pub(super) async fn stream(
        &mut self,
        model: &ChatModel,
        status: Option<&Value>,
        stop: &mut oneshot::Receiver<()>,
        reply_bytes: &mut usize,
        emit: &impl Fn(&str, Value),
    ) -> Result<crate::chat_model::Round, ModelError> {
        tokio::select! {
            biased;
            _ = &mut *stop => Err("已中断".into()),
            result = model.stream_with_runtime(status, &mut self.usage, |event| {
                let delta = match event {
                    StreamDelta::Text(text) => text,
                    StreamDelta::ReasoningSummary(text) => {
                        let remaining = MAX_REASONING_SUMMARY_BYTES - self.reasoning_summary.len();
                        let text = &text[..text.floor_char_boundary(remaining)];
                        if !text.is_empty() {
                            self.reasoning_summary.push_str(text);
                            emit("item/delta", json!({"itemId":self.item["id"],"delta":text}));
                        }
                        return;
                    }
                };
                if *reply_bytes + delta.len() > MAX_REPLY_BYTES { self.oversized = true; }
                if self.oversized { return; }
                if self.output.is_empty() {
                    emit("item/started", json!({"item":{"id":self.id,"kind":"agentMessage","at":self.at}}));
                }
                *reply_bytes += delta.len();
                self.output.push_str(delta);
                emit("item/delta", json!({"itemId":self.id,"delta":delta}));
            }) => result
        }
    }

    pub(super) fn settle(&mut self, budget: &Ledger, model: &str, failed: bool) {
        self.duration_ms = self.started.elapsed().as_millis() as i64;
        self.receipt = Some(
            budget
                .settle(self.usage, model, "", self.at, self.duration_ms, failed)
                .0,
        );
    }
}

pub(super) fn retry_delay(error: &ModelError, attempt: u32) -> Option<Duration> {
    let requested = error.retry_after()?;
    let base_ms = 1000u64 << (attempt - 1);
    let random = u64::from(Uuid::new_v4().as_bytes()[0]);
    let jitter = random * (base_ms / 4) / 256;
    Some(requested.max(Duration::from_millis(base_ms - base_ms / 8 + jitter)))
}

pub(super) fn retry_notice(delay: Duration, attempt: u32) -> Value {
    let seconds = delay.as_millis().div_ceil(1000);
    json!({"id":format!("notice_{}", Uuid::new_v4().simple()),"kind":"notice",
        "text":format!("模型请求暂时失败，将在 {seconds} 秒后重试（{attempt}/{MAX_MODEL_RETRIES}）。"),
        "at":Utc::now().timestamp_millis()})
}

pub(super) async fn wait_to_retry(stop: &mut oneshot::Receiver<()>, delay: Duration) -> bool {
    tokio::select! {
        biased;
        _ = stop => false,
        _ = tokio::time::sleep(delay) => true,
    }
}
