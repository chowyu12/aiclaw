use super::*;

impl CheckpointReminder {
    pub(super) fn due(&mut self, usage: u64, window: u64) -> bool {
        if usage < window.saturating_mul(6) / 10 {
            self.0 = false;
        }
        if !self.0 && usage >= window.saturating_mul(3) / 4 {
            self.0 = true;
            return true;
        }
        false
    }
}

impl Checkpoint {
    pub(super) fn due(&self, estimated: u64, added: u64) -> bool {
        self.window > 0
            && estimated.max(self.previous_input.saturating_add(added))
                >= self.window.saturating_mul(9) / 10
    }

    pub(super) fn project_context(
        &self,
        model: &ChatModel,
        tools: &ToolContext<'_>,
        user: &Value,
    ) -> Result<Value, String> {
        let home = tools.data_home;
        let session = tools.session_id;
        let db = crate::session_store::open_read(home)
            .map_err(|e| e.to_string())?
            .ok_or("会话不存在")?;
        let (_, history, _) = context::snapshot(&db, session).map_err(|e| e.message)?;
        let goal = tools
            .goal_clock
            .read(home, session)
            .map_err(|e| e.message)?;
        self.project_history(model, goal, user, &history)
    }

    pub(super) fn project_history(
        &self,
        model: &ChatModel,
        goal: Option<goal::Goal>,
        user: &Value,
        history: &[Value],
    ) -> Result<Value, String> {
        let id = user["ID"].as_str().ok_or("当前消息缺少 ID")?;
        let current = history
            .iter()
            .find(|item| item["ID"] == id)
            .ok_or("当前消息不在工作上下文中")?;
        let mut text = self.current.clone();
        for field in ["visionDescription", "audioTranscript"] {
            if let Some(extra) = current[field].as_str() {
                text.push_str("\n\n");
                text.push_str(extra);
            }
        }
        if let Some(goal) = goal {
            text.push_str("\n\n");
            text.push_str(&goal.prompt());
        }
        let images = current["Images"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let messages = wire_messages(
            history,
            &self.instructions,
            &text,
            &images,
            self.direct_images,
            &self.effective_model,
            Some(id),
        )
        .map_err(|e| e.message)?;
        model.compacted_body(messages)
    }

    pub(super) async fn compact(
        &mut self,
        model: &mut ChatModel,
        turn: &str,
        user: &Value,
        tools: &ToolContext<'_>,
        stop: &mut oneshot::Receiver<()>,
        turn_tokens: &mut Tokens,
    ) -> Result<Option<Value>, String> {
        let home = tools.data_home;
        let session = tools.session_id;
        let history = {
            let db = crate::session_store::open_read(home)
                .map_err(|error| error.to_string())?
                .ok_or("会话库不存在")?;
            context::snapshot(&db, session)
                .map_err(|error| error.message)?
                .1
        };
        let current_id = user["ID"].as_str().ok_or("消息 ID 缺失")?;
        let current = history
            .iter()
            .find(|message| message["ID"] == current_id)
            .ok_or("无法读取当前消息")?;
        if !history.iter().any(|message| {
            message["ID"] != current_id
                && matches!(
                    message["Role"].as_str(),
                    Some("user" | "assistant" | "tool")
                )
        }) {
            return Ok(None);
        }
        // Tool schema upgrades and runtime hints do not change summary input.
        let key = limits::fingerprint(model.summary_input());
        if self.rejected == Some(key) {
            return Ok(None);
        }
        let before = model.estimate();
        let charge_goal = tools.goal_clock.active();
        let maximum = if self.window == 0 {
            4096
        } else {
            (self.window / 8).clamp(128, 4096)
        };
        let mut excerpt = None;
        let mut retries = 0;
        let summary = loop {
            let at = Utc::now().timestamp_millis();
            let started = Instant::now();
            let mut tokens = TokenUsage::default();
            if let Some(reason) = tools.budget.stopped() {
                return Err(reason.into());
            }
            let summary = tokio::select! {
                biased;
                _ = &mut *stop => Err("已中断".into()),
                result = model.summarize(&mut tokens, maximum, excerpt.as_deref()) => result,
            };
            let (accounting, exhausted) = tools.budget.settle(
                tokens,
                model.model_name(),
                "compact",
                at,
                started.elapsed().as_millis() as i64,
                summary.is_err(),
            );
            turn_tokens.add(tokens.tokens());
            finish_accounted(home, session, turn, &[], None, &[accounting])
                .map_err(|error| error.to_string())?;
            if charge_goal {
                let goal = tools
                    .goal_clock
                    .account(home, session, tokens.budget_tokens(), summary.is_ok(), true)
                    .map_err(|error| error.message)?;
                if let Some(reason) = goal.as_ref().and_then(goal::Goal::limit_message) {
                    return Err(reason.into());
                }
            }
            if let Some(reason) = exhausted {
                return Err(reason.into());
            }
            match summary {
                Err(error) if error.is_context() && excerpt.is_none() => {
                    let budget = if self.window > 0 {
                        (self.window / 3).clamp(256, 30_000)
                    } else {
                        4000
                    };
                    excerpt = Some(context::history_excerpt(&history, budget));
                }
                Err(error) if retries < MAX_MODEL_RETRIES && error.retry_after().is_some() => {
                    retries += 1;
                    let delay = retry_delay(&error, retries).expect("transient model failure");
                    let item = retry_notice(delay, retries);
                    (tools.notify)(json!({"jsonrpc":"2.0","method":"item/completed","params":{
                        "sessionId":session,"turnId":turn,"item":item
                    }}));
                    if !wait_to_retry(stop, delay).await {
                        return Err("已中断".into());
                    }
                }
                result => break result?,
            }
        };
        if tools.approval.stopped() {
            return Err("已中断".into());
        }
        let mut prior = context::previous_messages(&history, current_id, self.window, &summary);
        let mut current_text = self.current.clone();
        for key in ["visionDescription", "audioTranscript"] {
            if let Some(text) = current[key].as_str() {
                current_text.push_str("\n\n");
                current_text.push_str(text);
            }
        }
        if let Some(goal) = tools
            .goal_clock
            .read(home, session)
            .map_err(|error| error.message)?
        {
            current_text.push_str("\n\n");
            current_text.push_str(&goal.prompt());
        }
        let images = current["Images"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let project = |prior: &[Value]| {
            let wire = wire_messages(
                prior,
                &self.instructions,
                &current_text,
                &images,
                self.direct_images,
                &self.effective_model,
                None,
            )
            .map_err(|error| error.message)?;
            model.compacted_body(wire)
        };
        let mut body = project(&prior)?;
        let mut after = context::estimate_value(&body);
        // Keep the reference-only handoff if escaping or framing exceeds the budget.
        let target = before.min(context::auto::local_window(self.window).saturating_mul(8) / 10);
        if after < target
            && let Some(note) = prior.last_mut()
            && context::progress::restore_pins(home, session, note, (target - after).min(4096))
        {
            let expanded = project(&prior)?;
            let cost = context::estimate_value(&expanded);
            if cost < target {
                body = expanded;
                after = cost;
            } else if let Some(note) = prior.last_mut() {
                context::progress::strip_evidence(note);
            }
        }
        if after >= before {
            self.rejected = Some(key);
            return Ok(None);
        }
        prior.push(current.clone());
        context::save_compaction(home, session, &prior, before, after)
            .map_err(|error| error.message)?;
        self.rejected = None;
        model.install_measured_checkpoint(body, after);
        self.previous_input = 0;
        Ok(Some(
            json!({"id":format!("notice_{}", Uuid::new_v4().simple()),"kind":"notice",
            "text":"上下文已压缩，保留近期用户消息与进度摘要。","at":Utc::now().timestamp_millis()}),
        ))
    }
}

// One per turn. Project local archives before considering a paid summary.
// Provider usage covers the last sample only, so add growth since that sample.
pub(super) struct Pressure {
    pub(super) compactions: limits::Compaction,
    pub(super) reminder: CheckpointReminder,
    pub(super) local_window: u64,
    pub(super) sampled_estimate: u64,
    checkpoints_enabled: bool,
}

impl Pressure {
    pub(super) fn new(model: &ChatModel, window: u64) -> Self {
        Self {
            compactions: Default::default(),
            reminder: Default::default(),
            local_window: context::auto::local_window(window),
            sampled_estimate: model
                .estimate()
                .saturating_sub(model.latest_input_estimate()),
            checkpoints_enabled: false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare(
        &mut self,
        checkpoint: &mut Checkpoint,
        model: &mut ChatModel,
        tools: &ToolContext<'_>,
        user: &Value,
        agent_mail: &[String],
        round_number: u64,
        pending: u64,
    ) -> bool {
        let mut estimated = model.estimate();
        // Avoid carrying the expanded schema on short, single-step requests.
        self.checkpoints_enabled |= round_number >= 3
            || tools.goal_clock.active()
            || estimated.max(checkpoint.previous_input)
                >= 8192.min(self.local_window.saturating_mul(3) / 4);
        if self.checkpoints_enabled && model.enable_checkpoints() {
            estimated = model.estimate();
        }
        let load = estimated.max(
            checkpoint
                .previous_input
                .saturating_add(estimated.saturating_sub(self.sampled_estimate)),
        );
        // Best effort. Failure to retain or encode leaves the original request intact.
        if model.tools_enabled()
            && let Ok(Some(body)) = context::auto::project(
                tools.data_home,
                tools.session_id,
                load,
                checkpoint.window,
                |db, history| {
                    let goal = goal::read_from(db, tools.session_id).map_err(|e| e.message)?;
                    checkpoint.project_history(model, goal, user, history)
                },
            )
        {
            model.install_checkpoint(body);
            for text in agent_mail {
                model.append_agent_mail(text);
            }
            let reduced = model.estimate();
            checkpoint.previous_input = load.saturating_sub(estimated.saturating_sub(reduced));
            self.sampled_estimate = reduced;
            estimated = reduced;
        }
        let estimated = estimated.saturating_add(pending);
        self.compactions.ready(model.estimate())
            && checkpoint.due(estimated, estimated.saturating_sub(self.sampled_estimate))
    }
}
