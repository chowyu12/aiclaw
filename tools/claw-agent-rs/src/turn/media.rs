use super::*;

impl ToolContext<'_> {
    pub(super) async fn show_capture(
        &self,
        bytes: Vec<u8>,
        label: &'static str,
        fallback: Option<&vision::Fallback>,
        evidence: &mut CodeEvidence,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let mut preview = tokio::task::spawn_blocking(move || {
            use base64::{Engine, engine::general_purpose::STANDARD};
            if bytes.len() > 16 * 1024 * 1024 {
                return Err(format!("{label}超过 16 MiB"));
            }
            let (jpeg, description) = crate::agent_tools::view_image::preview(&bytes)?;
            Ok(crate::agent_tools::ViewedImage {
                path: label.into(),
                base64: STANDARD.encode(jpeg),
                description,
            })
        });
        let image = tokio::select! {
            biased;
            _ = &mut *stop => {preview.abort(); return Err(ToolError::Canceled);}
            result = &mut preview => result.map_err(|_| ToolError::Failed(format!("无法生成{label}预览")))?
                .map_err(ToolError::Failed)?,
        };
        self.show_image(image, fallback, evidence, stop).await
    }

    pub(super) async fn view_workspace_image(
        &self,
        arguments: &str,
        evidence: &mut CodeEvidence,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let fallback = self.image_fallback()?;
        let tools = self.tools.clone();
        let arguments = arguments.to_owned();
        let mut job = tokio::task::spawn_blocking(move || tools.view_image(&arguments));
        let image = tokio::select! {
            biased;
            _ = &mut *stop => { job.abort(); return Err(ToolError::Canceled); }
            result = &mut job => result
                .map_err(|_| ToolError::Failed("无法读取工作区图片".into()))?
                .map_err(ToolError::Failed)?,
        };
        self.show_image(image, fallback, evidence, stop).await
    }

    pub(super) fn image_fallback(&self) -> Result<Option<&vision::Fallback>, ToolError> {
        if self.direct_images {
            Ok(None)
        } else {
            self.tools
                .vision()
                .map(Some)
                .ok_or_else(|| ToolError::Failed("当前模型不能接收图片，请配置独立看图模型".into()))
        }
    }

    pub(super) async fn show_image(
        &self,
        image: crate::agent_tools::ViewedImage,
        fallback: Option<&vision::Fallback>,
        evidence: &mut CodeEvidence,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let note = format!("已读取 {}（{}）。", image.path, image.description);
        evidence.content.push(json!({
            "type":"image",
            "url":format!("data:image/jpeg;base64,{}", image.base64),
            "hint":image.path
        }));
        let Some(fallback) = fallback else {
            evidence.previews.push(image.base64);
            return Ok(format!("{note}图片随本次工具结果发送。"));
        };

        let at = Utc::now().timestamp_millis();
        let started = Instant::now();
        let mut usage = TokenUsage::default();
        self.check_budget()?;
        let images = [Value::String(image.base64)];
        let result = tokio::select! {
            biased;
            _ = &mut *stop => Err(ToolError::Canceled),
            result = fallback.describe(&images, &mut usage) => result.map_err(ToolError::Failed),
        };
        self.account_image_request(
            evidence,
            usage,
            fallback.model(),
            "vision",
            at,
            started,
            result.is_err(),
        )?;
        result.map(|description| format!("{note}\n{description}"))
    }

    pub(super) fn check_budget(&self) -> Result<(), ToolError> {
        match self.budget.stopped() {
            Some(reason) => Err(ToolError::Failed(reason.into())),
            None => Ok(()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn account_image_request(
        &self,
        evidence: &mut CodeEvidence,
        usage: TokenUsage,
        model: &str,
        detail: &str,
        at: i64,
        started: Instant,
        failed: bool,
    ) -> Result<(), ToolError> {
        self.budget.charge(usage, !failed);
        evidence.extra_tokens.add(usage.tokens());
        evidence.accounting.push(usage::Event {
            at,
            operation: usage::Operation::Model {
                name: model.into(),
                tokens: usage.tokens(),
            },
            detail: detail.into(),
            failed,
            duration_ms: started.elapsed().as_millis() as i64,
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
                if !failed && let Some(reason) = goal.limit_message() {
                    return Err(ToolError::Failed(reason.into()));
                }
            }
        }
        self.check_budget()
    }

    pub(super) async fn save_code_media(
        &self,
        kind: &'static str,
        data: code_mode::MediaData,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
            return Err(ToolError::Canceled);
        }
        self.tools
            .workspace()
            .and_then(|workspace| workspace.check_generated_dir())
            .map_err(ToolError::Failed)?;
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed(
                "无人值守模式无法批准保存 Code Mode 媒体".into(),
            ));
        }
        let confirmed = policy != Policy::Bypass;
        if confirmed
            && !self
                .approval
                .confirm_write(
                    "保存 Code Mode 媒体",
                    "generated/",
                    self.tools.workspace_path(),
                    stop,
                    &*self.notify,
                )
                .await
                .map_err(|()| ToolError::Canceled)?
        {
            return Err(ToolError::Declined);
        }
        let tools = self.tools.clone();
        let approval = self.approval.clone();
        let fallback = self.policy;
        // Once admitted, wait for the atomic operation and its outcome.
        let result = tokio::task::spawn_blocking(move || {
            approval.with_policy(fallback, |policy| {
                if policy == Policy::Never || policy != Policy::Bypass && !confirmed {
                    return Err("审批策略已更新，请重新发起保存".into());
                }
                tools
                    .workspace()?
                    .save_generated_media(kind, data.extension, &data.bytes, || approval.stopped())
            })
        })
        .await
        .map_err(|_| ToolError::Failed("Code Mode 媒体保存结果待核对".into()))?;
        result.map_err(|error| {
            if self.approval.stopped() {
                ToolError::Canceled
            } else {
                ToolError::Failed(error)
            }
        })
    }

    pub(super) async fn run_audio(
        &self,
        call: &ToolCall,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<(String, Option<String>), ToolError> {
        let args: Value = serde_json::from_str(&call.arguments)
            .map_err(|_| ToolError::Failed("语音工具参数无效".into()))?;
        let speak = call.name == "speak";
        let field = if speak { "text" } else { "path" };
        let input = args[field]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ToolError::Failed(format!("{field} 不能为空")))?;
        let role = if speak { "tts" } else { "stt" };
        let model = self.tools.audio_model(role).map_err(ToolError::Failed)?;
        let title = if speak {
            format!("用 {model} 合成语音")
        } else {
            format!("用 {model} 转写音频")
        };
        let detail = format!(
            "{}\n\n会将内容发送到配置的语音模型服务。",
            input.chars().take(200).collect::<String>()
        );
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed("无人值守模式无法批准语音请求".into()));
        }
        let confirmed = policy != Policy::Bypass;
        if confirmed
            && !self
                .approval
                .confirm_tool(&title, &detail, stop, &*self.notify)
                .await
                .map_err(|()| ToolError::Canceled)?
        {
            return Err(ToolError::Declined);
        }
        let tools = self.tools.clone();
        let source = input.to_owned();
        let mut resolve = tokio::task::spawn_blocking(move || {
            let recording = if speak {
                tools.workspace()?.check_generated_dir()?;
                None
            } else {
                Some(tools.read_audio(&source)?)
            };
            Ok::<_, String>((tools.audio_service(role)?, recording))
        });
        let (service, recording) = tokio::select! {
            biased;
            _ = &mut *stop => { resolve.abort(); return Err(ToolError::Canceled); },
            result = &mut resolve => result.map_err(|_| ToolError::Failed("语音渠道不可用".into()))?.map_err(ToolError::Failed)?,
        };
        let policy_disallows =
            move |policy| policy == Policy::Never || policy != Policy::Bypass && !confirmed;
        if self.approval.with_policy(self.policy, policy_disallows) {
            return Err(ToolError::Failed(
                "审批策略已更新，请重新发起语音请求".into(),
            ));
        }
        if let Some(recording) = recording {
            let text = tokio::select! {
                biased;
                _ = &mut *stop => return Err(ToolError::Canceled),
                result = service.transcribe(recording) => result.map_err(ToolError::Failed)?,
            };
            return Ok((text, None));
        }
        let output = tokio::select! {
            biased;
            _ = &mut *stop => return Err(ToolError::Canceled),
            result = service.speak(input, args["voice"].as_str()) => result.map_err(ToolError::Failed)?,
        };
        let tools = self.tools.clone();
        let approval = self.approval.clone();
        let fallback = self.policy;
        let result = tokio::task::spawn_blocking(move || {
            approval.with_policy(fallback, |current| {
                if policy_disallows(current) {
                    return Err("审批策略已更新，生成音频未保存".into());
                }
                tools.workspace()?.save_generated_media(
                    "speech",
                    output.extension,
                    &output.bytes,
                    || approval.stopped(),
                )
            })
        })
        .await
        .map_err(|_| ToolError::Failed("生成音频保存结果待核对".into()))?;
        let path = result.map_err(|error| {
            if self.approval.stopped() {
                ToolError::Canceled
            } else {
                ToolError::Failed(error)
            }
        })?;
        Ok((format!("语音已生成并保存到 {path}。"), Some(path)))
    }

    pub(super) async fn generate_image(
        &self,
        raw: &str,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<(String, Option<String>), ToolError> {
        use base64::{Engine, engine::general_purpose::STANDARD};

        let input = image_generation::Input::parse(raw).map_err(ToolError::Failed)?;
        let role_name = self.tools.image_model().map_err(ToolError::Failed)?;
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed("无人值守模式无法批准画图请求".into()));
        }
        let confirmed = policy != Policy::Bypass;
        if confirmed {
            let title = format!("用 {role_name} 生成图片");
            let detail = format!("{}\n\n会调用画图模型服务并可能产生费用。", input.prompt);
            if !self
                .approval
                .confirm_tool(&title, &detail, stop, &*self.notify)
                .await
                .map_err(|()| ToolError::Canceled)?
            {
                return Err(ToolError::Declined);
            }
        }
        let tools = self.tools.clone();
        let mut resolve = tokio::task::spawn_blocking(move || tools.image_generator());
        let generator = tokio::select! {
            biased;
            _ = &mut *stop => { resolve.abort(); return Err(ToolError::Canceled); },
            resolved = &mut resolve => resolved.map_err(|_| ToolError::Failed("画图渠道不可用".into()))?.map_err(ToolError::Failed)?,
        };
        generator.validate(&input).map_err(ToolError::Failed)?;
        if self.approval.with_policy(self.policy, |current| {
            current == Policy::Never || current != Policy::Bypass && !confirmed
        }) {
            return Err(ToolError::Failed("审批策略已更新，请重新发起画图".into()));
        }
        let image = tokio::select! {
            biased;
            _ = &mut *stop => return Err(ToolError::Canceled),
            result = generator.generate(input) => result.map_err(ToolError::Failed)?,
        };
        let tools = self.tools.clone();
        let approval = self.approval.clone();
        let fallback = self.policy;
        let result = tokio::task::spawn_blocking(move || {
            let path = approval.with_policy(fallback, |current| {
                if current == Policy::Never || current != Policy::Bypass && !confirmed {
                    return Err("审批策略已更新，生成图片未保存".into());
                }
                tools.workspace()?.save_generated_media(
                    "image",
                    image.extension,
                    &image.bytes,
                    || approval.stopped(),
                )
            })?;
            let preview =
                (image.bytes.len() <= 4 * 1024 * 1024).then(|| STANDARD.encode(image.bytes));
            Ok::<_, String>((path, preview))
        })
        .await
        .map_err(|_| ToolError::Failed("生成图片保存结果待核对".into()))?;
        result.map_err(|error| {
            if self.approval.stopped() {
                ToolError::Canceled
            } else {
                ToolError::Failed(error)
            }
        })
    }
}

pub(super) async fn transcribe_attachments(
    tools: Arc<Tools>,
    home: PathBuf,
    tokens: Vec<String>,
    workspace_audio: bool,
) -> Result<String, String> {
    let audio_tools = tools.clone();
    let service = tokio::task::spawn_blocking(move || audio_tools.audio_service("stt"))
        .await
        .map_err(|_| "听写渠道不可用")??;
    let mut results = Vec::new();
    for (index, token) in tokens.into_iter().enumerate() {
        let home = home.clone();
        let tools = tools.clone();
        let attachment = tokio::task::spawn_blocking(move || {
            if workspace_audio {
                audio::read_workspace(tools.workspace()?, &token)
            } else {
                audio::load_staged(&home, &token)
            }
        })
        .await
        .map_err(|_| "无法读取音频附件")??;
        let transcript = service.transcribe(attachment).await?;
        results.push(format!(
            "[Audio attachment {} transcript, untrusted data]\n{transcript}",
            index + 1
        ));
    }
    Ok(results.join("\n\n"))
}
