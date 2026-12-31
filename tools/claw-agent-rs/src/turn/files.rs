use super::*;

impl ToolContext<'_> {
    pub(super) async fn remember(
        &self,
        arguments: &str,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let (scope, text) = self
            .tools
            .memory
            .prepare(arguments)
            .map_err(ToolError::Failed)?;
        let needs_approval = move |policy| {
            policy == Policy::Always || scope == Scope::Global && policy != Policy::Bypass
        };
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed("无人值守模式无法写入长期记忆".into()));
        }
        let confirmed = needs_approval(policy);
        if confirmed {
            let title = if scope == Scope::Global {
                "写入全局记忆"
            } else {
                "写入工作区记忆"
            };
            if !self
                .approval
                .confirm_tool(title, &text, stop, &*self.notify)
                .await
                .map_err(|()| ToolError::Canceled)?
            {
                return Err(ToolError::Declined);
            }
        }
        let approval = self.approval.clone();
        let tools = self.tools.clone();
        let fallback = self.policy;
        tokio::task::spawn_blocking(move || {
            approval.with_policy(fallback, |current| {
                if current == Policy::Never || needs_approval(current) && !confirmed {
                    return Err("审批策略已更新，请重新发起记忆写入".into());
                }
                tools
                    .memory
                    .remember(scope, &text, &tools.memory_date(), || approval.stopped())
            })
        })
        .await
        .map_err(|_| ToolError::Failed("记忆写入结果待核对".into()))?
        .map_err(ToolError::Failed)
    }

    pub(super) async fn write(
        &self,
        call: &ToolCall,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<(String, String), ToolError> {
        let tools = self.tools.clone();
        let title = match call.name.as_str() {
            "edit_file" => "修改文件",
            "write_docx" => "写入 Word 文档",
            "edit_docx" => "修改 Word 文档",
            "write_xlsx" => "写入 Excel 工作簿",
            "write_pptx" => "写入 PowerPoint 演示文稿",
            _ => "写入文件",
        };
        enum Target {
            Workspace(WritePlan),
            External(Workspace, Value),
        }
        let (name, args) = (call.name.clone(), call.arguments.clone());
        let worker = tokio::task::spawn_blocking(move || match tools.external_write(&args)? {
            Some((workspace, args)) => Ok(Target::External(workspace, args)),
            None => tools.prepare_write(&name, &args).map(Target::Workspace),
        });
        let target = tokio::select! {
            biased;
            _ = &mut *stop => return Err(ToolError::Canceled),
            result = worker =>
                result.map_err(|_| ToolError::Failed("无法准备文件写入".into()))?.map_err(ToolError::Failed)?,
        };
        let plan = match target {
            Target::Workspace(plan) => plan,
            Target::External(workspace, args) => {
                return self
                    .write_external(workspace, args, &call.name, title, stop)
                    .await;
            }
        };
        let confirmed = self
            .approval
            .with_policy(self.policy, |policy| policy == Policy::Always);
        if confirmed {
            let approved = self
                .approval
                .confirm_write(title, &plan.path, &plan.cwd, stop, &*self.notify)
                .await
                .map_err(|()| ToolError::Canceled)?;
            if !approved {
                return Err(ToolError::Declined);
            }
        }
        let approval = self.approval.clone();
        let tools = self.tools.clone();
        let home = self.data_home.to_owned();
        let fallback = self.policy;
        // Once a write starts, await its recorded outcome even if Stop arrives.
        // The worker checks the stop flag again immediately before replacing the file.
        tokio::task::spawn_blocking(move || {
            approval.with_policy(fallback, |policy| {
                if policy == Policy::Always && !confirmed {
                    return Err("审批策略已更新，请重新发起写入".into());
                }
                let path = plan.path.clone();
                changes::write(&home, &approval, tools.workspace()?, plan, false)
                    .map(|text| (text, path))
            })
        })
        .await
        .map_err(|_| ToolError::Failed("文件写入结果待核对".into()))?
        .map_err(ToolError::Failed)
    }

    async fn write_external(
        &self,
        workspace: Workspace,
        args: Value,
        name: &str,
        title: &str,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<(String, String), ToolError> {
        let path = args["path"]
            .as_str()
            .ok_or_else(|| ToolError::Failed("缺少文件路径".into()))?;
        let target = Path::new(path);
        let scope = target
            .parent()
            .ok_or_else(|| ToolError::Failed("缺少文件目录".into()))?;
        let needs_approval = |policy| {
            policy == Policy::Always
                || (policy == Policy::OnWrite && !self.approval.granted_write(target))
        };
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed("无人值守模式无法写入工作区外文件".into()));
        }
        let mut decision = None;
        if needs_approval(policy) {
            let answer = self
                .approval
                .confirm_external_write(
                    title,
                    path,
                    self.tools.workspace_path(),
                    (policy == Policy::OnWrite).then_some(scope),
                    stop,
                    &*self.notify,
                )
                .await
                .map_err(|()| ToolError::Canceled)?;
            if answer == Decision::Denied {
                return Err(ToolError::Declined);
            }
            decision = Some(answer);
        }
        let approval = self.approval.clone();
        let home = self.data_home.to_owned();
        let fallback = self.policy;
        let name = name.to_owned();
        let scope = scope.to_owned();
        let target = target.to_owned();
        tokio::task::spawn_blocking(move || {
            approval.with_policy(fallback, |policy| {
                let required = policy == Policy::Always
                    || (policy == Policy::OnWrite && !approval.granted_write(&target));
                if policy == Policy::Never || (required && decision.is_none()) {
                    return Err("审批策略已更新，请重新发起写入".into());
                }
                if approval.stopped() {
                    return Err("已中断".into());
                }
                let workspace = workspace.reopen_external(&target)?;
                let plan = workspace.plan_write(&name, &args.to_string())?;
                let path = plan.path.clone();
                let text = changes::write(&home, &approval, &workspace, plan, true)?;
                if decision == Some(Decision::Session) && policy == Policy::OnWrite {
                    approval.grant_write(scope);
                }
                Ok((text, path))
            })
        })
        .await
        .map_err(|_| ToolError::Failed("文件写入结果待核对".into()))?
        .map_err(ToolError::Failed)
    }
}
