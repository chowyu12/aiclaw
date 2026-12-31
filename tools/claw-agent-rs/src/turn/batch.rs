//! One ordered set of calls from a single model sample. The caller commits
//! these results together with the assistant message before continuing.
use super::*;

#[derive(Default)]
pub(super) struct SampleLog {
    pub(super) records: Vec<Value>,
    pub(super) accounting: Vec<usage::Event>,
    pub(super) tokens: Tokens,
}

impl SampleLog {
    // Persist the assistant, all tool replies and receipts in one transaction.
    pub(super) fn commit(
        self,
        tools: &ToolContext<'_>,
        turn: &str,
        state: Option<&str>,
    ) -> Result<(), String> {
        finish_accounted(
            tools.data_home,
            tools.session_id,
            turn,
            &self.records,
            state,
            &self.accounting,
        )
        .map_err(|error| format!("保存会话失败：{error}"))
    }
}

pub(super) struct Batch {
    pub(super) outputs: Vec<String>,
    pub(super) previews: Vec<String>,
    pub(super) activated: Vec<String>,
    pub(super) tools_changed: bool,
    pub(super) context_changed: bool,
    interrupted: bool,
    pub(super) pause: Option<&'static str>,
}

impl Batch {
    // Interrupted operations may already have dispatched. Deliberate pauses
    // are safe to resume after the complete set of results is committed.
    pub(super) fn state(&self) -> Option<&'static str> {
        self.pause.map(|_| {
            if self.interrupted {
                "uncertain"
            } else {
                "completed"
            }
        })
    }
}

impl ToolContext<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_batch(
        &mut self,
        log: &mut SampleLog,
        calls: &[ToolCall],
        model: &mut ChatModel,
        stop: &mut oneshot::Receiver<()>,
        sequence: &mut u64,
        emit: &(dyn Fn(&str, Value) + Sync),
        refresh: &(impl Fn(&mut Self, &mut ChatModel) + Sync),
        progress: &mut limits::Progress,
    ) -> Batch {
        log.records.reserve(calls.len());
        let mut outputs = Vec::with_capacity(calls.len());
        let mut fingerprints = Vec::with_capacity(calls.len());
        let mut previews = Vec::new();
        let mut interrupted = false;
        let mut context_changed = false;
        let mut activated = Vec::new();
        let mut all_failed = true;
        self.mcp.begin_sample();
        for call in calls {
            // Preserve a matching tool result for skipped calls in a multi-call batch.
            let mut skipped = self.budget.stopped().is_some();
            if !skipped
                && !interrupted
                && self.mcp.has_pending()
                && (call.name != "exec" || self.code.is_some())
            {
                let fallback = call.name == "tool_search"
                    && serde_json::from_str::<Value>(&call.arguments)
                        .ok()
                        .is_some_and(|input| {
                            let query = input["query"].as_str().unwrap_or("").trim();
                            !query.is_empty()
                                && query.len() <= 512
                                && !self
                                    .code
                                    .as_ref()
                                    .is_some_and(|c| c.catalog.has_match(query))
                                && !self.discovery.as_ref().is_some_and(|d| d.has_match(query))
                        });
                let changed = tokio::select! {
                    biased;
                    _ = &mut *stop => { interrupted = true; false }
                    changed = self.mcp.resolve(&call.name, &call.arguments, fallback) => changed,
                };
                if changed {
                    refresh(self, model);
                }
            }
            let mut tool = run_tool(
                call,
                self,
                stop,
                if skipped {
                    &mut skipped
                } else {
                    &mut interrupted
                },
                sequence,
                emit,
                false,
            )
            .await;
            tool.collect(&mut log.accounting, &mut log.tokens, &mut previews);
            activated.extend(tool.activate);
            context_changed |= tool.context_changed;
            all_failed &= tool.failed;
            log.records.push(tool.record);
            fingerprints.push(tool.fingerprint);
            outputs.push(tool.output);
        }
        let tools_changed = !activated.is_empty()
            && self
                .discovery
                .as_mut()
                .is_some_and(|index| index.activate(activated.clone()));
        let pause = if interrupted {
            Some("已中断")
        } else if let Some(reason) = self.budget.stopped() {
            Some(reason)
        } else if !tools_changed {
            progress.observe(calls, &fingerprints, all_failed)
        } else {
            *progress = limits::Progress::default();
            None
        };
        Batch {
            outputs,
            previews,
            activated,
            tools_changed,
            context_changed,
            interrupted,
            pause,
        }
    }
}
