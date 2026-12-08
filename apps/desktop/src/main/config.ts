import { app } from "electron";
import { cpSync, existsSync, mkdirSync, readFileSync, writeFileSync, rmSync } from "node:fs";
import { join } from "node:path";
import { homedir } from "node:os";
import type { ReasoningSummary } from "@aiclaw/agent-client";

import { DEFAULT_CONFIG, normalizeConfig } from "./config-defaults.js";
import { migrateSkillDir } from "./skill-migrate.js";

/**
 * config.json 只放非敏感配置，明文，用户可以直接看、直接改。
 *
 * 模型 Key 不在这里：它随模型服务存在 ~/.aiclaw/aiclaw.db（见 appDbPath），
 * 由内核按 providerId 查用，不经协议帧。出问题时用户能把 config.json 发给
 * 别人看，诊断包同理只带它。
 */

/** 一个角色用哪个模型。providerId 为 0 表示没配。 */
export interface RoleModelConfig {
  providerId: number;
  model: string;
}

export interface RoleConfig {
  vision: RoleModelConfig;
  stt: RoleModelConfig;
  tts: RoleModelConfig;
  image: RoleModelConfig;
}

export interface AppConfig {
  systemProxy: boolean;
  theme: import("../shared/themes.js").Theme;
  font: import("../shared/typography.js").Font;
  fontSize: import("../shared/typography.js").FontSize;
  presets: import("../shared/presets.js").PromptPreset[];
  /** 界面语言。新装默认英文，见 shared/i18n.ts。 */
  language: "en" | "zh-CN";
  /** 新会话默认用的模型服务 id（aiclaw.db 里 providers 表的主键）；0 表示没选。 */
  providerId: number;
  model: string;
  /**
   * 对话之外的角色模型：看图、听写、朗读、画图。
   *
   * 每个角色独立配，没配的那个角色对应的工具不会注册——给模型一个用不了的
   * 工具，它会调、会失败、会重试，而失败原因它无从修复。
   */
  roles: RoleConfig;
  reasoningEffort: string;
  reasoningSummary: ReasoningSummary;
  /**
   * 模型的上下文窗口（token）。内核据此在撑满之前主动压缩历史。
   * 0 表示不知道：那时只能等上游报「超出上下文」再被动压缩，白花一次请求。
   * 端点不一定提供按模型查窗口的接口，所以也允许在这里由用户填。
   */
  contextWindow: number;
  /**
   * 桌面审批策略：auto 默认，always 严格，bypass 全部放行。
   * 旧 on-write / never 配置由 normalizeConfig 迁入 auto。
   */
  profile: "auto" | "always" | "bypass";
  /**
   * 没经过确认的命令跑不跑在 macOS 沙箱里。默认开。
   *
   * 关掉的唯一理由是「某个命令被沙箱挡了而我确定它没问题」——留这个开关
   * 是为了不让人卡死在这儿，不是给日常用的。Windows 上没有这一层。
   */
  sandboxCommands: boolean;
  /** 会话记录保留天数；0 表示不自动清理。 */
  retentionDays: number;
  /**
   * 代码模式：把工具收进一个 exec 工具，模型写 JavaScript 调用它们。
   *
   * 默认关。工具多的时候省的是**开局就占掉的上下文地板**，以及来回次数；
   * 代价是模型得会写对代码——所以交给用户按自己用的模型来定。
   */
  codeMode: boolean;
  /**
   * 浏览器工具：应用开一个独立的浏览器窗口，模型按元素编号打开、点、填、读。
   *
   * 默认关。它只碰那一个窗口（比 computer use 小得多），但打开网址仍要确认。
   */
  browser: boolean;
  /**
   * 浏览器工具在哪儿干活：AIClaw 自己的窗口（builtin），或者用户自己的 Chrome / Edge
   *（extension，经「AIClaw 浏览器助手」扩展，在后台标签页里、用用户的登录态）。
   */
  browserBackend: "builtin" | "extension";
  /** 与浏览器扩展配对的密钥。第一次选「用我的浏览器」时生成；空表示还没生成。 */
  browserPairToken: string;
}

/** 用户自己配的 MCP server。 */
export interface McpServer {
 oauth?: boolean;
 oauthClientId?: string;
 oauthScope?: string;
 oauthRedirectPort?: number;
  id: string;
  /** 界面上显示的名字，也用作工具名前缀。 */
  label: string;
  transport: "stdio" | "http";
  /** stdio：可执行文件与参数。 */
  command?: string;
  args?: string[];
  /** stdio：追加到子进程环境的变量。 */
  env?: Record<string, string>;
  /** http：server 地址。 */
  url?: string;
  /** http：附加到每条请求的头，鉴权走这里。 */
  headers?: Record<string, string>;
  enabled: boolean;
}

/** 用户自建的会话分组，像文件夹。 */
export interface SessionGroup {
  id: string;
  name: string;
  directories?: string[];
}

export interface SessionGroups {
  groups: SessionGroup[];
  /** 会话 id → 分组 id。不在表里的会话就是「未分组」（渠道会话是「渠道会话」）。 */
  assignments: Record<string, string>;
  /** 分组 id → 是否折叠。没记的：渠道会话默认折叠，其它默认展开。 */
  collapsed: Record<string, boolean>;
  /** 分组 id → 上次展开看过的时间（毫秒）。折叠时据此数「有几个会话有新消息」。 */
  seenAt: Record<string, number>;
}

export class ConfigStore {
  private readonly dir: string;
  private readonly configPath: string;

  constructor(dir = app.getPath("userData")) {
    this.dir = dir;
    this.configPath = join(dir, "config.json");
    mkdirSync(this.dir, { recursive: true });
  }

  /** claw-agent 的数据目录（会话文件）。指向应用自己的数据目录，纳入保留策略。 */
  get agentHome(): string {
    const home = join(this.dir, "agent-home");
    mkdirSync(home, { recursive: true });
    return home;
  }

  readConfig(): AppConfig {
    if (!existsSync(this.configPath)) return { ...DEFAULT_CONFIG };
    try {
      const raw = JSON.parse(readFileSync(this.configPath, "utf8")) as Partial<AppConfig>;
      // 用默认值兜底而不是整份丢弃：用户手改坏一个字段不该让整个应用回到未配置状态。
      return normalizeConfig({ ...DEFAULT_CONFIG, ...raw });
    } catch {
      return { ...DEFAULT_CONFIG };
    }
  }

  writeConfig(patch: Partial<AppConfig>): AppConfig {
    const next = normalizeConfig({ ...this.readConfig(), ...patch });
    writeFileSync(this.configPath, `${JSON.stringify(next, null, 2)}\n`, "utf8");
    return next;
  }

  // ---------- 自定义 MCP server ----------

  private get mcpPath(): string {
    return join(this.dir, "mcp-servers.json");
  }

  readMcpServers(): McpServer[] {
    if (!existsSync(this.mcpPath)) return [];
    try {
      const raw = JSON.parse(readFileSync(this.mcpPath, "utf8")) as unknown;
      return Array.isArray(raw) ? (raw as McpServer[]) : [];
    } catch {
      return [];
    }
  }

  writeMcpServers(servers: McpServer[]): McpServer[] {
    writeFileSync(this.mcpPath, `${JSON.stringify(servers, null, 2)}\n`, "utf8");
    return servers;
  }

  // ---------- 本地技能与长期记忆 ----------

  /**
   * 用户自己看得见、改得动的那部分数据放这里，不放 userData。
   *
   * 技能和长期记忆都是**用户要用编辑器打开的东西**：技能是他写的 SKILL.md，
   * 记忆是他想让模型一直记住的几句话。埋在
   * `~/Library/Application Support/aiclaw/` 里等于藏起来——那个路径要先
   * 知道它存在才找得到，Finder 默认还不显示资源库。`~/.aiclaw/` 与
   * `~/.claude/`、`~/.codex/` 是同一个位置感，`cd ~/.aiclaw` 就到了。
   *
   * 会话库、配置、凭据仍在 userData：那些是应用的内部状态，不该邀请用户去改。
   */
  /**
   * 应用数据目录（会话库、配置、凭据都在这儿）。
   *
   * 暴露出来是给「敏感路径」用的：这个目录要作为硬拒绝名单下发给内核。
   */
  get dataDir(): string {
    return this.dir;
  }

  get homeDir(): string {
    const dir = join(homedir(), ".aiclaw");
    mkdirSync(dir, { recursive: true });
    return dir;
  }

  /**
   * 技能目录：一个子目录一个技能，里面放 SKILL.md。
   *
   * 用 `~/.agents/skills`——`npx skills add -g` 装的「通用」位置，Codex、Cursor、
   * Gemini CLI 等直接读它。在这里装的技能别的工具也能用，反过来也一样，不用各装一份。
   * 早先是 `~/.aiclaw/skills`，启动时搬过来（见 migrateSkills）。
   */
  get skillsDir(): string {
    return join(homedir(), ".agents", "skills");
  }

  /** 旧的技能目录（3.6.5 及以前）。 */
  get legacySkillsDir(): string {
    return join(this.homeDir, "skills");
  }

  /**
   * 技能的开关状态。放在我们自己的目录里而不是 `~/.agents/skills` 下：那是好几个
   * 工具共用的目录，AIClaw 里关掉一个技能不该往里面写东西。
   */
  get skillStatePath(): string {
    return join(this.homeDir, "skills-disabled.json");
  }

  /** 长期记忆文件。 */
  get memoryFile(): string {
    return join(this.homeDir, "memory.md");
  }

  /**
   * 模型服务配置库（SQLite）。
   *
   * 位置沿用 AIClaw 旧版的 ~/.aiclaw/aiclaw.db：用户升级上来，之前配好的
   * 端点、Key、模型清单原样可用。读写都在内核那边（claw-agent 的 providers 包），
   * 宿主只把路径传过去。
   */
  get appDbPath(): string {
    return join(this.homeDir, "aiclaw.db");
  }

  /**
   * 把旧位置（userData 下）的技能与记忆搬到 ~/.aiclaw。
   *
   * 只在目标不存在时搬，**搬完不删原件**：万一搬错了还能翻回去，而且它们
   * 占不了多少地方。搬不动不报错——技能没跟过来是「少几个技能」，
   * 让应用因此起不来才是真故障。
   */
  migrateHomeData(): void {
    const moves: [string, string][] = [
      [join(this.dir, "skills"), this.legacySkillsDir],
      [join(this.dir, "memory.md"), this.memoryFile],
    ];
    for (const [from, to] of moves) {
      if (!existsSync(from) || existsSync(to)) continue;
      try {
        cpSync(from, to, { recursive: true });
      } catch {
        // 忽略：见上面的说明。
      }
    }
  }

  /** 把 `~/.aiclaw/skills` 里的技能搬进 `~/.agents/skills`，见 skill-migrate.ts。 */
  migrateSkills(): { moved: string[]; disabled: string[] } {
    return migrateSkillDir(this.legacySkillsDir, this.skillsDir, this.skillStatePath);
  }

  // ---------- 会话分组 ----------

  private get groupsPath(): string {
    return join(this.dir, "session-groups.json");
  }

  /**
   * 分组存在宿主这边，不进 claw-agent 的会话存档。
   *
   * 分组是界面上的归档方式，内核不该知道有「文件夹」这回事；放这边还省得
   * 每改一次归属就去重写一个会话文件。代价是删会话时要顺手清掉归属，
   * 见 pruneGroupAssignments。
   */
  readGroups(): SessionGroups {
    const empty: SessionGroups = { groups: [], assignments: {}, collapsed: {}, seenAt: {} };
    if (!existsSync(this.groupsPath)) return empty;
    try {
      const raw = JSON.parse(readFileSync(this.groupsPath, "utf8")) as Partial<SessionGroups>;
      const record = <T>(value: unknown): Record<string, T> =>
        value && typeof value === "object" ? (value as Record<string, T>) : {};
      return {
        groups: Array.isArray(raw.groups) ? raw.groups : [],
        assignments: record<string>(raw.assignments),
        collapsed: record<boolean>(raw.collapsed),
        seenAt: record<number>(raw.seenAt),
      };
    } catch {
      return empty;
    }
  }

  /**
   * 写分组文件。**没给的字段沿用原来的**：各处调用只关心自己改的那一项
   *（分组、归属、折叠），整个对象重写的话别的字段会被悄悄冲掉。
   */
  writeGroups(next: Partial<SessionGroups>): SessionGroups {
    const merged = { ...this.readGroups(), ...next };
    writeFileSync(this.groupsPath, `${JSON.stringify(merged, null, 2)}\n`, "utf8");
    return merged;
  }

  /** 折叠 / 展开一个分组；展开（或折叠时）同时记下「看过了」。 */
  setGroupCollapsed(groupId: string, collapsed: boolean): SessionGroups {
    const current = this.readGroups();
    return this.writeGroups({
      collapsed: { ...current.collapsed, [groupId]: collapsed },
      seenAt: { ...current.seenAt, [groupId]: Date.now() },
    });
  }

  /**
   * 丢掉指向已不存在会话的归属记录。
   *
   * 不清的话，删掉的会话会以「幽灵成员」的形式一直留在分组里：界面上看不见，
   * 但分组计数是错的。每次列会话时顺手清一遍，比在删除路径上补更不容易漏。
   */
  pruneGroupAssignments(existingSessionIds: string[]): SessionGroups {
    const current = this.readGroups();
    const alive = new Set(existingSessionIds);
    const groupIds = new Set(current.groups.map((group) => group.id));
    const assignments: Record<string, string> = {};
    for (const [sessionId, groupId] of Object.entries(current.assignments)) {
      // 分组被删掉时它的成员也要放回「未分组」，否则会话会整个消失在界面上。
      if (alive.has(sessionId) && groupIds.has(groupId)) assignments[sessionId] = groupId;
    }
    if (Object.keys(assignments).length === Object.keys(current.assignments).length) {
      return current;
    }
    return this.writeGroups({ groups: current.groups, assignments });
  }

  /**
   * 清空全部本地数据。
   *
   * 会话记录、凭据、配置一起清——分开清会留下「配置还在但凭据没了」
   * 这种让用户困惑的中间态。
   */
  purgeAll(): void {
    // credentials.bin 是早期版本存模型 Key 的地方，清数据时顺手带走。
    rmSync(join(this.dir, "credentials.bin"), { force: true });
    rmSync(this.configPath, { force: true });
    rmSync(this.appDbPath, { force: true });
    // 库里的凭据是用 secret.key 加密的；库没了它也没用，留着只是多一处要解释的东西。
    rmSync(join(this.homeDir, "secret.key"), { force: true });
    rmSync(join(this.homeDir, "mcp-oauth.enc"), { force: true });
    rmSync(this.groupsPath, { force: true });
    rmSync(this.mcpPath, { force: true });
    // ~/.agents/skills 是好几个工具共用的，清 AIClaw 的数据不碰它；只清我们自己的状态与旧目录。
    rmSync(this.skillStatePath, { force: true });
    rmSync(this.legacySkillsDir, { recursive: true, force: true });
    rmSync(this.memoryFile, { force: true });
    rmSync(join(this.dir, "agent-home"), { recursive: true, force: true });
  }
}
