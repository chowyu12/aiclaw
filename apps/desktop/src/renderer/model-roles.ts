/**
 * 模型能力标记的解析与筛选。
 *
 * 清单项写成 `名字#vision,image`，没有 `#` 的就是只做对话——旧版写下的清单
 * 原样可读。这份与 Go 侧 protocol/roles_marks.go 是同一套规则，改一边要改另一边。
 *
 * 单独成文件是为了能在 node 里直接测，同 model-choices.ts。
 */

import { tr } from "../shared/i18n.js";
import { availableProvider, channelLabel, usable } from "./model-choices.js";

export type ModelRole = "vision" | "stt" | "tts" | "image";

/** 全部角色，界面按它出勾选项与角色格。顺序与 Go 侧 KnownRoles 一致。 */
export const MODEL_ROLES: ModelRole[] = ["vision", "stt", "tts", "image"];

// 用 getter：每次读都按当前语言翻译（切换语言后 App 整树重挂，这里跟着变）。
export const ROLE_LABELS: Record<ModelRole, string> = {
  get vision() {
    return tr("看图");
  },
  get stt() {
    return tr("听写");
  },
  get tts() {
    return tr("朗读");
  },
  get image() {
    return tr("画图");
  },
};

/** 配置页上每个角色格的说明。 */
export const ROLE_HINTS: Record<ModelRole, string> = {
  get vision() {
    return tr("优先使用当前对话模型看图。若它不支持看图，可选择独立模型将图片转成文字。");
  },
  get stt() {
    return tr("把音频转成文字（transcribe_audio 工具）");
  },
  get tts() {
    return tr("把文字读成语音（speak 工具）");
  },
  get image() {
    return tr("按描述生成图片（generate_image 工具）");
  },
};

/** 一条清单项拆开之后的样子。 */
export interface ParsedModel {
  name: string;
  roles: ModelRole[];
  /** 上下文窗口（token）。0 表示不知道。 */
  context: number;
}

/** 把一条清单项拆成模型名、能力集与上下文窗口。 */
export function parseModelMark(entry: string): ParsedModel {
  let rest = entry.trim();
  let context = 0;

  // 窗口先切：`@` 一定在最后一段，而模型名里不会有它。
  const at = rest.indexOf("@");
  if (at >= 0) {
    const value = Number.parseInt(rest.slice(at + 1).trim(), 10);
    if (Number.isFinite(value) && value > 0) context = value;
    rest = rest.slice(0, at);
  }

  const hash = rest.indexOf("#");
  if (hash < 0) return { name: rest.trim(), roles: [], context };
  const roles: ModelRole[] = [];
  for (const mark of rest.slice(hash + 1).split(",")) {
    const role = mark.trim().toLowerCase() as ModelRole;
    // 不认识的标记丢掉而不是报错：清单是手写的。
    if (MODEL_ROLES.includes(role) && !roles.includes(role)) roles.push(role);
  }
  return { name: rest.slice(0, hash).trim(), roles, context };
}

/**
 * 把拆开的部分拼回一条清单项。
 *
 * 顺序固定（能力按 MODEL_ROLES 排、窗口在最后），同一份配置每次写出来都一样——
 * 否则每次同步都会让配置库无谓地变动。与 Go 侧 FormatModelMark 是同一套规则。
 */
export function formatModelMark(parsed: {
  name: string;
  roles: ModelRole[];
  context?: number;
}): string {
  let entry = parsed.name.trim();
  if (!entry) return "";
  const marks = MODEL_ROLES.filter((role) => parsed.roles.includes(role));
  if (marks.length > 0) entry += `#${marks.join(",")}`;
  if (parsed.context && parsed.context > 0) entry += `@${parsed.context}`;
  return entry;
}

/** 一条清单项带不带某个能力。 */
export function modelHasRole(entry: string, role: ModelRole): boolean {
  return parseModelMark(entry).roles.includes(role);
}

/** 一个能担任某角色的模型。 */
export interface RoleCandidate {
  providerId: number;
  providerName: string;
  model: string;
  /** 上下文窗口（token）。0 表示不知道。 */
  context: number;
}

type ModelRoute = {
  readonly unverifiedRoles?: readonly string[];
  readonly evidence?: { vision?: { source?: string } };
  readonly capabilities?: { vision?: string; contextWindow?: number };
};

// 两端共用同一份判定，名称推测仅用于提示，不作为可选能力。
export function modelSupport(roles: readonly ModelRole[], route?: ModelRoute) {
  const marks = roles.filter(role => !route?.unverifiedRoles?.includes(role));
  const vision = route?.unverifiedRoles?.includes("vision") && route.evidence?.vision?.source === "model-mark"
    ? undefined : route?.capabilities?.vision;
  const seesImages = vision === "supported" || (vision !== "unsupported" && marks.includes("vision"));
  const supportedRoles: ModelRole[] = marks.filter(role => role !== "vision");
  if (seesImages) supportedRoles.push("vision");
  return { marks, vision, seesImages, supportedRoles };
}

// RoleModel::resolve uses a separate API credential. Chat subscriptions can
// accept images directly, but cannot back an independent media tool.
export function supportsRoleTools(type?: string): boolean {
  return type !== "chatgpt-plan" && type !== "github-copilot";
}

type ProviderLike = {
  readonly type?: string;
  readonly modelRoutes?: Readonly<Record<string, ModelRoute>>;
  readonly id: number;
  readonly name: string;
  readonly enabled: boolean;
  readonly apiKeySet: boolean;
  readonly apiKeyOptional?: boolean;
  readonly googleCloudAuth?: boolean;
  readonly models: readonly string[];
};

// 渠道保留全部已启用项，能力判断复用选择器实际提供的模型，避免两份筛选规则漂移。
export function channelOptions<T extends ProviderLike>(
  providers: readonly T[], role: ModelRole | undefined, candidateIds: readonly number[],
) {
  const eligible = new Set(candidateIds);
  return providers.filter(p => p.enabled).map(provider => {
    let reason = "";
    if (!availableProvider(provider)) reason = "未配置凭据";
    else if (role && !supportsRoleTools(provider.type))
      reason = role === "vision" ? "订阅仅支持对话内看图" : "订阅不支持独立工具";
    else if (role && !eligible.has(provider.id))
      reason = provider.models.length ? "无此能力的模型" : "模型清单为空";
    return { provider, label: channelLabel(provider, providers), reason };
  });
}

/**
 * 列出能担任某个角色的模型。
 *
 * 与对话模型使用同一套服务可用性判断。
 */
export function roleCandidates(providers: readonly ProviderLike[], role: ModelRole): RoleCandidate[] {
  const found: RoleCandidate[] = [];
  for (const provider of providers) {
    if (!usable(provider) || !supportsRoleTools(provider.type)) continue;
    const providerName = channelLabel(provider, providers);
    for (const entry of provider.models) {
      const parsed = parseModelMark(entry);
      const route = provider.modelRoutes?.[parsed.name];
      if (!modelSupport(parsed.roles, route).supportedRoles.includes(role)) continue;
      found.push({
        providerId: provider.id,
        providerName,
        model: parsed.name,
        context: parsed.context || route?.capabilities?.contextWindow || 0,
      });
    }
  }
  return found;
}

/**
 * 按模型名猜它是干什么的。与内核的 GuessRolesByName 是同一套词表，这边只用来
 * 提醒：用户手勾时把 asr 勾成朗读、tts 勾成听写，两格挨着、名字又长，实际连着
 * 错了三次，而选反的角色一用就是一个莫名其妙的 400。
 */
export function guessRoleByName(model: string): ModelRole | null {
  const lower = model.toLowerCase().split("/").pop() ?? "";
  const has = (...words: string[]) => words.some((word) => lower.includes(word));
  if (has("-tts", "tts-", "speech-0", "text-to-speech")) return "tts";
  if (has("-asr", "asr-", "whisper", "transcribe", "speech-to-text")) return "stt";
  if (has("-image", "image-", "imagen", "dall-e", "flux", "wan2", "stable-diffusion", "z-image")) return "image";
  if (has("-vl-", "-vl", "vision")) return "vision";
  return null;
}

/**
 * 一条清单项的标记与它的名字有没有明显冲突。只管听写 / 朗读这一对：它们互斥，
 * 而且是唯一会被勾反的一对——一个模型既能看图又能画图并不矛盾。
 * 返回一句给人看的话，没冲突返回空串。
 */
export function markConflict(entry: string): string {
  const parsed = parseModelMark(entry);
  const guess = guessRoleByName(parsed.name);
  if (guess === "tts" && parsed.roles.includes("stt") && !parsed.roles.includes("tts")) {
    return tr("名字像朗读（TTS）模型，却勾了听写");
  }
  if (guess === "stt" && parsed.roles.includes("tts") && !parsed.roles.includes("stt")) {
    return tr("名字像听写（ASR）模型，却勾了朗读");
  }
  return "";
}
