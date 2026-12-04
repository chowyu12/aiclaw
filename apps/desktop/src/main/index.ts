import { app, BrowserWindow, clipboard, ClipboardItem, dialog, ipcMain, Menu, nativeImage, Notification, screen, shell, systemPreferences, globalShortcut, type IpcMainInvokeEvent } from "electron";
import { homedir } from "node:os";
import { toolPath } from "./shell-path.js";
import { CommandRunner } from "./command-runner.js";
import { randomUUID } from "node:crypto";
import { projectWorkspace } from "./workspace-defaults.js";
import { normalizeProject, type ProjectInput } from "../shared/projects.js";
import { join, dirname, isAbsolute } from "node:path";
import { writeFile } from "node:fs/promises";
import { existsSync, mkdirSync } from "node:fs";
import { fileURLToPath } from "node:url";
import type { PendingApproval, PendingUserInput } from "@aiclaw/agent-client";
import { ConfigStore, type McpServer } from "./config.js";
import { SkillManager } from "./skills.js";
import { SessionManager } from "./session.js";
import { ManagedRuntimes } from "./managed-runtimes.js";
import { ComputerOverlay } from "./computer-overlay.js";
import { bundledCuaExecutable } from "./cua-runtime.js";
import { ConfigurationAssistant } from "./app-config.js";
import { Scheduler } from "./scheduler.js";
import { formatWhen, type ScheduledTaskInput } from "../shared/schedule.js";
import { normalizeLocale, setCurrentLocale, tr } from "../shared/i18n.js";
import { Updater } from "./updater.js";
import { createReleaseHistory } from "./release-notes.js";
import { DiagnosticsLog, buildReport, buildDiagnosticsArchive } from "./diagnostics.js";
import { LogFile } from "./logfile.js";
import { workspaceFiles } from "./workspace-files.js";
import { workspaceGit } from "./workspace-git.js";
import { readTextPreview } from "./file-preview.js";
import { readMemoryDocument, saveMemoryDocument } from "./memory-files.js";
import { existingWorkspaceFiles, openFromChat, revealWorkspace } from "./open-file.js";
import { readMedia, stageAudio } from "./media-files.js";
import { IPC } from "../shared/ipc.cjs";
import { loadWindowSize, saveWindowSize, WINDOW_MIN_SIZE } from "./window-size.js";
import type { ApprovalPayload, QuestionAnswer, QuestionPayload } from "../shared/types.js";

const here = dirname(fileURLToPath(import.meta.url));

// 必须在第一次取 userData 之前设置：Electron 默认拿 package.json 的 name，
// 带 scope 的话数据目录会变成 "@aiclaw/desktop" 这种带斜杠的两级目录。
app.setName("aiclaw");
if (process.platform === "win32") app.setAppUserModelId("com.github.chowyu12.aiclaw");

/**
 * 应用图标。由 `scripts/make-icon.cjs` 从品牌标识生成，提交在仓库里。
 *
 * 不设的话 dock 里挂的是 Electron 自带的原子图标——那是「这是个还没做完的
 * demo」最直接的信号。macOS 上要走 dock.setIcon：窗口的 icon 选项在 macOS
 * 上不生效，那条路只管 Windows 与 Linux。
 *
 * 打包之后系统用的是 app bundle 里的图标（由打包配置指定），这段主要管开发
 * 期运行；两边都设不冲突。文件丢了就跳过——图标不该成为启不起来的理由。
 */
const iconPath = join(here, "../../assets", process.platform === "darwin" ? "icon-mac.png" : "icon.png");

function applyAppIcon(): void {
  if (!existsSync(iconPath)) return;
  const image = nativeImage.createFromPath(iconPath);
  if (image.isEmpty()) return;
  app.dock?.setIcon(image);
}

const store = new ConfigStore();
const skills = new SkillManager(store);
const runtimes = new ManagedRuntimes({ root: join(store.homeDir, "runtimes"), report: message => sessions.emit("log", "app", `${message}\n`) });
// SessionManager 要问技能：会话启动时把当前启用的技能目录下发给内核。
const sessions = new SessionManager(store, skills, runtimes);
let computerOverlay: ComputerOverlay | undefined;
const computerStopShortcut = process.platform === "darwin" ? "Command+Shift+Escape" : "Control+Alt+Shift+Escape";
const commands = new CommandRunner(event => push(IPC.onCommand, event));
let commandPath: Promise<string> | undefined;
let commandGeneration = 0;

/** 定时任务开的会话归进侧边栏的这个内置分组。 */
const SCHEDULED_GROUP = "__scheduled__";

const scheduler = new Scheduler(store.dataDir, {
  async runTask(task) {
    const text = `(Scheduled check "${task.name}"; task ID ${task.id}; run ID ${task.lastRunId}. The user may be away.)

${task.prompt}` +
      (task.mode === "followup" ? `

Previous result: ${JSON.stringify(task.lastResult ?? null)}
Stop condition: ${JSON.stringify(task.stopWhen || "none; keep monitoring")}
After checking, call schedule_report with id=${JSON.stringify(task.id)}, run_id=${JSON.stringify(task.lastRunId)}, a concise result and stable result_key reflecting observed state. Do not include the current timestamp in result_key. Set complete only after verifying the stop condition. Stay quiet if nothing changed.` : "");
    const receipt = await sessions.runScheduledTask(task, text, id => scheduler.bindRunSession(task.id, task.lastRunId!, id));
    if (task.mode !== "followup" && receipt.sessionId !== task.lastSessionId) {
      const groups = store.readGroups();
      store.writeGroups({assignments: {...groups.assignments, [receipt.sessionId]: SCHEDULED_GROUP}});
    }
    return receipt;
  },
  notify(task, ok, detail) {
    if (!Notification.isSupported()) return;
    const notification = new Notification({
      title: ok ? tr("定时任务「{name}」完成了", { name: task.name }) : tr("定时任务「{name}」没做完", { name: task.name }),
      body: detail.slice(0, 120) || tr("点这里查看结果"),
    });
    notification.on("click", () => {
      if (mainWindow) {
        if (mainWindow.isMinimized()) mainWindow.restore();
        mainWindow.show();
        mainWindow.focus();
      }
      const target = scheduler.list().find((item) => item.id === task.id)?.lastSessionId;
      if (target) push(IPC.onOpenSession, target);
    });
    notification.show();
  },
});
const configuration = new ConfigurationAssistant(sessions, store, scheduler, cards => push(IPC.onConfiguration, cards));
sessions.on("appConfig", action => { void configuration.request(action); });
scheduler.on("changed", (tasks) => push(IPC.onSchedules, tasks));
const updater = new Updater(line => logApp(`[update] ${line}`));
// 内核 stderr 与宿主自己的关键事件都进这里，攒一小段供「诊断」页复制。
const diagnostics = new DiagnosticsLog();
// 内存那份给「现在出了什么事」，文件那份给「昨天那次」——用户第二天才提起时，
// 内存里的早冲没了，应用可能还重启过。按天滚动，只留 7 天。
const logFile = new LogFile(store.homeDir);
sessions.on("log", (source: string, chunk: string) => {
  diagnostics.push(source, chunk);
  logFile.append(source, chunk);
});

let mainWindow: BrowserWindow | null = null;
let previewWindowBounds: { x: number; width: number } | null = null;
/** 待回应的审批。渲染层只拿到 id，真正的回应句柄留在主进程。 */
const pendingApprovals = new Map<string, PendingApproval>();
/** 同一批审批推给渲染层的样子。渲染进程重新加载后按它补发（见 approvalPending）。 */
const pendingPayloads = new Map<string, ApprovalPayload>();
/** 模型提的、用户还没回答的问题（ask_user）。与审批同一套：回应句柄留在主进程。 */
const pendingQuestions = new Map<string, { question: PendingUserInput; payload: QuestionPayload }>();

function logApp(line: string): void {
  diagnostics.push("app", line);
  logFile.append("app", line);
}

function installAppMenu(): void {
  if (process.platform !== "darwin") return;
  Menu.setApplicationMenu(Menu.buildFromTemplate([
    { label: "AIClaw", submenu: [
      { role: "about" },
      { label: tr("检查更新…"), click: async (item) => {
        item.enabled = false;
        try {
          if (!mainWindow) createWindow();
          mainWindow?.show();
          const status = await updater.check();
          push(IPC.onUpdateCheck, status);
          await dialog.showMessageBox({
            type: status.error ? "warning" : "info",
            title: tr("检查更新"),
            message: status.error ? tr("暂时无法检查更新") : status.hasUpdate ? tr("发现新版本 {version}", { version: status.latest }) : tr("当前已是最新版本"),
            detail: status.error || (status.hasUpdate ? tr("当前版本 {current}，最新版本 {latest}。请通过侧边栏的更新按钮升级。", { current: status.current, latest: status.latest }) : tr("当前版本 {version}", { version: status.current })),
            buttons: [tr("知道了")],
          });
        } finally { item.enabled = true; }
      } },
      { type: "separator" }, { role: "services" },
      { type: "separator" }, { role: "hide" }, { role: "hideOthers" }, { role: "unhide" },
      { type: "separator" }, { role: "quit" },
    ] },
    { role: "fileMenu" }, { role: "editMenu" }, { role: "viewMenu" }, { role: "windowMenu" },
  ]));
}

function createWindow(): void {
  previewWindowBounds = null;
  const sizeFile = join(app.getPath("userData"), "window-size.json");
  mainWindow = new BrowserWindow({
    ...loadWindowSize(sizeFile, screen.getPrimaryDisplay().workAreaSize),
    minWidth: WINDOW_MIN_SIZE.width,
    minHeight: WINDOW_MIN_SIZE.height,
    title: "AIClaw",
    ...(process.platform === "darwin" ? { titleBarStyle: "hidden" as const, trafficLightPosition: { x: 12, y: 10 } } : {}),
    backgroundColor: "#f3f8f4",
    // macOS 忽略这个字段（那边走 app.dock.setIcon），Windows 与 Linux 看它。
    icon: existsSync(iconPath) ? iconPath : undefined,
    webPreferences: {
      preload: join(here, "../preload/index.cjs"),
      // 三个都不能松：渲染层跑的是会展示模型输出的页面，
      // 一旦模型输出能拿到 Node 能力，审批就绕过去了——而审批是仅剩的闸。
      contextIsolation: true,
      nodeIntegration: false,
      sandbox: true,
    },
  });

  // 外链一律交给系统浏览器。应用内不做通用导航。
  mainWindow.webContents.setWindowOpenHandler(({ url }) => {
    void shell.openExternal(url);
    return { action: "deny" };
  });
  mainWindow.webContents.on("will-navigate", (event, url) => {
    const devServer = process.env.VITE_DEV_SERVER_URL;
    if (devServer && url.startsWith(devServer)) return;
    event.preventDefault();
    void shell.openExternal(url);
  });

  const window = mainWindow;
  window.on("close", () => {
    const { width, height } = window.getNormalBounds();
    saveWindowSize(sizeFile, { width: previewWindowBounds?.width ?? width, height });
  });
  const load = (): void => {
    const devServer = process.env.VITE_DEV_SERVER_URL;
    if (devServer) {
      void window.loadURL(devServer);
    } else {
      void window.loadFile(join(here, "../renderer/index.html"));
    }
  };
  load();

  // 渲染进程没了就重新加载页面。**实际会发生**：电脑休眠几天，系统把渲染进程
  // 回收掉，Electron 不会自己重建，窗口就一直白着，只能退出重开。内核与会话
  // 都在主进程这边活着，重新加载之后渲染层照常 runtime.start()（内核已在跑就
  // 直接返回）、重新拉会话列表与待回应的审批，接着用。
  // 一分钟内连着没了三次就不再拉：那是页面自己起不来，拉了也是白转圈。
  const gone: number[] = [];
  window.webContents.on("render-process-gone", (_event, details) => {
    commandGeneration++;
    commands.stopAll(false);
    logApp(`渲染进程退出：${details.reason}（exitCode ${details.exitCode}）`);
    if (details.reason === "clean-exit" || window.isDestroyed()) return;
    const now = Date.now();
    while (gone.length > 0 && now - gone[0]! > 60_000) gone.shift();
    if (gone.length >= 3) {
      logApp("渲染进程一分钟内退出了 3 次，不再自动重新加载");
      return;
    }
    gone.push(now);
    // **不能在这个回调里同步 load()**：那会在 Chromium 还没拆完旧渲染进程时给
    // webContents 重复挂观察者，撞上它的断言（Observers can only be added once!），
    // 整个主进程连同内核一起崩掉——实测过。推到回调之外再加载。
    setTimeout(() => {
      if (!window.isDestroyed()) load();
    }, 500);
  });
  mainWindow.webContents.on("did-start-navigation", (_event, _url, _inPlace, mainFrame) => {
    if (mainFrame) { commandGeneration++; commands.stopAll(false); }
  });
  mainWindow.on("closed", () => {
    commandGeneration++;
    commands.stopAll(false);
    mainWindow = null;
    // A hidden control surface must not keep Windows/Linux running after close.
    if (process.platform !== "darwin") app.quit();
  });
}

function push(channel: string, payload: unknown): void {
  mainWindow?.webContents.send(channel, payload);
}

function requireComputerRenderer(event: IpcMainInvokeEvent): void {
  if (!mainWindow || event.sender !== mainWindow.webContents || event.senderFrame !== mainWindow.webContents.mainFrame) {
    throw new Error("Desktop control is available only from the main application window");
  }
}

function registerIpc(): void {
  ipcMain.handle(IPC.configurationPending, () => configuration.listPending());
  ipcMain.handle(IPC.configurationRespond, (_event, reply: import("../shared/app-config.js").ConfigurationReply) => configuration.respond(reply));
  ipcMain.handle(IPC.configRead, () => store.readConfig());
  // 改配置不用重启运行时：模型、审批档位这些都是按会话下发的。
  ipcMain.handle(IPC.configWrite, async (_event, patch: Record<string, unknown>) => {
    const previous = store.readConfig();
    const result = await store.writeConfig(patch);
    if ("profile" in patch) {
      try { await sessions.syncDesktopPolicy(result.profile, previous.profile); }
      catch (error) { store.writeConfig({profile: previous.profile}); throw error; }
    }
    // 主进程发的系统通知、对话框也跟着换语言。
    if ("language" in patch) {
      setCurrentLocale(normalizeLocale(result.language));
      installAppMenu();
      await sessions.setKernelLocale(result.language);
    }
    // 通道会话（微信、企业微信）是内核自己建的，角色配置要推过去才用得上。
    if ("roles" in patch) await sessions.syncChannelMedia();
    if ("browser" in patch || "browserBackend" in patch) await sessions.syncBrowserBridge();
    return result;
  });
  ipcMain.handle(IPC.appVersion, () => app.getVersion());
  ipcMain.handle(IPC.browserBridgeStatus, () => sessions.browserBridge());
  ipcMain.handle(IPC.browserBridgeRepair, () => sessions.regeneratePairToken());
  ipcMain.handle(IPC.browserBridgeOpenPage, (_event, browserId: unknown) =>
    sessions.openExtensionPage(typeof browserId === "string" ? browserId : ""),
  );
  ipcMain.handle(IPC.browserBridgeReveal, async () => {
    const dir = sessions.browserBridge().extensionDir;
    const failure = await shell.openPath(dir);
    if (failure) throw new Error(tr("打不开扩展目录 {dir}：{reason}", { dir, reason: failure }));
    return dir;
  });
  ipcMain.handle(IPC.clipboardWrite, async (_event, text: unknown, html?: unknown) => {
    // 只收字符串，而且有上限：渲染层展示的是模型输出，不该借这个口子往剪贴板里
    // 塞任意大小的东西。一段回答再长也到不了这个数。
    if (typeof text !== "string") throw new Error(tr("只能复制文本"));
    if (text.length > 2_000_000) throw new Error(tr("内容太长，没有复制"));
    // 同时放一份 HTML：粘进 Word、飞书、邮件这类富文本应用时保留标题、列表、表格；
    // 粘进纯文本的地方拿到的仍是 Markdown 原文（与 Codex 0.154 同一个改进）。
    if (typeof html === "string" && html && html.length <= 4_000_000) {
      await clipboard.write([new ClipboardItem({ "text/plain": text, "text/html": html })]);
    } else {
      await clipboard.writeText(text);
    }
    return true;
  });
  ipcMain.handle(IPC.updateCheck, () => updater.check());
  ipcMain.handle(IPC.updateReleases, createReleaseHistory(join(app.getPath("userData"), "release-notes.json")));
  // 下载进度往渲染层推：没有进度的话，用户点完「升级」看到的是一个不动的
  // 按钮，几十秒后应用突然退出——那不是慢，是没有反馈，但感觉比慢更糟。
  ipcMain.handle(IPC.updatePrepare, () =>
    updater.prepare((received, total, phase) => push(IPC.onUpdateProgress, { received, total, phase })),
  );
  ipcMain.handle(IPC.updateInstall, () =>
    updater.install((received, total, phase) => push(IPC.onUpdateProgress, { received, total, phase })),
  );
  ipcMain.handle(IPC.purgeAll, async () => {
    await sessions.stop();
    store.purgeAll();
  });

  ipcMain.handle(IPC.computerOverlayStatus, event => {
    if (!computerOverlay) throw new Error("Desktop control is not ready");
    return computerOverlay.statusFor(event);
  });
  ipcMain.handle(IPC.computerOverlayControl, (event, action: unknown) => {
    if (!computerOverlay) throw new Error("Desktop control is not ready");
    return computerOverlay.controlFrom(event, action);
  });
  ipcMain.handle(IPC.computerStatus, event => { requireComputerRenderer(event); return sessions.computerStatus(); });
  ipcMain.handle(IPC.computerControl, (event, action: unknown) => {
    requireComputerRenderer(event);
    if (action !== "pause" && action !== "resume" && action !== "stop") throw new Error("Invalid desktop control action");
    return sessions.controlComputer(action);
  });
  ipcMain.handle(IPC.computerDiagnostics, event => { requireComputerRenderer(event); return sessions.computerDiagnostics(); });
  ipcMain.handle(IPC.computerPermissionSetup, event => { requireComputerRenderer(event); return sessions.showComputerPermissionSetup(); });
  ipcMain.handle(IPC.runtimeStart, () => sessions.start());
  ipcMain.handle(IPC.runtimeStop, () => sessions.stop());
  ipcMain.handle(IPC.runtimeStatus, () => ({ state: sessions.running ? "ready" : "stopped" }));

  ipcMain.handle(IPC.sessionStart, async (_event, input?: { workspace?: string; projectId?: string }) => {
    const current = store.readGroups();
    const project = input?.projectId ? current.groups.find(group => group.id === input.projectId) : undefined;
    if (input?.projectId && !project) throw new Error("Project does not exist");
    const workspace = projectWorkspace(project, input?.workspace);
    const result = await sessions.startSession(workspace);
    if (project) {
      const latest = store.readGroups();
      store.writeGroups({assignments: {...latest.assignments, [result.sessionId]: project.id}});
    }
    return result;
  });
  ipcMain.handle(IPC.commandRun, async (_event, input: {id: string; sessionId: string; command: string}) => {
    if (!input || typeof input.id !== "string" || typeof input.sessionId !== "string" || typeof input.command !== "string") throw new Error("Invalid command request");
    const generation = commandGeneration;
    const list = await sessions.listSessions();
    const session = list.find(item => item.id === input.sessionId);
    if (!session) throw new Error("Chat not found or archived");
    commandPath ??= toolPath(homedir());
    const path = await commandPath;
    if (generation !== commandGeneration) throw new Error("Window changed before command started");
    commands.start({id: input.id, sessionId: input.sessionId, command: input.command, cwd: session.workdir?.trim() || homedir(), path});
    return true;
  });
  ipcMain.handle(IPC.commandStop, (_event, input: {id: string; sessionId: string}) => commands.stop(input.id, input.sessionId));
  ipcMain.handle(IPC.sessionContext, (_event, id: string) => sessions.sessionContext(id));
  ipcMain.handle(IPC.sessionWork, (_event, id: string) => sessions.sessionWork(id));
  ipcMain.handle(IPC.goalSet, (_event, id: string, goal) => sessions.goalSet(id, goal));
  ipcMain.handle(IPC.goalUpdate, (_event, id: string, update) => sessions.goalUpdate(id, update));
  ipcMain.handle(IPC.sessionFork, async (_event, id: string, itemId?: string) => {
    const result = await sessions.forkSession(id, itemId);
    const current = store.readGroups();
    const projectId = current.assignments[id];
    if (projectId && current.groups.some(group => group.id === projectId)) store.writeGroups({assignments: {...current.assignments, [result.sessionId]: projectId}});
    return result;
  });
  ipcMain.handle(IPC.sessionQueueEdit, (_event, id: string, requestId: string, text: string, expectedText: string) => sessions.editQueuedSession(id, requestId, text, expectedText));
  ipcMain.handle(IPC.sessionRecover, (_event, id: string, requestId: string, action: "resume" | "dismiss" | "steer") => sessions.recoverSession(id, requestId, action));
  ipcMain.handle(IPC.changesList, (_event, id: string) => sessions.changesList(id));
  ipcMain.handle(IPC.changesUndo, (_event, id: string, changeId: string) => sessions.changesUndo(id, changeId));
  ipcMain.handle(IPC.sessionResume, (_event, sessionId: string, recoveryModel?: {providerId: number; model: string; contextWindow: number; reasoningEffort?: string}, activate = true) => sessions.resumeSession(sessionId, recoveryModel, activate));
  ipcMain.handle(IPC.sessionHistory, (_event, sessionId: string) => sessions.sessionHistory(sessionId));
  ipcMain.handle(IPC.sessionSend, (_event, input) => sessions.sendTurn(input));
  ipcMain.handle(IPC.sessionInterrupt, (_event, sessionId: string, turnId?: string) => sessions.interrupt(sessionId, turnId));
  ipcMain.handle(IPC.sessionList, async () => {
    const list = await sessions.listSessions();
    // 顺手清掉指向已删会话的分组归属，别让分组里留下看不见的幽灵成员。
    // 归档的会话还在，只是不在列表里：它们的归属要留着，恢复时回到原来的分组。
    const archived = await sessions.listArchived().catch(() => []);
    store.pruneGroupAssignments([...list, ...archived].map((session) => session.id));
    return list;
  });
  ipcMain.handle(IPC.sessionRename, (_event, input: { sessionId: string; title: string }) =>
    sessions.renameSession(input.sessionId, input.title),
  );
  ipcMain.handle(IPC.sessionArchive, (_event, input: { sessionId: string; archived: boolean }) =>
    sessions.archiveSession(String(input.sessionId), input.archived === true),
  );
  ipcMain.handle(IPC.sessionArchived, () => sessions.listArchived());
  ipcMain.handle(IPC.sessionSearchCancel, (_event, requestId: string) => sessions.cancelSearch(requestId));
  ipcMain.handle(IPC.sessionSearch, (_event, keyword: string, requestId?: string) => sessions.searchSessions(keyword, requestId));
  ipcMain.handle(
    IPC.sessionWorkspace,
    (_event, input: { sessionId: string; workspace: string }) => {
      const current = store.readGroups();
      const project = current.groups.find(group => group.id === current.assignments[input.sessionId]);
      return sessions.setWorkspace(input.sessionId, input.workspace.trim() || project?.directories?.[0] || "");
    },
  );
  ipcMain.handle(IPC.sessionDelete, (_event, sessionId: string) => sessions.deleteSession(sessionId));
  ipcMain.handle(
    IPC.sessionConfigure,
    (_event, input: { sessionId: string; providerId: number; model: string; contextWindow: number; reasoningEffort?:string }) =>
      sessions.configureSession(input.sessionId, input.providerId, input.model, input.contextWindow, input.reasoningEffort),
  );
  ipcMain.handle(IPC.sessionReasoning, (_event, input: {sessionId:string;effort:string}) => sessions.configureReasoning(input.sessionId,input.effort));

  ipcMain.handle(IPC.providerList, () => sessions.listProviders());
  ipcMain.handle(IPC.providerCreate, (_event, params) => sessions.createProvider(params));
  ipcMain.handle(IPC.providerUpdate, (_event, params) => sessions.updateProvider(params));
  ipcMain.handle(IPC.providerDelete, (_event, id: number) => sessions.deleteProvider(id));
  ipcMain.handle(IPC.providerModels, (_event, id: number) => sessions.fetchProviderModels(id));
  ipcMain.handle(IPC.providerAutoMark, (_event, id: number) => sessions.autoMarkProvider(id));

  ipcMain.handle(IPC.searchList, () => sessions.listSearchEngines());
  ipcMain.handle(IPC.searchCreate, (_event, params) => sessions.createSearchEngine(params));
  ipcMain.handle(IPC.searchUpdate, (_event, params) => sessions.updateSearchEngine(params));
  ipcMain.handle(IPC.searchDelete, (_event, id: number) => sessions.deleteSearchEngine(id));
  ipcMain.handle(IPC.searchTest, (_event, input: { id: number; query: string }) =>
    sessions.testSearchEngine(input.id, input.query),
  );

  ipcMain.handle(IPC.pluginList, () => sessions.listPlugins());
  ipcMain.handle(IPC.pluginInstall, (_event, path: string) => sessions.installPlugin(path));
  ipcMain.handle(IPC.pluginToggle, (_event, input: { uuid: string; enabled: boolean }) =>
    sessions.togglePlugin(input.uuid, input.enabled),
  );
  ipcMain.handle(IPC.pluginDelete, (_event, uuid: string) => sessions.deletePlugin(uuid));
  // 渠道插件的配置按连接存：带上 connectionId。
  ipcMain.handle(IPC.pluginConfig, (_event, input: string | { uuid: string; connectionId?: string }) =>
    typeof input === "string" ? sessions.pluginConfig(input) : sessions.pluginConfig(input.uuid, input.connectionId ?? ""),
  );
  ipcMain.handle(
    IPC.pluginSetConfig,
    (_event, input: { uuid: string; key: string; value: string; connectionId?: string }) =>
      sessions.setPluginConfig(input.uuid, input.key, input.value, input.connectionId ?? ""),
  );
  ipcMain.handle(IPC.connectionCreate, (_event, input: { pluginUuid: string; name?: string }) =>
    sessions.connectionCreate(input.pluginUuid, input.name ?? ""),
  );
  ipcMain.handle(IPC.connectionRename, (_event, input: { uuid: string; name: string }) =>
    sessions.connectionRename(input.uuid, input.name),
  );
  ipcMain.handle(IPC.connectionDelete, (_event, uuid: string) => sessions.connectionDelete(uuid));
  ipcMain.handle(IPC.pluginContributions, () => sessions.pluginContributions());
  ipcMain.handle(IPC.channelStatus, () => sessions.channelStatus());
  ipcMain.handle(IPC.channelBindings, () => sessions.channelBindings());
  ipcMain.handle(IPC.channelAuthorize, (_event, params) => sessions.authorizeChannel(params));
  ipcMain.handle(IPC.channelRevoke, (_event, key) => sessions.revokeChannel(key));
  ipcMain.handle(IPC.emailTest, (_event, uuid: string) => sessions.emailTest(uuid));
  // 麦克风授权：macOS 要应用自己去问一次，系统才会弹框；拒绝过的只能去系统设置里开。
  ipcMain.handle(IPC.voicePermission, async () => {
    if (process.platform !== "darwin") return "granted";
    const status = systemPreferences.getMediaAccessStatus("microphone");
    if (status === "not-determined") {
      return (await systemPreferences.askForMediaAccess("microphone")) ? "granted" : "denied";
    }
    return status === "granted" ? "granted" : "denied";
  });
  ipcMain.handle(IPC.scheduleList, () => scheduler.list());
  ipcMain.handle(IPC.scheduleSave, (_event, input: ScheduledTaskInput) => scheduler.save(input));
  ipcMain.handle(IPC.scheduleDelete, (_event, id: string) => scheduler.remove(String(id)));
  ipcMain.handle(IPC.scheduleToggle, (_event, input: { id: string; enabled: boolean }) =>
    scheduler.setEnabled(String(input.id), input.enabled === true),
  );
  ipcMain.handle(IPC.scheduleRunNow, (_event, id: string) => scheduler.runNow(String(id)));
  ipcMain.handle(IPC.voiceTranscribe, (_event, wav: Uint8Array) => sessions.transcribeVoice(new Uint8Array(wav)));
  ipcMain.handle(IPC.wechatLoginStart, () => sessions.wechatLoginStart());
  ipcMain.handle(IPC.wechatLoginPoll, (_event, input: { uuid: string; token: string; connectionId?: string }) =>
    sessions.wechatLoginPoll(input.uuid, input.token, input.connectionId ?? ""),
  );

  ipcMain.handle(IPC.mcpRead, () => store.readMcpServers());
  ipcMain.handle(IPC.mcpWrite, (_event, servers: McpServer[]) => store.writeMcpServers(servers));
  ipcMain.handle(IPC.mcpOAuthLogin, async (_event, input: import("@aiclaw/agent-client").MCPOAuthInput) => {
    const result = await sessions.mcpOAuthLogin(input);
    if (result.authorizationUrl) await shell.openExternal(result.authorizationUrl);
    return { ...result, authorizationUrl: undefined };
  });
  ipcMain.handle(IPC.mcpOAuthStatus, (_event, url: string) => sessions.mcpOAuthStatus(url));
  ipcMain.handle(IPC.mcpOAuthLogout, (_event, url: string) => sessions.mcpOAuthLogout(url));
  ipcMain.handle(IPC.mcpProbe, (_event, server: McpServer) => sessions.probeMcp(server));

  // 对话里点一个文件名就打开它。路径来自模型输出，所以校验全在主进程做：
  // 基准是当前会话的工作区，可执行的那几类只「在访达里显示」，凭据目录拒绝。
  ipcMain.handle(IPC.workspaceReveal, (_event, path: string) => revealWorkspace(path));
  ipcMain.handle(IPC.workspaceFiles, async (_event, input: {sessionId:string;path:string;query:string}) => {
    const session = (await sessions.listSessions()).find(session => session.id === input.sessionId && !session.archivedAt);
    if (!session) throw new Error(tr("找不到文件所属的会话。"));
    return workspaceFiles(session.workdir,input.path,input.query,[store.dataDir]);
  });
  ipcMain.handle(IPC.memoryRead, async (_event, sessionId = "") => {
    const global = readMemoryDocument(store.memoryFile, [store.dataDir]);
    if (!sessionId) return { global, workspace: null };
    const session = (await sessions.listSessions()).find(session => session.id === sessionId && !session.archivedAt);
    if (!session) throw new Error(tr("找不到记忆所属的会话。"));
    const workspace = session.workdir ? readMemoryDocument(join(session.workdir, ".aiclaw", "memory.md"), [store.dataDir]) : null;
    return { global, workspace };
  });
  ipcMain.handle(IPC.memorySave, async (_event, input: import("../shared/types.js").MemorySaveInput) => {
    if (input.scope === "global") return saveMemoryDocument(store.memoryFile, store.homeDir, [store.dataDir], input);
    if (input.scope !== "workspace") throw new Error(tr("记忆范围无效。"));
    const session = (await sessions.listSessions()).find(session => session.id === input.sessionId && !session.archivedAt);
    if (!session?.workdir) throw new Error(tr("找不到记忆所属的会话。"));
    return saveMemoryDocument(join(session.workdir, ".aiclaw", "memory.md"), session.workdir, [store.dataDir], input);
  });
  ipcMain.handle(IPC.memoryImportRead, async () => {
    const result = await dialog.showOpenDialog({properties:["openFile"],filters:[{name:"Memory",extensions:["md","markdown","txt"]}]});
    if (result.canceled || !result.filePaths[0]) return null;
    const preview = readTextPreview(result.filePaths[0], {base:store.homeDir,protectedPaths:[store.dataDir]});
    if (!preview) throw new Error(tr("请选择 UTF-8 文本或 Markdown 文件。"));
    return {path:preview.path,content:preview.content};
  });
  ipcMain.handle(IPC.filePreviewLayout, (_event, open: boolean) => {
    if (!mainWindow || mainWindow.isDestroyed()) return;
    if (open) {
      if (previewWindowBounds || mainWindow.isMaximized() || mainWindow.isFullScreen()) return;
      const bounds = mainWindow.getBounds(), area = screen.getDisplayMatching(bounds).workArea;
      const width = Math.min(bounds.width + 730, area.width);
      previewWindowBounds = { x: bounds.x, width: bounds.width };
      mainWindow.setBounds({ x: Math.max(area.x, Math.min(bounds.x, area.x + area.width - width)), width });
    } else if (previewWindowBounds) {
      const bounds = mainWindow.getBounds(), area = screen.getDisplayMatching(bounds).workArea;
      const width = Math.min(previewWindowBounds.width, area.width);
      mainWindow.setBounds({ x: Math.max(area.x, Math.min(previewWindowBounds.x, area.x + area.width - width)), width });
      previewWindowBounds = null;
    }
  });
  ipcMain.handle(IPC.attachmentList, (_event, sessionId: string) => sessions.attachments.list(sessionId));
  ipcMain.handle(IPC.attachmentSaveOriginal, async (event, sessionId: string, id: string) => {
    const window = BrowserWindow.fromWebContents(event.sender);
    if (!window) return;
    const { name, bytes } = await sessions.attachments.original(sessionId, id);
    const result = await dialog.showSaveDialog(window, { defaultPath: name.split(/[\\/]/).pop() });
    if (!result.canceled && result.filePath) await writeFile(result.filePath, bytes);
  });
  ipcMain.handle(IPC.attachmentStage, (_event, input: unknown) => sessions.attachments.stage(input));
  let previewSessions: ReturnType<typeof sessions.listSessions> | undefined;
  ipcMain.handle(IPC.filePreview, async (_event, input: { path: string; sessionId: string; version?: string }) => {
    // Several open previews may check in the same tick. Share the in-flight lookup.
    previewSessions ??= sessions.listSessions().finally(() => { previewSessions = undefined; });
    const session = (await previewSessions).find(session => session.id === input.sessionId && !session.archivedAt);
    if (!session) throw new Error(tr("找不到预览文件所属的会话。"));
    try {
      return readTextPreview(input.path, { base: session.workdir, protectedPaths: [store.dataDir] }, input.version);
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code;
      if (code === "ENOENT" || code === "ENOTDIR") throw new Error(tr("找不到预览文件：{path}", { path: input.path }));
      if (code === "EACCES" || code === "EPERM") throw new Error(tr("无法读取预览文件，请检查权限：{path}", { path: input.path }));
      throw error;
    }
  });
  async function fileWorkspace(sessionId?: string): Promise<string> {
    if (!sessionId) return sessions.currentWorkspace();
    const session = (await sessions.listSessions()).find(session => session.id === sessionId && !session.archivedAt);
    if (!session) throw new Error(tr("找不到预览文件所属的会话。"));
    return session.workdir;
  }
  ipcMain.handle(IPC.workspaceGit, async (_event, sessionId: string, input: import("../shared/types.js").WorkspaceGitInput) => {
    if (typeof sessionId !== "string" || !sessionId || !input) throw new Error(tr("Git 工作区不可读取。"));
    return workspaceGit(await fileWorkspace(sessionId), input, [store.dataDir]);
  });
  ipcMain.handle(IPC.fileExistingOutputs, async (_event, sessionId: string, paths: string[]) =>
    sessionId ? existingWorkspaceFiles(paths, { base: await fileWorkspace(sessionId), protectedPaths: [store.dataDir] }) : [],
  );
  ipcMain.handle(IPC.fileOpen, async (_event, path: string, sessionId?: string) =>
    openFromChat(path, { base: await fileWorkspace(sessionId), protectedPaths: [store.dataDir] }),
  );
  ipcMain.handle(IPC.fileMedia, async (_event, path: string, sessionId?: string) =>
    readMedia(path, { base: await fileWorkspace(sessionId), protectedPaths: [store.dataDir] }),
  );
  ipcMain.handle(IPC.audioStage, (_event, input: { name: string; data: string }) =>
    stageAudio(input.name, input.data, join(store.dataDir, "attachments", "audio")),
  );

  ipcMain.handle(IPC.diagnosticsNetwork, () => sessions.networkDiagnostics());
  const readDiagnostics = (): string => {
    const config = store.readConfig();
    return buildReport(
      {
        version: app.getVersion(),
        electron: process.versions.electron ?? "",
        node: process.versions.node ?? "",
        platform: process.platform,
        arch: process.arch,
        paths: {
          [tr("日志")]: logFile.directory,
          [tr("应用数据")]: app.getPath("userData"),
          [tr("技能与记忆")]: store.homeDir,
          [tr("模型配置库")]: store.appDbPath,
          // 工作区是按会话来的，这里给的是当前那个会话的。
          [tr("当前会话工作区")]: sessions.currentWorkspace() || tr("（未设置）"),
        },
        runtime: {
          [tr("状态")]: sessions.running ? "ready" : "stopped",
          // 只给 id：名字与端点在库里，Key 更不能出现在这儿。
          [tr("模型服务")]: config.providerId ? `#${config.providerId}` : tr("（未选）"),
          [tr("模型")]: config.model,
          [tr("审批档位")]: config.profile,
        },
        mounts: sessions.lastMounts(),
      },
      diagnostics.all(),
    );
  };
  ipcMain.handle(IPC.diagnosticsRead, readDiagnostics);
  ipcMain.handle(IPC.diagnosticsExport, async () => {
    const result = await dialog.showSaveDialog({
      defaultPath: join(app.getPath("downloads"), `AIClaw-diagnostics-${app.getVersion()}.zip`),
      filters: [{ name: "ZIP", extensions: ["zip"] }],
    });
    if (result.canceled || !result.filePath) return null;
    await writeFile(result.filePath, buildDiagnosticsArchive(readDiagnostics(), diagnostics.all()), { mode: 0o600 });
    return result.filePath;
  });

  ipcMain.handle(IPC.skillList, () => skills.list());
  ipcMain.handle(IPC.skillToggle, (_event, input: { id: string; enabled: boolean }) =>
    skills.setEnabled(input.id, input.enabled),
  );
  ipcMain.handle(IPC.skillDelete, (_event, id: string) => skills.remove(id));
  ipcMain.handle(IPC.skillOpenDir, async () => {
    // 建出来再打开：目录不存在时 openPath 会静默失败，用户以为点了没反应。
    mkdirSync(skills.dir, { recursive: true });
    await shell.openPath(skills.dir);
    return skills.dir;
  });
  ipcMain.handle(IPC.groupRead, () => store.readGroups());
  ipcMain.handle(IPC.groupCollapse, (_event, input: { groupId: string; collapsed: boolean }) =>
    store.setGroupCollapsed(String(input.groupId), input.collapsed === true),
  );
  ipcMain.handle(IPC.projectSave, async (_event, input: ProjectInput) => {
    const project = normalizeProject(input);
    if (project.directories.some(path => !isAbsolute(path) || path.includes("\0"))) throw new Error("Project directories must be absolute paths");
    const sessionsForProjects = project.id?.startsWith("workspace:") ? await sessions.listSessions() : [];
    const current = store.readGroups();
    const id = project.id || `p_${randomUUID()}`;
    const next = {id, name: project.name, directories: project.directories};
    const groups = current.groups.some(group => group.id === id) ? current.groups.map(group => group.id === id ? next : group) : [...current.groups, next];
    // Adopting an existing workspace bucket preserves its conversations as project members.
    const assignments = {...current.assignments};
    if (!current.groups.some(group => group.id === id) && id.startsWith("workspace:")) {
      const path = id.slice("workspace:".length);
      for (const session of sessionsForProjects) { if (session.workdir === path && !current.groups.some(group => Array.isArray(group.directories) && group.id === assignments[session.id])) assignments[session.id] = id; }
    }
    return store.writeGroups({groups, assignments});
  });
  ipcMain.handle(IPC.groupCreate, (_event, name: string) => {
    const current = store.readGroups();
    const group = { id: `g_${Date.now().toString(36)}`, name: name.trim() || tr("新分组") };
    return store.writeGroups({ groups: [...current.groups, group], assignments: current.assignments });
  });
  ipcMain.handle(IPC.groupRename, (_event, input: { groupId: string; name: string }) => {
    const current = store.readGroups();
    return store.writeGroups({
      groups: current.groups.map((group) =>
        group.id === input.groupId ? { ...group, name: input.name.trim() || group.name } : group,
      ),
      assignments: current.assignments,
    });
  });
  ipcMain.handle(IPC.groupDelete, (_event, groupId: string) => {
    const current = store.readGroups();
    // 删分组不删会话：成员回到「未分组」。反过来做用户会丢对话记录。
    const assignments = Object.fromEntries(
      Object.entries(current.assignments).filter(([, id]) => id !== groupId),
    );
    return store.writeGroups({
      groups: current.groups.filter((group) => group.id !== groupId),
      assignments,
    });
  });
  ipcMain.handle(
    IPC.sessionAssign,
    (_event, input: { sessionId: string; groupId: string | null }) => {
      const current = store.readGroups();
      const assignments = { ...current.assignments };
      if (input.groupId) assignments[input.sessionId] = input.groupId;
      else delete assignments[input.sessionId];
      return store.writeGroups({ groups: current.groups, assignments });
    },
  );

  ipcMain.handle(IPC.profileList, () => SessionManager.profiles());

  ipcMain.handle(
    IPC.approvalRespond,
    (_event, payload: { id: string; approved: boolean; scope?: "once" | "session" }) => {
      const request = pendingApprovals.get(payload.id);
      if (!request) {
        // 审批已经超时或那一轮已被中断。静默返回而不是抛错：
        // 用户点了一下没反应比弹一个看不懂的错误好。
        return false;
      }
      pendingApprovals.delete(payload.id);
      pendingPayloads.delete(payload.id);
      sessions.approve(request, payload.approved, payload.scope);
      return true;
    },
  );

  ipcMain.handle(IPC.approvalPending, () => [...pendingPayloads.values()]);
  ipcMain.handle(IPC.questionPending, () => [...pendingQuestions.values()].map((entry) => entry.payload));
  ipcMain.handle(IPC.questionRespond, (_event, payload: { id: string; answer: QuestionAnswer }) => {
    const entry = pendingQuestions.get(payload.id);
    // 这一轮已经结束或被中断：内核那边不等了，静默返回。
    if (!entry) return false;
    pendingQuestions.delete(payload.id);
    const answer = payload.answer ?? {};
    entry.question.respond({
      selected: Array.isArray(answer.selected) ? answer.selected.filter((item) => typeof item === "string").slice(0, 10) : [],
      text: typeof answer.text === "string" ? answer.text.slice(0, 4000) : "",
      skipped: answer.skipped === true,
    });
    return true;
  });
  ipcMain.handle(IPC.usageSummary, (_event, days: unknown) =>
    sessions.usageSummary(typeof days === "number" && days > 0 ? Math.min(Math.trunc(days), 366) : 30),
  );

  ipcMain.handle(IPC.pickDirectory, async () => {
    if (!mainWindow) return null;
    const result = await dialog.showOpenDialog(mainWindow, {
      properties: ["openDirectory", "createDirectory"],
      title: tr("选择 Agent 的工作目录"),
    });
    return result.canceled ? null : (result.filePaths[0] ?? null);
  });
}

// 模型经 schedule_* 工具建、列、删定时任务。
sessions.on("schedule", ({ request, respond, fail }) => {
  try {
    respond({ text: scheduler.handleModelRequest(request) });
  } catch (error) {
    fail(error instanceof Error ? error.message : String(error));
  }
});

sessions.on("event", (method, params) => {
  if (method === "host/requestCancelled") {
    const id = String((params as { id: string | number }).id);
    pendingApprovals.delete(id);
    pendingPayloads.delete(id);
    pendingQuestions.delete(id);
  }
  if (method === "turn/completed") {
    const done = params as { sessionId?: string; turnId?: string; error?: string } | undefined;
    if (done?.sessionId) configuration.clear(done.sessionId, done.turnId);
    if (done?.sessionId) scheduler.onTurnCompleted(done.sessionId, done.error, done.turnId);
  }
  // 一轮结束（完成、失败、中断）时，它还没回应的审批就作废了：内核那边已经
  // 不等了。不清的话渲染层重新加载后会把它们当成待办再弹一遍。
  if (method === "turn/completed") {
    const { sessionId, turnId } = (params as { sessionId?: string; turnId?: string } | undefined) ?? {};
    for (const [id, request] of pendingApprovals) {
      if (request.sessionId === sessionId && request.turnId === turnId) {
        pendingApprovals.delete(id);
        pendingPayloads.delete(id);
      }
    }
    for (const [id, entry] of pendingQuestions) {
      if (entry.payload.sessionId === sessionId && entry.payload.turnId === turnId) pendingQuestions.delete(id);
    }
  }
  push(IPC.onAgentEvent, { method, params });
});

sessions.on("approval", (request) => {
  const key = String(request.id);
  pendingApprovals.set(key, request);
  const payload: ApprovalPayload = {
    id: key,
    sessionId: request.sessionId,
    turnId: request.turnId,
    kind: request.kind,
    title: request.title,
    detail: request.detail,
    cwd: request.cwd,
    reason: request.reason,
    scopePath: request.scopePath,
  };
  pendingPayloads.set(key, payload);
  push(IPC.onApproval, payload);
});

sessions.on("browserBridge", (view) => push(IPC.onBrowserBridge, view));
sessions.subscribeComputer(state => {
  push(IPC.onComputerStatus, state);
  computerOverlay?.update(state);
});

sessions.on("userInput", (question) => {
  const payload: QuestionPayload = {
    id: String(question.id),
    sessionId: question.request.sessionId,
    turnId: question.request.turnId,
    question: question.request.question,
    options: question.request.options ?? [],
    multiSelect: question.request.multiSelect === true,
    at: Date.now(),
  };
  pendingQuestions.set(payload.id, { question, payload });
  push(IPC.onQuestion, payload);
});

sessions.on("status", (state, detail) => {
  logApp(`运行时 ${state}${detail ? `：${detail}` : ""}`);
  // 运行时停了，所有待回应的审批都作废。
  if (state !== "ready" && state !== "starting") {
    try { scheduler.runtimeStopped(); }
    catch (error) { logApp(`Recover scheduled tasks: ${String(error)}`); }
    pendingApprovals.clear();
    pendingPayloads.clear();
    pendingQuestions.clear();
    configuration.clear();
  }
  push(IPC.onRuntimeStatus, { state, detail });
});

// 单实例：两个实例会同时写同一个会话目录，互相踩。
if (!app.requestSingleInstanceLock()) {
  app.quit();
} else {
  // 与 Electron 和首屏加载并行；会话和命令复用同一次登录环境探测。
  void toolPath(homedir()).catch(error => logApp(`登录环境预热失败：${String(error)}`));
  app.on("second-instance", () => {
    if (mainWindow) {
      if (mainWindow.isMinimized()) mainWindow.restore();
      mainWindow.focus();
    }
  });

  void app.whenReady().then(() => {
    applyAppIcon();
    // 技能与记忆从 userData 搬到 ~/.aiclaw。只搬一次，目标已存在就跳过。
    store.migrateHomeData();
    store.migrateSkills();
    setCurrentLocale(normalizeLocale(store.readConfig().language));
    registerIpc();
    createWindow();
    computerOverlay = new ComputerOverlay({
      platform: process.platform,
      displays: () => screen.getAllDisplays(),
      toDip: frame => screen.screenToDipRect(null, frame),
      readBounds: activity => sessions.computerWindowBounds(activity),
      sendStatus: (window, state) => window.webContents.send(IPC.onComputerOverlayStatus, state),
      control: action => sessions.controlComputer(action),
      translate: source => tr(source),
      createWindow: () => new BrowserWindow({
        width: 370, height: 58, show: false, frame: false, alwaysOnTop: true,
        resizable: false, minimizable: false, maximizable: false, skipTaskbar: true,
        title: "AIClaw Desktop Control", backgroundColor: "#252a32",
        webPreferences: { preload: join(here, "../preload/computer-overlay.cjs"), contextIsolation: true, nodeIntegration: false, sandbox: true },
      }),
      loadWindow: window => process.env.VITE_DEV_SERVER_URL
        ? window.loadURL(new URL("computer-overlay.html", process.env.VITE_DEV_SERVER_URL).href)
        : window.loadFile(join(here, "../renderer/computer-overlay.html")),
    });
    computerOverlay.update(sessions.computerStatus());
    installAppMenu();
    if (!globalShortcut.register(computerStopShortcut, () => {
      void sessions.controlComputer("stop").catch(error => logApp(`停止桌面操作失败：${String(error)}`));
    })) logApp("桌面停止快捷键已被占用，请使用应用内停止按钮");
    void bundledCuaExecutable().catch(error => logApp(`内置 Cua Driver 未就绪：${String(error)}`));
    runtimes.start();
    void sessions.syncBrowserBridge();
    scheduler.start();
    app.on("activate", () => {
      if (!mainWindow) createWindow();
    });
  });

  app.on("window-all-closed", () => {
    if (process.platform !== "darwin") app.quit();
  });

  let quitting = false;
  app.on("before-quit", event => {
    if (quitting) return;
    event.preventDefault();
    quitting = true;
    globalShortcut.unregister(computerStopShortcut);
    computerOverlay?.dispose();
    // 让 claw-agent 有机会落盘会话再退出。
    commands.stopAll();
    scheduler.stop();
    runtimes.stop();
    void sessions.stop().finally(() => app.quit());
  });
}
