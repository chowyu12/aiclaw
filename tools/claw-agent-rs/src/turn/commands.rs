use super::*;

impl ToolContext<'_> {
    async fn review_command(
        &self,
        input: &command_tool::Input,
        cwd: &Path,
        evidence: &mut CodeEvidence,
        stop: &mut oneshot::Receiver<()>,
        emit: &(dyn Fn(&str, Value) + Sync),
    ) -> Result<bool, ToolError> {
        self.check_budget()?;
        let Some(model) = &self.command_review_model else {
            return Ok(false);
        };
        let Some(payload) = command_review::payload(
            &self.command_review_requests,
            &input.command,
            cwd,
            input.reason.as_deref(),
            input.shell_session(),
        ) else {
            return Ok(false);
        };
        let at = Utc::now().timestamp_millis();
        let started = Instant::now();
        let mut item = json!({
            "id":format!("approval_review_{}", Uuid::new_v4().simple()),
            "kind":"notice", "text":"AI 正在审查命令", "startedAt":at
        });
        emit("item/started", json!({"item":item}));
        let mut usage = TokenUsage::default();
        let review = tokio::select! {
            biased;
            _ = &mut *stop => None,
            result = tokio::time::timeout(Duration::from_secs(8),
                model.review_completion(command_review::INSTRUCTIONS, &payload, &mut usage)
            ) => Some(result),
        };
        let (decision, status, failed) = match review {
            Some(Ok(Ok(text))) => match command_review::parse(&text) {
                Some(true) => (Ok(true), "AI 审查通过", false),
                Some(false) => (Ok(false), "AI 审查需要人工确认", false),
                None => (Ok(false), "AI 审查结果无效，转为人工确认", true),
            },
            Some(Ok(Err(_))) => (Ok(false), "AI 审查失败，转为人工确认", true),
            Some(Err(_)) => (Ok(false), "AI 审查超时，转为人工确认", true),
            None => (Err(ToolError::Canceled), "AI 审查已取消", true),
        };
        let duration_ms = started.elapsed().as_millis() as i64;
        item["text"] = json!(status);
        item["durationMs"] = json!(duration_ms);
        emit("item/completed", json!({"item":item}));
        self.budget.charge(usage, !failed);
        evidence.extra_tokens.add(usage.tokens());
        evidence.accounting.push(usage::Event {
            at,
            operation: usage::Operation::Model {
                name: model.model_name().into(),
                tokens: usage.tokens(),
            },
            detail: "approval-review".into(),
            failed,
            duration_ms,
        });
        if self.goal_clock.active() {
            let state = self
                .goal_clock
                .account(
                    self.data_home,
                    self.session_id,
                    usage.budget_tokens(),
                    true,
                    true,
                )
                .map_err(|error| ToolError::Failed(error.message))?;
            if let Some(goal) = state {
                (self.notify)(json!({
                    "jsonrpc":"2.0","method":"session/workUpdated","params":{"sessionId":self.session_id,"goal":goal}
                }));
                if decision.is_ok()
                    && let Some(reason) = goal.limit_message()
                {
                    return Err(ToolError::Failed(reason.into()));
                }
            }
        }
        self.check_budget()?;
        decision
    }

    pub(super) async fn run_command(
        &self,
        arguments: &str,
        evidence: &mut CodeEvidence,
        stop: &mut oneshot::Receiver<()>,
        emit: &(dyn Fn(&str, Value) + Sync),
    ) -> Result<command_tool::Output, ToolError> {
        if !self.tools.supports_commands() {
            return Err(ToolError::Failed("当前会话不支持桌面命令".into()));
        }
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed("无人值守模式不执行桌面命令".into()));
        }
        let input = command_tool::Input::parse(arguments).map_err(ToolError::Failed)?;
        let mut lease = match input.shell_session() {
            Some(id) if id != "new" => {
                if input
                    .cwd
                    .as_deref()
                    .is_some_and(|cwd| !cwd.trim().is_empty())
                {
                    return Err(ToolError::Failed(
                        "复用常驻 Shell 时，请用 cd 更改目录".into(),
                    ));
                }
                Some(
                    self.command_runtime
                        .shells
                        .get(self.session_id, id)
                        .map_err(ToolError::Failed)?,
                )
            }
            _ => None,
        };
        let requested = if let Some(shell) = &lease {
            Some(
                shell
                    .cwd()
                    .to_str()
                    .ok_or_else(|| ToolError::Failed("工作目录不是 UTF-8".into()))?,
            )
        } else {
            input.cwd.as_deref()
        };
        let cwd = self
            .tools
            .command_directory(requested)
            .map_err(ToolError::Failed)?;
        let risk = command_review::manual_reason(&input.command);
        let auto_allowed = policy == Policy::Auto
            && risk.is_none()
            && self
                .review_command(&input, &cwd, evidence, stop, emit)
                .await?
            && self
                .approval
                .with_policy(self.policy, |current| current == Policy::Auto);
        let needs_confirmation = !auto_allowed && policy != Policy::Bypass;
        let reason = match (input.reason.as_deref(), risk) {
            (Some(reason), Some(risk)) => Some(Cow::Owned(format!("{reason}（{risk}）"))),
            (reason, risk) => reason.or(risk).map(Cow::Borrowed),
        };
        let sandbox_enabled = self
            .command_runtime
            .with_command_sandbox(self.command_sandbox, |enabled| enabled);
        let sandboxed = lease.as_ref().map_or_else(
            || sandbox_enabled && (input.shell_session().is_some() || !needs_confirmation),
            shell_sessions::Lease::sandboxed,
        );
        if needs_confirmation
            && !self
                .approval
                .confirm_command(
                    &input.command,
                    &cwd,
                    reason.as_deref(),
                    sandboxed,
                    stop,
                    &*self.notify,
                )
                .await
                .map_err(|()| ToolError::Canceled)?
        {
            return Err(ToolError::Declined);
        }
        let current = self
            .tools
            .command_directory(requested)
            .map_err(ToolError::Failed)?;
        if current != cwd {
            return Err(ToolError::Failed("命令工作目录已变更，请重新确认".into()));
        }
        let redact = command_tool::Redactor::new(self.command_credential.as_deref())
            .map_err(ToolError::Failed)?;
        let child = self
            .command_runtime
            .with_command_sandbox(self.command_sandbox, |enabled| {
                if enabled != sandbox_enabled
                    || lease
                        .as_ref()
                        .is_some_and(|shell| shell.sandboxed() != enabled)
                {
                    return Err(ToolError::Failed("沙箱设置已变更，请重新发起命令".into()));
                }
                let sandbox = (sandboxed && lease.is_none())
                    .then(|| {
                        command_sandbox::Sandbox::new(
                            self.tools
                                .workspace()
                                .ok()
                                .map(|_| Path::new(self.tools.workspace_path())),
                            self.tools.command_protections(),
                            &self.approval.write_grants(),
                        )
                    })
                    .transpose()
                    .map_err(ToolError::Failed)?;
                self.approval.with_policy(self.policy, |current| {
                    if self.approval.stopped()
                        || !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty))
                    {
                        return Err(ToolError::Canceled);
                    }
                    if current == Policy::Never || !needs_confirmation && current != policy {
                        return Err(ToolError::Failed("审批策略已更新，请重新发起命令".into()));
                    }
                    match input.shell_session() {
                        Some("new") => {
                            lease = Some(
                                self.command_runtime
                                    .shells
                                    .open(self.session_id, &cwd, sandbox.as_ref())
                                    .map_err(ToolError::Failed)?,
                            );
                            Ok(None)
                        }
                        Some(_) => Ok(None),
                        None => input
                            .spawn(&cwd, sandbox.as_ref())
                            .map(Some)
                            .map_err(ToolError::Failed),
                    }
                })
            })?;
        let mut output = if let Some(child) = child {
            input
                .collect(child, stop, &redact)
                .await
                .map_err(|error| error.map_or(ToolError::Canceled, ToolError::Failed))?
        } else {
            lease
                .expect("persistent command has a lease")
                .run(&input, stop, &redact)
                .await
                .map_err(|error| match error {
                    shell_sessions::RunError::Stopped => ToolError::Canceled,
                    shell_sessions::RunError::Failed(error) => ToolError::Failed(error),
                })?
        };
        output.text = self.mcp.redact_command_output(output.text);
        Ok(output)
    }
}
