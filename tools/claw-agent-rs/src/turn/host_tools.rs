use super::*;

async fn wait_mail<T>(
    task: impl std::future::Future<Output = Result<T, String>>,
    stop: &mut oneshot::Receiver<()>,
) -> Result<T, ToolError> {
    tokio::select! {
        biased;
        _ = stop => Err(ToolError::Canceled),
        result = tokio::time::timeout(mail::TIMEOUT, task) => result
            .map_err(|_| ToolError::Failed("邮件服务器连接超时".into()))?
            .map_err(ToolError::Failed),
    }
}

impl ToolContext<'_> {
    pub(super) async fn run_computer(
        &self,
        host: &computer::Desktop,
        action: Result<computer::Action, String>,
        evidence: &mut CodeEvidence,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let action = action.map_err(ToolError::Failed)?;
        if matches!(
            action,
            computer::Action::FreefallTask { .. } | computer::Action::FreefallAct(_)
        ) {
            self.desktop_pending.check()?;
        }
        if self
            .approval
            .with_policy(self.policy, |policy| policy == Policy::Never)
        {
            return Err(ToolError::Declined);
        }
        if !host.enabled() {
            return Err(ToolError::Failed("电脑操作插件已停用".into()));
        }
        let activity = self
            .approval
            .begin_computer_action(action.activity(), &*self.notify);
        if matches!(action, computer::Action::Input(..)) && !host.supports_window_input() {
            return Err(ToolError::Failed(
                "当前系统暂不支持窗口鼠标和键盘输入".into(),
            ));
        }
        if matches!(action, computer::Action::Element(_, ref operation) if operation.is_background())
            && !host.supports_background_input()
        {
            return Err(ToolError::Failed("当前系统不支持向后台窗口发送输入".into()));
        }
        let title = if action.execution_phase() == computer::ActivityPhase::Controlling {
            "操作电脑窗口"
        } else {
            "读取电脑状态"
        };
        if !self
            .approval
            .confirm_tool(title, &action.detail(), stop, &*self.notify)
            .await
            .map_err(|()| ToolError::Canceled)?
            || self
                .approval
                .with_policy(self.policy, |policy| policy == Policy::Never)
        {
            return Err(ToolError::Declined);
        }
        if self.approval.stopped() {
            return Err(ToolError::Canceled);
        }
        activity.executing(action.execution_phase());
        if let computer::Action::FreefallTask { app, goal } = action {
            return self
                .run_desktop_task(host, &app, &goal, evidence, stop)
                .await;
        }
        if matches!(action, computer::Action::FreefallObserve(_)) {
            use base64::{Engine, engine::general_purpose::STANDARD};
            let fallback = self.image_fallback()?;
            let mut state = tokio::select! {
                biased;
                _ = &mut *stop => return Err(ToolError::Canceled),
                result = host.observe(self.session_id, action) => result.map_err(ToolError::Failed)?,
            };
            if let Some(object) = state.as_object_mut() {
                object.remove("_target");
            }
            let encoded = state["jpeg"].take();
            let bytes = STANDARD
                .decode(encoded.as_str().unwrap_or_default())
                .map_err(|_| ToolError::Failed("Freefall 画面无效".into()))?;
            let image = self
                .show_capture(bytes, "Freefall 共享画面", fallback, evidence, stop)
                .await?;
            if let Some(app) = state["app"].as_str() {
                self.desktop_pending.observed(app);
            }
            return Ok(format!("{state}\n{image}"));
        }
        if let computer::Action::WindowState(target) = &action
            && target.include_screenshot
        {
            if !host.supports_capture() {
                return Err(ToolError::Failed("当前系统无法截取指定窗口".into()));
            }
            let fallback = self.image_fallback()?;
            let bytes = tokio::select! {
                biased;
                _ = &mut *stop => return Err(ToolError::Canceled),
                result = host.capture(target) => result.map_err(ToolError::Failed)?,
            };
            let frame = tokio::select! {
                biased;
                _ = &mut *stop => return Err(ToolError::Canceled),
                frame = host.window_bounds(target.pid, target.window_id) => frame,
            };
            let tree = if target.include_accessibility_tree {
                match tokio::select! {
                    biased;
                    _ = &mut *stop => return Err(ToolError::Canceled),
                    result = host.observe(self.session_id, action) => result,
                } {
                    Ok(tree) => tree.to_string(),
                    Err(error) if host.enabled() => format!("辅助功能树不可用。{error}"),
                    Err(error) => return Err(ToolError::Failed(error)),
                }
            } else {
                json!({"pid":target.pid,"window_id":target.window_id}).to_string()
            };
            if !host.enabled() {
                return Err(ToolError::Failed("电脑操作插件已停用".into()));
            }
            let image = self
                .show_capture(bytes, "桌面窗口截图", fallback, evidence, stop)
                .await?;
            let frame = frame.map(|frame| format!("\n窗口框大小：{} × {}。如果截图已缩放，请将操作坐标按窗口框大小换算为相对左上角的偏移。", frame.width, frame.height)).unwrap_or_default();
            return Ok(format!("{tree}{frame}\n{image}"));
        }
        let direct = matches!(action, computer::Action::FreefallAct(_));
        if direct {
            self.desktop_pending.begin()?;
        }
        tokio::select! {
            biased;
            _ = stop => Err(ToolError::Canceled),
            result = host.observe(self.session_id, action) => {
                let value=result.map_err(ToolError::Failed)?;
                if direct && value["dispatched"]==true && let Some(app)=value["app"].as_str() {
                    self.desktop_pending.dispatched(app);
                }
                Ok(value.to_string())
            },
        }
    }

    pub(super) async fn run_browser(
        &self,
        action: Result<browser::Action, String>,
        evidence: &mut CodeEvidence,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let action = action.map_err(ToolError::Failed)?;
        let host = self
            .tools
            .browser
            .as_ref()
            .filter(|host| host.enabled())
            .ok_or_else(|| ToolError::Failed("当前会话的浏览器已停用".into()))?;
        if let Some(detail) = action.change() {
            let policy = self.approval.with_policy(self.policy, |policy| policy);
            if policy == Policy::Never {
                return Err(ToolError::Declined);
            }
            let requires_approval =
                |policy| policy == Policy::Always || policy != Policy::Bypass && action.external();
            let confirmed = requires_approval(policy);
            if confirmed
                && !self
                    .approval
                    .confirm_tool("浏览器操作", &detail, stop, &*self.notify)
                    .await
                    .map_err(|()| ToolError::Canceled)?
            {
                return Err(ToolError::Declined);
            }
            if self.approval.with_policy(self.policy, |policy| {
                policy == Policy::Never || requires_approval(policy) && !confirmed
            }) {
                return Err(ToolError::Failed(
                    "审批策略已更新，请重新发起浏览器操作".into(),
                ));
            }
        }
        if self.approval.stopped() {
            return Err(ToolError::Canceled);
        }
        if !host.enabled() {
            return Err(ToolError::Failed("当前会话的浏览器已停用".into()));
        }
        if matches!(action, browser::Action::Screenshot) {
            let fallback = self.image_fallback()?;
            let bytes = tokio::select! {
                biased;
                _ = &mut *stop => {
                    host.close(self.session_id);
                    return Err(ToolError::Canceled);
                }
                result = host.capture(self.session_id) => result.map_err(ToolError::Failed)?,
            };
            return self
                .show_capture(bytes, "浏览器截图", fallback, evidence, stop)
                .await;
        }
        tokio::select! {
            biased;
            _ = stop => {
                host.close(self.session_id);
                Err(ToolError::Canceled)
            }
            result = host.action(self.session_id, action) => result.map_err(ToolError::Failed),
        }
    }

    pub(super) async fn mail_tool(
        &self,
        name: &str,
        arguments: &str,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<(String, Option<String>), ToolError> {
        let mailbox = self
            .tools
            .mailbox
            .as_ref()
            .ok_or_else(|| ToolError::Failed("当前会话未配置邮箱".into()))?;
        let configured = mailbox.account().map_err(ToolError::Failed)?;
        let args = mail::Query::parse(arguments).map_err(ToolError::Failed)?;
        let account = wait_mail(mailbox.resolve(configured.clone()), stop).await?;
        if mailbox.account().map_err(ToolError::Failed)? != configured {
            return Err(ToolError::Failed("邮箱配置已更新，请重试".into()));
        }
        if matches!(name, "email_list" | "email_read") {
            let read = async {
                if name == "email_list" {
                    mail::list(&account, &args).await
                } else {
                    mail::read(&account, &args).await
                }
            };
            return wait_mail(read, stop).await.map(|text| (text, None));
        }
        let policy = || self.approval.with_policy(self.policy, |policy| policy);
        if policy() == Policy::Never {
            return Err(ToolError::Failed(
                "无人值守模式无法执行邮件写入或发送".into(),
            ));
        }
        if name == "email_attachment" {
            let (file, bytes) = wait_mail(mail::download(&account, &args), stop).await?;
            let target = if args.path.trim().is_empty() {
                format!("邮件附件/{file}")
            } else {
                args.path
            };
            let workspace = self.tools.workspace().map_err(ToolError::Failed)?;
            let confirmed = !matches!(policy(), Policy::Auto | Policy::Bypass);
            if confirmed
                && !self
                    .approval
                    .confirm_write(
                        "保存邮件附件",
                        &target,
                        self.tools.workspace_path(),
                        stop,
                        &*self.notify,
                    )
                    .await
                    .map_err(|()| ToolError::Canceled)?
            {
                return Err(ToolError::Declined);
            }
            let path = self.approval.with_policy(self.policy, |policy| {
                if policy == Policy::Never
                    || (!matches!(policy, Policy::Auto | Policy::Bypass) && !confirmed)
                {
                    return Err(ToolError::Failed(
                        "审批策略已更新，请重新发起附件保存".into(),
                    ));
                }
                workspace
                    .save_binary_output(&target, &bytes, || self.approval.stopped())
                    .map_err(ToolError::Failed)
            })?;
            return Ok((
                format!("已保存邮件附件 {path}。附件内容来自外部。"),
                Some(path),
            ));
        }
        let reply = name == "email_reply";
        let prepared = wait_mail(
            mail::prepare(&account, args, self.tools.workspace().ok(), reply),
            stop,
        )
        .await?;
        let title = if reply {
            "回复邮件"
        } else {
            "发送邮件"
        };
        if !self
            .approval
            .confirm_tool(title, &prepared.detail, stop, &*self.notify)
            .await
            .map_err(|()| ToolError::Canceled)?
        {
            return Err(ToolError::Declined);
        }
        if policy() == Policy::Never || mailbox.account().map_err(ToolError::Failed)? != configured
        {
            return Err(ToolError::Failed(
                "邮箱配置或审批策略已更新，请重新发起邮件发送".into(),
            ));
        }
        let text = tokio::select! {
            biased;
            _ = stop => return Err(ToolError::Canceled),
            result = mail::send(&account, prepared) => result.map_err(ToolError::Failed)?,
        };
        Ok((text, None))
    }

    pub(super) async fn goal_tool(
        &self,
        call: &ToolCall,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<Option<goal::Goal>, ToolError> {
        if call.name == "get_goal" {
            return self
                .goal_clock
                .read(self.data_home, self.session_id)
                .map_err(|error| ToolError::Failed(error.message));
        }
        let args: Value = serde_json::from_str(&call.arguments)
            .map_err(|_| ToolError::Failed("目标格式无效".into()))?;
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed("无人值守模式无法批准目标修改".into()));
        }
        let confirmed = policy != Policy::Bypass;
        if confirmed {
            let title = if call.name == "create_goal" {
                "创建目标"
            } else {
                "更新目标"
            };
            if !self
                .approval
                .confirm_tool(title, &args.to_string(), stop, &*self.notify)
                .await
                .map_err(|()| ToolError::Canceled)?
            {
                return Err(ToolError::Declined);
            }
        }
        self.approval.with_policy(self.policy, |policy| {
            if self.approval.stopped() {
                return Err(ToolError::Canceled);
            }
            if policy == Policy::Never || (policy != Policy::Bypass && !confirmed) {
                return Err(ToolError::Failed(
                    "审批策略已更新，请重新发起目标修改".into(),
                ));
            }
            let result = if call.name == "create_goal" {
                self.goal_clock
                    .set(self.data_home, self.session_id, args, true)
            } else {
                let update = serde_json::from_value(args)
                    .map_err(|_| ToolError::Failed("目标更新格式无效".into()))?;
                self.goal_clock
                    .update(self.data_home, self.session_id, update, false, true)
            };
            result.map_err(|error| ToolError::Failed(error.message))
        })
    }

    pub(super) async fn schedule_tool(
        &self,
        call: &ToolCall,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let store = self
            .schedules
            .clone()
            .ok_or_else(|| ToolError::Failed("定时任务未启用".into()))?;
        let name = call.name.clone();
        let args = call.arguments.clone();
        let session = self.session_id.to_owned();
        let turn = self.approval.turn.clone();
        let approval = self.approval.clone();
        let modifies = matches!(name.as_str(), "schedule_create" | "schedule_delete");
        let mut input = Value::Null;
        let mut confirmed = false;
        if modifies {
            let args: Value = serde_json::from_str(&args)
                .map_err(|_| ToolError::Failed("定时任务参数无效".into()))?;
            let (title, detail) = if name == "schedule_create" {
                input = schedule::model_input(&args, &session, self.tools.workspace_path())
                    .map_err(ToolError::Failed)?;
                ("新建定时任务", input.to_string())
            } else {
                let id = args["id"]
                    .as_str()
                    .filter(|id| !id.trim().is_empty())
                    .ok_or_else(|| ToolError::Failed("缺少定时任务 ID".into()))?;
                input = json!(id);
                ("删除定时任务", id.to_owned())
            };
            let policy = approval.with_policy(self.policy, |policy| policy);
            if policy == Policy::Never {
                return Err(ToolError::Failed("无人值守模式无法批准定时任务修改".into()));
            }
            confirmed = policy != Policy::Bypass;
            if confirmed
                && !approval
                    .confirm_tool(title, &detail, stop, &*self.notify)
                    .await
                    .map_err(|()| ToolError::Canceled)?
            {
                return Err(ToolError::Declined);
            }
        }
        let fallback = self.policy;
        let mut job = tokio::task::spawn_blocking(move || {
            if approval.stopped() {
                return Err("已中断".into());
            }
            match name.as_str() {
                "schedule_list" => store
                    .list()
                    .map(|tasks| (json!({"tasks":tasks}).to_string(), None)),
                "schedule_report" => store
                    .report(&session, &turn, &args)
                    .map(|text| (text, None)),
                _ => approval.with_policy(fallback, |policy| {
                    if policy == Policy::Never || policy != Policy::Bypass && !confirmed {
                        return Err("审批策略已更新，请重新发起定时任务修改".into());
                    }
                    if approval.stopped() {
                        return Err("已中断".into());
                    }
                    let text = if name == "schedule_create" {
                        store.save(input)?.to_string()
                    } else {
                        let id = input.as_str().ok_or("缺少定时任务 ID")?;
                        if !store.delete(id)? {
                            return Err("定时任务不存在".into());
                        }
                        format!("已删除定时任务 {id}")
                    };
                    Ok((text, store.list().ok()))
                }),
            }
        });
        // Let durable changes finish before the turn records their outcome. Read and
        // report requests can be dropped promptly when the user interrupts the turn.
        let result = if modifies {
            job.await
        } else {
            tokio::select! {
                biased;
                _ = stop => { job.abort(); return Err(ToolError::Canceled); },
                result = &mut job => result,
            }
        };
        let (text, tasks) = result
            .map_err(|_| ToolError::Failed("定时任务处理失败".into()))?
            .map_err(|error| {
                if self.approval.stopped() {
                    ToolError::Canceled
                } else {
                    ToolError::Failed(error)
                }
            })?;
        if let Some(tasks) = tasks {
            (self.notify)(
                json!({"jsonrpc":"2.0","method":"schedule/changed","params":{"tasks":tasks}}),
            );
        }
        Ok(text)
    }

    pub(super) async fn configure_app(
        &self,
        call: &ToolCall,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let unavailable = || ToolError::Failed("此会话无法显示应用配置卡片".into());
        let runtime = self
            .configuration_runtime
            .filter(|_| {
                self.approval
                    .with_policy(self.policy, |policy| policy != Policy::Never)
            })
            .ok_or_else(unavailable)?;
        let schedules = self.schedules.clone().ok_or_else(unavailable)?;
        if self.approval.stopped() {
            return Err(ToolError::Canceled);
        }
        let lookup = runtime.clone();
        let db = self.tools.app_db_path().map(Path::to_owned);
        let arguments = call.arguments.clone();
        let session = self.session_id.to_owned();
        let turn = self.approval.turn.clone();
        let listing = call.name == "app_config_list";
        let prepared = tokio::task::spawn_blocking(move || {
            if listing {
                app_config::list(&schedules, db.as_deref(), Some(&lookup), &arguments)
                    .map(Value::String)
            } else {
                app_config::prepare(
                    &schedules,
                    db.as_deref(),
                    Some(&lookup),
                    &arguments,
                    &session,
                    &turn,
                )
            }
        });
        let card = tokio::select! {
            biased;
            _ = &mut *stop => return Err(ToolError::Canceled),
            result = prepared => result.map_err(|_| ToolError::Failed("无法读取应用配置".into()))?
                .map_err(ToolError::Failed)?,
        };
        if let Value::String(list) = card {
            return Ok(list);
        }
        app_config::wait(runtime.configuration_cards(), card, stop, &*self.notify)
            .await
            .map_err(|error| match error {
                WaitError::Stopped => ToolError::Canceled,
                WaitError::TimedOut => ToolError::Failed("配置请求已超时".into()),
                WaitError::Unavailable => ToolError::Failed("客户端无法提交配置".into()),
            })
    }

    pub(super) async fn ask_user(
        &self,
        arguments: &str,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let questions = self
            .questions
            .filter(|_| {
                self.approval
                    .with_policy(self.policy, |policy| policy != Policy::Never)
            })
            .ok_or_else(|| {
                ToolError::Failed("此会话无法显示提问卡片。请在回复中提出问题。".into())
            })?;
        if self.approval.stopped() {
            return Err(ToolError::Canceled);
        }
        let question = Question::parse(arguments).map_err(ToolError::Failed)?;
        question
            .ask(
                questions,
                self.session_id,
                &self.approval.turn,
                stop,
                &*self.notify,
            )
            .await
            .map_err(|error| match error {
                WaitError::Stopped => ToolError::Canceled,
                WaitError::TimedOut => ToolError::Failed("等了 30 分钟，用户没有回答。".into()),
                WaitError::Unavailable => ToolError::Failed("客户端无法提交回答。".into()),
            })
    }

    pub(super) async fn collaboration_tool(
        &self,
        call: &ToolCall,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<Value, ToolError> {
        if !self.tools.supports_commands()
            || self
                .approval
                .with_policy(self.policy, |policy| policy == Policy::Never)
        {
            return Err(ToolError::Declined);
        }
        let runtime = self.command_runtime;
        let hub = &runtime.collaboration;
        let arguments: Value = serde_json::from_str(&call.arguments)
            .map_err(|_| ToolError::Failed("无效的子 Agent 参数".into()))?;
        match call.name.as_str() {
            "spawn_agent" => {
                let task = serde_json::from_value(arguments)
                    .map_err(|_| ToolError::Failed("无效的子 Agent 任务".into()))?;
                let runtime = runtime.clone();
                let session = self.session_id.to_owned();
                let notify = self.transport_notify.clone();
                tokio::task::spawn_blocking(move || {
                    runtime.spawn_collaborator(&session, task, notify)
                })
                .await
                .map_err(|error| ToolError::Failed(error.to_string()))?
                .map_err(ToolError::Failed)
            }
            "list_agent_models" => {
                let raw = arguments["offset"].as_i64().unwrap_or(0);
                let offset = usize::try_from(raw)
                    .map_err(|_| ToolError::Failed("offset 必须为非负整数".into()))?;
                let db = self.tools.app_db_path().map(Path::to_owned);
                let choices = tokio::task::spawn_blocking(move || {
                    crate::providers::collaborator_models(db.as_deref())
                })
                .await
                .map_err(|error| ToolError::Failed(error.to_string()))?
                .map_err(ToolError::Failed)?;
                let start = offset.min(choices.len());
                let end = (start + 50).min(choices.len());
                let mut result = json!({"models":choices[start..end].iter().map(|choice| {
                    json!({"providerId":choice["providerId"],"model":choice["model"],"reasoningEfforts":choice["reasoningEfforts"]})
                }).collect::<Vec<_>>()});
                if end < choices.len() {
                    result["nextOffset"] = json!(end);
                }
                Ok(result)
            }
            "list_agents" => Ok(hub.list(
                self.session_id,
                arguments["path_prefix"].as_str().unwrap_or_default(),
            )),
            "send_message" | "followup_task" => {
                let target = arguments["target"].as_str().unwrap_or_default().to_owned();
                let text = arguments["message"].as_str().unwrap_or_default().to_owned();
                let runtime = runtime.clone();
                let session = self.session_id.to_owned();
                let notify = self.transport_notify.clone();
                let followup = call.name == "followup_task";
                tokio::task::spawn_blocking(move || {
                    runtime.message_collaborator(&session, &target, text, followup, notify)
                })
                .await
                .map_err(|error| ToolError::Failed(error.to_string()))?
                .map_err(ToolError::Failed)
            }
            "interrupt_agent" => {
                let target = arguments["target"]
                    .as_str()
                    .ok_or_else(|| ToolError::Failed("缺少子 Agent 名称".into()))?;
                runtime
                    .interrupt_collaborator(self.session_id, target)
                    .map_err(ToolError::Failed)
            }
            "wait_agent" => {
                let timeout = arguments["timeout_ms"].as_i64().unwrap_or(120_000);
                if timeout > 1_800_000 {
                    return Err(ToolError::Failed("timeout_ms 最大为 1800000".into()));
                }
                tokio::select! {
                    biased;
                    _ = stop => Err(ToolError::Canceled),
                    result = hub.wait(self.session_id, Duration::from_millis(timeout.max(10_000) as u64)) => Ok(result),
                }
            }
            _ => Err(ToolError::Failed("未知的子 Agent 操作".into())),
        }
    }

    pub(super) async fn run_skill_tool(
        &self,
        tool: &skills::executable::Binding,
        input: &str,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let arguments: Value = serde_json::from_str(input)
            .map_err(|_| ToolError::Failed("技能工具参数应为 JSON 对象".into()))?;
        if !arguments.is_object() {
            return Err(ToolError::Failed("技能工具参数应为 JSON 对象".into()));
        }
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed("无人值守模式无法批准技能脚本".into()));
        }
        if policy != Policy::Bypass
            && !self
                .approval
                .confirm_tool(&tool.title(), &tool.detail(input), stop, &*self.notify)
                .await
                .map_err(|()| ToolError::Canceled)?
        {
            return Err(ToolError::Declined);
        }
        if self.approval.stopped() {
            return Err(ToolError::Canceled);
        }
        if self.approval.with_policy(self.policy, |current| {
            current == Policy::Never || policy == Policy::Bypass && current != Policy::Bypass
        }) {
            return Err(ToolError::Failed(
                "审批策略已更新，请重新发起技能调用".into(),
            ));
        }
        let db = self
            .tools
            .app_db_path()
            .ok_or_else(|| ToolError::Failed("插件库未启用".into()))?;
        tool.run(db, arguments, stop)
            .await
            .map_err(|error| match error {
                skills::executable::RunError::Stopped => ToolError::Canceled,
                skills::executable::RunError::Failed(error) => ToolError::Failed(error),
            })
    }

    pub(super) async fn call_mcp(
        &self,
        tool: &MountedTool,
        input: &str,
        preserve_envelope: bool,
        stop: &mut oneshot::Receiver<()>,
        progress: &(dyn Fn(&str) + Sync),
    ) -> Result<mcp::MountedOutput, ToolError> {
        tool.check_available().map_err(ToolError::Failed)?;
        let arguments = serde_json::from_str(input)
            .map_err(|_| ToolError::Failed("MCP 工具参数应为 JSON 对象".into()))?;
        if !tool.read_only() {
            let policy = self.approval.with_policy(self.policy, |policy| policy);
            if policy == Policy::Never {
                return Err(ToolError::Failed("无人值守模式无法批准此 MCP 工具".into()));
            }
            if policy != Policy::Bypass {
                let title = format!("调用 MCP 工具 · {}", tool.target());
                let mut detail = tool.redact(input);
                if detail.len() > 4096 {
                    detail.truncate(detail.floor_char_boundary(4096));
                    detail.push('…');
                }
                let approved = self
                    .approval
                    .confirm_tool(&title, &detail, stop, &*self.notify)
                    .await
                    .map_err(|()| ToolError::Canceled)?;
                if !approved {
                    return Err(ToolError::Declined);
                }
            }
            if self.approval.with_policy(self.policy, |current| {
                current == Policy::Never || policy == Policy::Bypass && current != Policy::Bypass
            }) {
                return Err(ToolError::Failed(
                    "审批策略已更新，请重新发起 MCP 调用".into(),
                ));
            }
        }
        let mut task_id = None;
        tokio::select! {
            biased;
            _ = stop => {
                tool.cancel(task_id).await;
                Err(ToolError::Canceled)
            },
            result = tool.call(arguments, preserve_envelope, &mut task_id, progress) => result.map_err(ToolError::Failed),
        }
    }
}
