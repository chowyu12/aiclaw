<script setup lang="ts">
import { MAX_DOCUMENT_ATTACHMENTS } from "../../shared/attachment-files";
import WorkPanel from "./WorkPanel.vue";
import BrandLogo from "./BrandLogo.vue";
import WorkspaceActivity from "./WorkspaceActivity.vue";
import WorkspaceWelcome from "./WorkspaceWelcome.vue";
import PromptPresets from "./PromptPresets.vue";
import { applyPreset, presetCandidates } from "../../shared/presets";
import { computed, nextTick, onUnmounted, ref, watch } from "vue";
import { actions, filterChoices, modelChoices, store } from "../store";
import { groupChoices } from "../model-choices";
import { describeError } from "../errors";
import { isChannelSession } from "../live-sessions";
import { checkpointDraft, draftFor, resetDraftHistory, stepDraft } from "../drafts";
import { t } from "../i18n";
import {
  classifyFile,
  readAudio,
  inlineText,
  inlineDocument,
  attachmentDisplayText,
  readImage,
  pastedImagePath,
  type Attachment,
  type AudioAttachment,
  type ImageAttachment,
  type TextAttachment,
} from "../attachments";
import ContextIndicator from "./ContextIndicator.vue";
import { groupTurns, turnBlocks, finalMessage, turnSources, stepsElapsed, type Turn } from "../turns";
import { activitySummary } from "../activity-summary";
import { renderAnswerMarkdown, renderMarkdown } from "../markdown";
import { formatMessageTime, fullMessageTime } from "../message-meta";
import { formatDuration as formatVoiceTime, MAX_SECONDS, VoiceRecorder } from "../voice";
import {
  activeReferences,
  applyMention,
  mentionCandidates,
  mentionQuery,
  mentionTitle,
  skillQuery,
  skillCandidates,
  applySkill,
} from "../mentions";
import type { AppConfigView, SessionSummaryView, SkillView } from "../../shared/types";
import StepsBlock from "./StepsBlock.vue";
import MessageIdentity from "./MessageIdentity.vue";
import FileReferences from "./FileReferences.vue";
import SearchSources from "./SearchSources.vue";
import ConfigurationCard from "./ConfigurationCard.vue";
import QuestionCard from "./QuestionCard.vue";

const props = defineProps<{ configured: boolean; workspaceLabel: string; restoringWorkspace: boolean }>();

const draft = computed({ get: () => draftFor(store.sessionId).text, set: value => { draftFor(store.sessionId).text = value; } });
const scroller = ref<HTMLElement | null>(null);
const modelOpen = ref(false);
const policyOpen = ref(false);
const focusedHistoryItem = computed(() => store.searchTarget?.sessionId === store.sessionId ? store.searchTarget : null);

async function scrollToEnd(): Promise<void> {
  await nextTick();
  const element = scroller.value;
  if (focusedHistoryItem.value) return;
  if (element) element.scrollTop = element.scrollHeight;
}

watch(
  () => store.timeline.length,
  () => void scrollToEnd(),
);
watch(
  // 流式增量不改变条目数量，所以还要盯住末尾那条的长度。
  () => {
    const last = store.timeline[store.timeline.length - 1];
    if (!last) return 0;
    return last.kind === "step" ? last.detail.length : last.text.length;
  },
  () => void scrollToEnd(),
);

// Completing a turn collapses its process and moves the final answer into place.
watch(() => store.busy, () => void scrollToEnd());

// ---------- 语音输入 ----------
//
// 点话筒开始录，再点一下停下、转成文字放进输入框（不直接发：听写会听错）。
// Esc 或点 × 丢掉这段。听写走「配置 → 多模态」里的听写模型。

const input = ref<HTMLTextAreaElement | null>(null);
const voiceState = ref<"idle" | "requesting" | "recording" | "transcribing">("idle");
const voiceError = ref("");
const voiceElapsed = ref(0);
const voiceLevel = ref(0);
let recorder: VoiceRecorder | null = null;
let voiceSession = "";
let voiceTimer: ReturnType<typeof setInterval> | undefined;

const sttReady = computed(() => Boolean(store.config?.roles?.stt?.providerId && store.config?.roles?.stt?.model));

const voiceTitle = computed(() => {
  if (voiceState.value === "recording") return t("再点一下结束录音，转成文字");
  if (voiceState.value === "transcribing") return t("正在听写…");
  return sttReady.value ? t("语音输入：点一下开始说话") : t("语音输入：先在「配置 → 多模态」里给「听写」选一个模型");
});

async function toggleVoice(): Promise<void> {
  voiceError.value = "";
  if (voiceState.value === "recording") return finishVoice();
  if (voiceState.value !== "idle") return;
  const sessionId = store.sessionId;
  if (!sttReady.value) {
    voiceError.value = t("还没有配听写模型：到「配置 → 多模态」里给「听写」选一个模型。");
    return;
  }
  const current = new VoiceRecorder();
  recorder = current;
  voiceSession = sessionId;
  voiceState.value = "requesting";
  try {
    const permission = (await window.aiclaw.voice.permission()) as string;
    if (recorder !== current) return;
    if (permission !== "granted") {
      voiceError.value = t("没有麦克风权限：到「系统设置 → 隐私与安全性 → 麦克风」里打开 AIClaw，然后重新打开应用。");
      cancelVoice();
      return;
    }
    await current.start();
  } catch (error) {
    current.cancel();
    if (recorder === current) {
      cancelVoice();
      voiceError.value = t("打不开麦克风：{error}", { error: describeError(error) });
    }
    return;
  }
  if (recorder !== current) {
    current.cancel();
    return;
  }
  voiceState.value = "recording";
  voiceElapsed.value = 0;
  voiceTimer = setInterval(() => {
    if (!recorder) return;
    voiceElapsed.value = recorder.elapsed();
    voiceLevel.value = recorder.level();
    if (voiceElapsed.value >= MAX_SECONDS) void finishVoice();
  }, 100);
}

async function finishVoice(): Promise<void> {
  clearInterval(voiceTimer);
  const current = recorder;
  const sessionId = voiceSession;
  recorder = null;
  voiceLevel.value = 0;
  if (!current) {
    voiceState.value = "idle";
    return;
  }
  voiceState.value = "transcribing";
  try {
    const recorded = await current.stop();
    if (!recorded) {
      voiceError.value = t("没有听到声音。检查一下麦克风，靠近一点再说一次。");
      return;
    }
    const text = ((await window.aiclaw.voice.transcribe(recorded.wav)) as string).trim();
    if (!text) {
      voiceError.value = t("没听出内容，再说一次试试。");
      return;
    }
    if (store.sessionId === sessionId) insertAtCursor(text);
    else {
      const target = draftFor(sessionId);
      checkpointDraft(target);
      target.text += (target.text ? "\n" : "") + text;
    }
  } catch (error) {
    voiceError.value = describeError(error);
  } finally {
    voiceState.value = "idle";
  }
}

function cancelVoice(): void {
  clearInterval(voiceTimer);
  recorder?.cancel();
  recorder = null;
  voiceLevel.value = 0;
  voiceState.value = "idle";
}

// 录音时 Esc 丢掉这段，焦点在不在输入框里都算。
function onVoiceKey(event: KeyboardEvent): void {
  if (event.key === "Escape" && voiceState.value === "recording") {
    event.preventDefault();
    cancelVoice();
  }
}
watch(voiceState, (state) => {
  if (state === "recording") window.addEventListener("keydown", onVoiceKey);
  else window.removeEventListener("keydown", onVoiceKey);
});
// 切走（换会话、去设置页）时别让麦克风一直开着。
onUnmounted(() => {
  window.removeEventListener("keydown", onVoiceKey);
  cancelVoice();
});

/** 把听写出来的字插到光标处；输入框里原来的字不动。 */
function insertAtCursor(text: string): void {
  const element = input.value;
  const value = draft.value;
  const start = element?.selectionStart ?? value.length;
  const end = element?.selectionEnd ?? value.length;
  const before = value.slice(0, start);
  const after = value.slice(end);
  const glue = before && !/\s$/.test(before) && /^[A-Za-z0-9]/.test(text) ? " " : "";
  rememberDraftEdit();
  draft.value = before + glue + text + after;
  void nextTick(() => {
    if (!element) return;
    const caret = before.length + glue.length + text.length;
    element.focus();
    element.setSelectionRange(caret, caret);
  });
}

// ---------- @ 引用会话 ----------
//
// 打 @ 弹出会话列表（按显示标题匹配，同分保留最近会话顺序），↑↓ 选、Enter / Tab 确定、
// Esc 关掉。选中插入「@标题 」并记下绑定；发送时只交还留在正文里的那几个。

const bindings = computed({ get: () => draftFor(store.sessionId).bindings, set: value => { draftFor(store.sessionId).bindings = value; } });
const slash = ref<ReturnType<typeof skillQuery>>(null);
const addOpen = ref(false);
const addButton = ref<HTMLButtonElement | null>(null);
const addOptions = ref<HTMLElement | null>(null);
const addSearch = ref<HTMLInputElement | null>(null);
const addPicker = ref<{ kind: "skill" | "session"; start: number; end: number } | null>(null);
const skillIndex = ref(0);
const skillMenu = ref<HTMLElement | null>(null);
const skillCatalog = ref<SkillView[]>([]);
const skillsLoading = ref(false);
const skillsError = ref("");
let skillRequest = 0;
const skillList = computed(() => skillCandidates(slash.value?.query ?? "", skillCatalog.value)
  .filter(skill => !store.sessionInfo?.skills || store.sessionInfo.skills.includes(skill.name)));

const presetsOpen = ref(false), presetDraft = ref("");
const slashList = computed(() => [
  ...skillList.value.map(skill => ({kind:"skill" as const, id:skill.id, name:skill.name, description:skill.description, skill})),
  ...(addPicker.value ? [] : presetCandidates(slash.value?.query ?? "", store.config?.presets ?? []).map(preset => ({kind:"preset" as const, id:`preset-${preset.slot}`, name:`/preset${preset.slot} · ${preset.title}`, description:preset.text, preset}))),
  ...(!addPicker.value && (!slash.value?.query || "presets".includes(slash.value.query.toLowerCase())) ? [{kind:"manage" as const,id:"presets",name:"/presets",description:t("管理常用提示词")}] : []),
]);
function pickSuggestion(index: number): void {
  const choice = slashList.value[index];
  if (!choice) return;
  if (choice.kind === "skill") {pickSkill(choice.skill);return;}
  const element = input.value;
  if (!element || !slash.value) return;
  const caret = element.selectionStart ?? draft.value.length;
  if (choice.kind === "manage") {
    presetDraft.value = draft.value.slice(0,slash.value.start) + draft.value.slice(caret);
    presetsOpen.value = true; closeSuggestions(); return;
  }
  const next = applyPreset(draft.value,slash.value.start,caret,choice.preset);
  rememberDraftEdit();
  draft.value = next.text;closeSuggestions();
  void nextTick(() => {element.focus();element.setSelectionRange(next.caret,next.caret);});
}

async function loadSkillCatalog(): Promise<void> {
  const ticket = ++skillRequest;
  skillsLoading.value = true; skillsError.value = ""; skillCatalog.value = [];
  try {
    const skills = await window.aiclaw.skills.list() as SkillView[];
    if (ticket === skillRequest) skillCatalog.value = skills;
  } catch (error) {
    if (ticket === skillRequest) skillsError.value = describeError(error);
  } finally { if (ticket === skillRequest) skillsLoading.value = false; }
}

function closeSuggestions(): void {
  slash.value = null; mention.value = null; addPicker.value = null; skillRequest++;
}

function updateSuggestions(): void {
  addOpen.value = false;
  if (addPicker.value) closeSuggestions();
  const found = input.value ? skillQuery(draft.value, input.value.selectionStart ?? draft.value.length) : null;
  if (found?.query !== slash.value?.query || found?.start !== slash.value?.start) skillIndex.value = 0;
  if (found && !slash.value) void loadSkillCatalog();
  slash.value = found;
  updateMention();
}

function pickSkill(skill: SkillView): void {
  const element = input.value;
  if (!element || !slash.value) return;
  const { text, start, end } = insertionRange(slash.value.start, element);
  const next = applySkill(text, start, end, skill.name);
  rememberDraftEdit();
  draft.value = next.text;
  closeSuggestions();
  void nextTick(() => { element.focus(); element.setSelectionRange(next.caret, next.caret); });
}

function onSkillKey(event: KeyboardEvent): boolean {
  if (!slash.value || event.isComposing || event.shiftKey) return false;
  if (event.key === "Escape") { event.preventDefault(); closeSuggestions(); return true; }
  if (!["ArrowDown", "ArrowUp", "Enter", "Tab"].includes(event.key)) return false;
  event.preventDefault();
  if (slashList.value.length) {
    if (event.key === "Enter" || event.key === "Tab") pickSuggestion(skillIndex.value < slashList.value.length ? skillIndex.value : 0);
    else {
      skillIndex.value = (skillIndex.value + (event.key === "ArrowDown" ? 1 : slashList.value.length-1)) % slashList.value.length;
      void nextTick(() => skillMenu.value?.querySelector('[aria-selected="true"]')?.scrollIntoView({block:"nearest"}));
    }
  }
  return true;
}

watch(() => store.sessionId, () => { closeSuggestions(); addOpen.value = false; presetsOpen.value = false; });
onUnmounted(() => { skillRequest++; });
const mention = ref<{ start: number; query: string } | null>(null);
const mentionIndex = ref(0);

const mentionList = computed(() =>
  mention.value ? mentionCandidates(mention.value.query, store.sessions, store.sessionId, t("未命名会话")) : [],
);

/** 光标动了（打字、点击、方向键）就重新看一次是不是在打 @。 */
function updateMention(): void {
  const element = input.value;
  setMention(element ? mentionQuery(draft.value, element.selectionStart ?? draft.value.length) : null);
}

function setMention(found: typeof mention.value): void {
  const changed = found?.query !== mention.value?.query || found?.start !== mention.value?.start;
  mention.value = found;
  if (!changed) return;
  mentionIndex.value = 0;
}

function pickMention(session: SessionSummaryView): void {
  const element = input.value;
  const current = mention.value;
  if (!element || !current) return;
  const title = mentionTitle(session.title || t("未命名会话"));
  const { text, start, end } = insertionRange(current.start, element);
  const next = applyMention(text, start, end, title);
  rememberDraftEdit();
  draft.value = next.text;
  bindings.value = [...bindings.value, { id: session.id, title }];
  closeSuggestions();
  void nextTick(() => {
    element.focus();
    element.setSelectionRange(next.caret, next.caret);
  });
}

/** 输入框的键盘：列表开着时 ↑↓ / Enter / Tab / Esc 归它，不然照常。 */
function onMentionKey(event: KeyboardEvent): boolean {
  if (!mention.value || event.isComposing) return false;
  if (event.key === "Escape") { event.preventDefault(); closeSuggestions(); return true; }
  if (!mentionList.value.length) return false;
  if (event.key === "ArrowDown" || event.key === "ArrowUp") {
    event.preventDefault();
    const count = mentionList.value.length;
    mentionIndex.value = (mentionIndex.value + (event.key === "ArrowDown" ? 1 : count - 1)) % count;
    return true;
  }
  if (event.key === "Enter" || event.key === "Tab") {
    event.preventDefault();
    pickMention(mentionList.value[mentionIndex.value]!);
    return true;
  }
  return false;
}

function toggleAddMenu(): void {
  closeSuggestions();
  addOpen.value = !addOpen.value;
  if (addOpen.value) void nextTick(() => addOptions.value?.querySelector("button")?.focus());
}

function addFiles(): void {
  addOpen.value = false;
  input.value?.focus();
  picker.value?.click();
}

function openAddPicker(kind: "skill" | "session"): void {
  const element = input.value;
  if (!element) return;
  addOpen.value = false;
  addPicker.value = { kind, start: element.selectionStart, end: element.selectionEnd };
  updateAddSearch("");
  if (kind === "skill") void loadSkillCatalog();
  void nextTick(() => addSearch.value?.focus());
}

function updateAddSearch(query: string): void {
  const picker = addPicker.value;
  if (!picker) return;
  if (picker.kind === "session") setMention({ start: picker.start, query });
  else {
    skillIndex.value = 0;
    slash.value = { start: picker.start, query };
  }
}

function insertionRange(start: number, element: HTMLTextAreaElement) {
  const range = addPicker.value;
  if (!range) return { text: draft.value, start, end: element.selectionStart ?? draft.value.length };
  const before = draft.value.slice(0, range.start);
  if (!before || /\s$/.test(before)) return { text: draft.value, start: range.start, end: range.end };
  return { text: before + " " + draft.value.slice(range.start), start: range.start + 1, end: range.end + 1 };
}

function onAddPickerKey(event: KeyboardEvent): void {
  if (event.isComposing) return;
  if (event.key === "Escape") {
    event.preventDefault();
    closeSuggestions();
    void nextTick(() => input.value?.focus());
    return;
  }
  if (!onSkillKey(event) && !onMentionKey(event) && event.key === "Enter") event.preventDefault();
}

// ---------- 附件 ----------
//
// 贴一张报错截图问「这是什么」是最常见的用法之一。图片走视觉通道发给模型，
// 上传状态归会话草稿所有，切页或切换会话不丢失。

const reasoningOptions = computed(() => {
 const provider=store.providers.find(item=>item.id===store.providerId);
 const caps=provider?.modelRoutes?.[store.model]?.capabilities;
 if(caps?.reasoning==="unsupported")return [];
 return caps?.reasoningEfforts ? caps.reasoningEfforts.split(",") : ["low","medium","high"];
});

const reasoningLabels: Record<string, string> = {
  "": "默认",
  none: "无",
  minimal: "最小",
  low: "低",
  medium: "中",
  high: "高",
  xhigh: "极高",
  max: "最大",
};
const reasoningEffort = computed(() => store.sessionInfo?.reasoningEffort ?? "");

const attachments = computed({ get: () => draftFor(store.sessionId).attachments, set: value => { draftFor(store.sessionId).attachments = value; } });
const attachError = computed({ get: () => draftFor(store.sessionId).attachmentError, set: value => { draftFor(store.sessionId).attachmentError = value; } });
const parsingAttachments = computed(() => draftFor(store.sessionId).pendingAttachments > 0);
const picker = ref<HTMLInputElement | null>(null);

async function accept(files: FileList | File[] | null | undefined): Promise<void> {
  const sessionId = store.sessionId;
  const target = draftFor(store.sessionId);
  if (target.pendingAttachments) return;
  target.pendingAttachments++;
  target.attachmentError = "";
  const added: Attachment[] = [];
  try {
    for (const file of Array.from(files ?? [])) {
      const current = [...target.attachments, ...added];
      const images = current.filter((item) => item.kind === "image").length;
      const audio = current.filter((item) => item.kind === "audio").length;
      const verdict = classifyFile(file, images, audio);
      try {
        if (verdict.accept === "image") added.push(await readImage(file));
        else if (verdict.accept === "audio") added.push(await readAudio(file));
        else if (verdict.accept === "document" || verdict.accept === "text") {
          if (current.filter(item => item.kind === "document").length >= MAX_DOCUMENT_ATTACHMENTS) throw Error(t("每条消息最多附加 32 个文件"));
          const staged = await window.aiclaw.files.stageAttachment(file.name, new Uint8Array(await file.arrayBuffer()), sessionId);
          added.push({ kind: "document", name: staged.name, file: staged });
        }
        // 拒绝的要说出来。默默忽略的话，用户以为模型看过了那份文件。
        else target.attachmentError = verdict.reason;
      } catch (error) {
        target.attachmentError = t("{name} 读不了：{error}", { name: file.name, error: describeError(error) });
      }
    }
  } finally { target.pendingAttachments--; }
  if (added.length) {
    if (sessionId === store.sessionId) rememberDraftEdit();
    else checkpointDraft(target);
    target.attachments.push(...added);
  }
}

async function onPaste(event: ClipboardEvent): Promise<void> {
  const files = Array.from(event.clipboardData?.files ?? []);
  if (files.length) {
    event.preventDefault();
    await accept(files);
    return;
  }

  const text = event.clipboardData?.getData("text/plain") ?? "";
  const path = pastedImagePath(text);
  const field = input.value;
  const sessionId = store.sessionId;
  const target = draftFor(sessionId);
  if (!path || !field || target.pendingAttachments) return;

  // Let the native paste insert its text and record undo. Remove exactly that
  // span only after a valid image is ready, even if the user switches chats.
  const start = field.selectionStart;
  const pastedPrefix = target.text.slice(0, start) + text;
  target.pendingAttachments++;
  target.attachmentError = "";
  try {
    const media = await actions.readMedia(path, sessionId);
    if (media.kind !== "image") return;
    const [, type, data] = /^data:(image\/[\w+-]+);base64,(.+)$/.exec(media.dataUrl) ?? [];
    if (!type || !data) return;
    const name = path.split(/[\\/]/).pop()!;
    const verdict = classifyFile({ name, type, size: Math.floor(data.replace(/=+$/, "").length * 3 / 4) },
      target.attachments.filter(item => item.kind === "image").length);
    if (verdict.accept === "no") { target.attachmentError = verdict.reason; return; }
    const bytes = Uint8Array.from(atob(data), char => char.charCodeAt(0));
    const image = await readImage(new File([bytes], name, { type }));
    if (!target.text.startsWith(pastedPrefix)) return;
    const adjust = (offset: number) => offset <= start ? offset : Math.max(start, offset - text.length);
    const left = adjust(field.selectionStart), right = adjust(field.selectionEnd);
    target.text = target.text.slice(0, start) + target.text.slice(pastedPrefix.length);
    target.attachments.push(image);
    await nextTick();
    if (sessionId === store.sessionId && field === input.value) field.setSelectionRange(left, right);
  } catch {
    // Missing, protected or undecodable paths remain ordinary pasted text.
  } finally { target.pendingAttachments--; }
}

function onDrop(event: DragEvent): void {
  event.preventDefault();
  dragging.value = false;
  void accept(event.dataTransfer?.files);
}

const dragging = ref(false);
const showWelcome = computed(() => !props.restoringWorkspace && !store.timeline.length && !store.loadingSession && !store.sessionLoadError);

async function chooseWorkspace(): Promise<void> {
  await actions.pickWorkspace();
}

function removeAttachment(index: number): void {
  rememberDraftEdit();
  attachments.value.splice(index, 1);
  input.value?.focus();
}

function rememberDraftEdit(): void {
  checkpointDraft(draftFor(store.sessionId), input.value?.selectionStart, input.value?.selectionEnd);
}

function undoDraftEdit(redo: boolean): void {
  const element = input.value;
  if (!element) return;
  const sessionId = store.sessionId;
  const selection = stepDraft(draftFor(sessionId), redo, element.selectionStart, element.selectionEnd);
  if (!selection) return;
  closeSuggestions();
  void nextTick(() => {
    if (store.sessionId === sessionId && input.value === element) element.setSelectionRange(selection.start, selection.end);
  });
}

function beforeDraftInput(event: InputEvent): void {
  if (event.inputType === "historyUndo" || event.inputType === "historyRedo") {
    event.preventDefault();
    undoDraftEdit(event.inputType === "historyRedo");
  } else if (!event.isComposing && event.inputType !== "insertCompositionText") {
    rememberDraftEdit();
  }
}

/** 附件上那行字。音频标出大小——转写按时长收费，用户该知道自己发了多大一段。 */
function attachmentLabel(item: Attachment): string {
  if (item.kind === "document") return item.name;
  if (item.kind === "image") return item.name;
  if (item.kind === "audio") return t("{name}（{size} MB）", { name: item.name, size: (item.size / 1024 / 1024).toFixed(1) });
  return item.truncated ? t("{name}（已截断）", { name: item.name }) : item.name;
}

// 运行中发送默认排队；已排队消息可显式选择“立即引导”。
const submitting = ref(false);
async function submit(): Promise<void> {
  if (submitting.value || parsingAttachments.value) return;
  const target = draftFor(store.sessionId);
  const originalDraft = draft.value;
  const originalBindings = bindings.value;
  const pending = attachments.value;
  // 文本附件并进正文，图片单独走视觉通道。
  const text =
    draft.value +
    pending
      .filter((item): item is TextAttachment => item.kind === "text")
      .map(inlineText)
      .join("") + pending.filter((item) => item.kind === "document").map(inlineDocument).join("");
  const images = pending
    .filter((item): item is ImageAttachment => item.kind === "image")
    .map((item) => item.data);
  // 音频不并进正文：它要先交给听写模型，转写由内核接在消息后面。
  const audio = pending
    .filter((item): item is AudioAttachment => item.kind === "audio")
    .map((item) => ({ name: item.name, data: item.data }));
  if (!text.trim() && images.length === 0 && audio.length === 0) return;
  actions.clearSearchTarget();
  const references = activeReferences(text, bindings.value);
  resetDraftHistory(target);
  draft.value = "";
  attachments.value = [];
  attachError.value = "";
  bindings.value = [];
  closeSuggestions();
  submitting.value = true;
  try {
    if (!await actions.send(text, images, audio, references, "", pending.filter(item => item.kind === "document").map(item => ({ id: item.file.id, claimToken: item.file.claimToken })))) {
      // Keep anything typed while sending and restore all original attachments.
      target.text = originalDraft + (target.text ? "\n" + target.text : "");
      target.attachments = [...pending, ...target.attachments];
      target.bindings = [...originalBindings, ...target.bindings];
    }
  } finally {
    submitting.value = false;
  }
  await scrollToEnd();
}

// Enter 发送、Shift+Enter 换行。中文输入法组字期间的 Enter 不能当发送，
// 否则选词就把半句话发出去了。
function onKeydown(event: KeyboardEvent): void {
  const key = event.key.toLowerCase();
  if (!event.isComposing && !event.altKey && (event.metaKey || event.ctrlKey) && (key === "z" || key === "y")) {
    event.preventDefault();
    undoDraftEdit(key === "y" || event.shiftKey);
    return;
  }
  if (onSkillKey(event)) return;
  if (onMentionKey(event)) return;
  if (event.key !== "Enter" || event.shiftKey || event.isComposing) return;
  event.preventDefault();
  void submit();
}

const policy = computed(() =>
  store.profiles.find((profile) => profile.id === store.config?.profile),
);

/** 窗口按量级换单位：272000 写成 272K 才读得出大小。 */
function formatWindow(tokens: number): string {
  if (!tokens) return "";
  return tokens >= 1000 ? t("{n}K 上下文", { n: Math.round(tokens / 1000) }) : t("{n} 上下文", { n: tokens });
}

/** 能选的模型：每个能用的模型服务下的每个模型。 */
const allChoices = computed(() => modelChoices(store.providers));
/** 搜索关键词。一个服务能列出上百个模型，翻找不现实。 */
const modelSearch = ref("");
const choices = computed(() => filterChoices(allChoices.value, modelSearch.value));
const currentChannel = computed(() => allChoices.value.find(c => c.providerId === store.providerId)?.providerName);
const modelGroups = computed(() => groupChoices(choices.value));
const modelListOpen = ref(false);
const searchBox = ref<HTMLInputElement | null>(null);
const modelButton = ref<HTMLButtonElement | null>(null);
const modelListButton = ref<HTMLButtonElement | null>(null);

function openModelMenu(): void {
  modelOpen.value = !modelOpen.value;
  if (!modelOpen.value) return;
  modelSearch.value = "";
  modelListOpen.value = !store.model;
  if (store.providers.length === 0 && !store.providersLoading) {
    void actions.loadProviders();
  }
  void nextTick(() => modelListOpen.value ? searchBox.value?.select() : modelListButton.value?.focus());
}

function toggleModelList(): void {
  modelListOpen.value = !modelListOpen.value;
  void nextTick(() => modelListOpen.value ? searchBox.value?.select() : modelListButton.value?.focus());
}

function closeModelMenu(): void {
  modelOpen.value = false;
  modelButton.value?.focus();
}

async function pickModel(choice: { providerId: number; model: string; context: number }): Promise<void> {
  modelOpen.value = false;
  await actions.switchModel(choice.providerId, choice.model, choice.context);
}

async function pickPolicy(id: string): Promise<void> {
  policyOpen.value = false;
  try { await actions.saveConfig({ profile: id as AppConfigView["profile"] }); }
  catch (error) { actions.showError(describeError(error)); }
}

// ---------- 复制 ----------

/** 刚复制过的那一条（key），按钮上显示「已复制」一会儿，让人知道点到了。 */
/** 当前会话里等着回答的问题。别的会话的问题在切过去时出现。 */
const currentQuestions = computed(() => store.questions.filter((question) => question.sessionId === store.sessionId));

const copiedKey = ref("");
let copiedTimer: ReturnType<typeof setTimeout> | undefined;

/** 复制失败的那一条，按钮上显示「复制失败」。说不出失败的「已复制」比没有按钮更糟。 */
const failedKey = ref("");

async function copyText(key: string, text: string, html?: string): Promise<void> {
  if (!text) return;
  let ok = false;
  try {
    // 主进程写系统剪贴板，不受窗口焦点影响；渲染层的剪贴板 API 只作后备。
    ok = (await window.aiclaw.clipboard.write(text, html)) === true;
  } catch {
    try {
      await navigator.clipboard.writeText(text);
      ok = true;
    } catch {
      ok = false;
    }
  }
  copiedKey.value = ok ? key : "";
  failedKey.value = ok ? "" : key;
  clearTimeout(copiedTimer);
  copiedTimer = setTimeout(() => {
    copiedKey.value = "";
    failedKey.value = "";
  }, 1500);
}

/** 刚复制完（或失败）的那一行保持显示一会儿：鼠标一移开就消失，用户看不到结果。 */
function isMarked(key: string): boolean {
  return copiedKey.value === key || failedKey.value === key;
}

function copyLabel(key: string): string {
  if (copiedKey.value === key) return t("已复制");
  if (failedKey.value === key) return t("复制失败");
  return t("复制");
}

type Feedback = "helpful" | "unhelpful";
const feedback = ref<Record<string, Feedback>>({});

watch(() => store.sessionId, sessionId => {
  feedback.value = {};
  if (!sessionId) return;
  try {
    const saved = JSON.parse(localStorage.getItem(`aiclaw:answer-feedback:${sessionId}`) ?? "{}");
    if (saved && typeof saved === "object" && !Array.isArray(saved)) {
      feedback.value = Object.fromEntries(Object.entries(saved)
        .filter(([, value]) => value === "helpful" || value === "unhelpful")) as Record<string, Feedback>;
    }
  } catch {
    // Unreadable local feedback must not prevent loading the conversation.
  }
}, { immediate: true });

function rateAnswer(key: string, value: Feedback): void {
  if (!store.sessionId) return;
  const updated = { ...feedback.value };
  if (updated[key] === value) delete updated[key];
  else updated[key] = value;
  try {
    localStorage.setItem(`aiclaw:answer-feedback:${store.sessionId}`, JSON.stringify(updated));
    feedback.value = updated;
  } catch (error) {
    actions.showError(describeError(error));
  }
}

/** 这一轮的回答说完了没有：还在流式输出的时候不给复制，复制到的是半句话。 */
function answerDone(turn: Turn): boolean {
  return turn.key !== runningKey.value && finalMessage(turn) !== null;
}

/** 按轮分组：一条提问 + 它触发的全部步骤 + 全部回答。 */
const turns = computed<Turn[]>(() => groupTurns(store.timeline.filter(entry => entry.kind !== "user" || !entry.queued)));
const queuedInputs = computed(() => store.queuedInputs[store.sessionId] ?? []);
const queuedAutomatic = computed(() => store.queuedAutomatic[store.sessionId] ?? []);
const queueAction = ref("");
const queueMenu = ref<HTMLElement>();
const queueMenuId = ref("");
const queueMenuPosition = ref({ left: "0px", top: "0px" });
const queueTextarea = ref<HTMLTextAreaElement>();
const queueEdit = ref<{ sessionId: string; requestId: string; text: string; original: string } | null>(null);
const queueEditError = ref("");
const queueEditGone = computed(() => !!queueEdit.value && !queuedInputs.value.some(item => item.requestId === queueEdit.value!.requestId));
function openQueueMenu(requestId: string, event: MouseEvent): void {
  const bounds = (event.currentTarget as HTMLElement).getBoundingClientRect();
  queueMenuId.value = requestId;
  queueMenuPosition.value = { left: `${Math.max(8, Math.min(bounds.right - 160, window.innerWidth - 168))}px`, top: `${Math.max(8, bounds.top - 48)}px` };
  queueMenu.value?.showPopover();
}
async function editQueueMessage(): Promise<void> {
  const item = queuedInputs.value.find(item => item.requestId === queueMenuId.value);
  queueMenu.value?.hidePopover();
  if (!item) return;
  queueEdit.value = { sessionId: store.sessionId, requestId: item.requestId, text: item.payload.text ?? "", original: item.payload.text ?? "" };
  queueEditError.value = "";
  await nextTick(); queueTextarea.value?.focus();
}
function cancelQueueEdit(): void { queueEdit.value = null; queueEditError.value = ""; }
async function saveQueueEdit(): Promise<void> {
  const editing = queueEdit.value;
  if (!editing || queueAction.value || queueEditGone.value) return;
  queueAction.value = editing.requestId; queueEditError.value = "";
  try {
    await actions.editQueuedInput(editing.sessionId, editing.requestId, editing.text, editing.original);
    if (queueEdit.value === editing) cancelQueueEdit();
  } catch (error) { if (queueEdit.value === editing) queueEditError.value = describeError(error); }
  finally { queueAction.value = ""; }
}
watch(() => store.sessionId, () => { cancelQueueEdit(); queueMenu.value?.hidePopover(); });

async function handleQueued(requestId: string, action: "steer" | "dismiss"): Promise<void> {
  if (queueAction.value) return;
  queueAction.value = requestId;
  try { await actions.queuedInput(requestId, action); }
  finally { queueAction.value = ""; }
}

/**
 * 正在跑的是哪一轮。只有最后一轮可能在跑。
 *
 * 用 busy 而不是「有没有 state==running 的步骤」：轮次刚开始、第一次采样的
 * 事件还没到的那一小段里没有任何步骤，但那时已经在跑了。
 */
const runningKey = computed(() => {
  if (!store.busy) return "";
  return turns.value[turns.value.length - 1]?.key ?? "";
});

/** Execution details are opt-in, including while the turn is running. */
const stepsOverride = ref(new Map<string, boolean>());
// Completing a turn clears any expansion chosen while it was running, including in background chats.
watch(
  () => Object.entries(store.live).filter(([, session]) => session.busy).map(([id]) => id),
  (running, previous) => {
    const ended = previous.filter(id => !running.includes(id));
    if (!ended.length) return;
    const next = new Map(stepsOverride.value);
    for (const id of ended) {
      const session = store.live[id];
      const turn = session && groupTurns(session.timeline.filter(entry => entry.kind !== "user" || !entry.queued)).at(-1);
      if (turn) next.delete(turn.key);
    }
    stepsOverride.value = next;
  },
);

function stepsOpen(key: string): boolean {
  return stepsOverride.value.get(key) ?? (store.config?.theme === 'mint');
}
function toggleSteps(key: string): void {
  const next = new Map(stepsOverride.value);
  next.set(key, !stepsOpen(key));
  stepsOverride.value = next;
}

function thinkingOnly(turn: Turn): boolean {
  return turn.key === runningKey.value && turn.entries.every(entry => entry.kind === "step" && entry.step === "llm" && entry.state !== "failed");
}
function processOpen(turn: Turn): boolean {
  return stepsOverride.value.get(turn.key) ?? ((store.config?.theme === 'mint' && turn.steps.some(step => step.step === 'tool')) || (turn.key === runningKey.value && !thinkingOnly(turn)));
}
function toggleProcess(turn: Turn): void {
  const next = new Map(stepsOverride.value);
  next.set(turn.key, !processOpen(turn));
  stepsOverride.value = next;
}

let positionedTarget: typeof focusedHistoryItem.value = null;
watch([focusedHistoryItem, turns, scroller], async ([target, currentTurns, pane]) => {
  if (!target || !pane || target === positionedTarget) return;
  const turn = currentTurns.find(candidate => candidate.user?.id === target.itemId
    || candidate.messages.some(message => message.id === target.itemId)
    || candidate.steps.some(step => step.callId === target.itemId || step.id === target.itemId));
  if (!turn) return;
  if (turn.user?.id !== target.itemId && finalMessage(turn)?.id !== target.itemId) {
    const next = new Map(stepsOverride.value);
    next.set(turn.key, true);
    const block = turnBlocks(turn, turn.key === runningKey.value).find(entry => entry.kind === "activity"
      && entry.steps.some(step => step.callId === target.itemId || step.id === target.itemId));
    if (block) next.set(block.key, true);
    stepsOverride.value = next;
  }
  await nextTick();
  if (target !== focusedHistoryItem.value || pane !== scroller.value) return;
  const element = pane.querySelector<HTMLElement>(`[data-history-item="${CSS.escape(target.itemId)}"]`);
  if (!element) return;
  if (element instanceof HTMLDetailsElement) element.open = true;
  pane.scrollTop += element.getBoundingClientRect().top - pane.getBoundingClientRect().top - 16;
  positionedTarget = target;
}, { flush: "post", immediate: true });

function stepsSummary(turn: Turn): string {
  if (turn.key === runningKey.value) return t(thinkingOnly(turn) ? "正在思考…" : "正在处理…");
  const elapsed = stepsElapsed(turn.steps);
  if (!elapsed) return t("执行过程");
  const seconds = Math.round(elapsed / 1000);
  if (seconds < 60) return t("用时 {n} 秒", { n: seconds });
  return t("用时 {minutes} 分 {seconds} 秒", { minutes: Math.floor(seconds / 60), seconds: seconds % 60 });
}

async function forkAt(itemId: string): Promise<void> {
  if (!store.sessionId || store.busy || forking.value) return;
  forking.value=true;forkError.value="";
  try {
    const result = await window.aiclaw.session.fork(store.sessionId, itemId);
    await actions.refreshSessions();
    await actions.openSession(result.sessionId);
  } catch (error) { console.error(error); forkError.value = describeError(error); } finally { forking.value=false; }
}
const forkError = ref("");
const forking = ref(false);
</script>

<template>
  <PromptPresets v-if="presetsOpen" :draft="presetDraft" @close="presetsOpen=false; input?.focus()" />
  <div class="chat" :class="{ 'is-empty': store.timeline.length === 0 }">
    <div v-if="!configured && !store.sessionId" class="gate">
      <h2>{{ t("先完成配置") }}</h2>
      <p>{{ t("到「模型服务」页添加一个端点、填上 Key、写上模型名，再回来选一个默认模型。") }}</p>
    </div>

    <template v-else>
      <!-- 应用启动时会自己把运行时拉起来，所以「启动中」是打开应用后最常见的
           一屏，不能再显示成「未启动」配一个按钮——那会让人以为要自己点。 -->
      <div v-if="store.runtime.state === 'starting'" class="gate">
        <h2>{{ t("正在启动本地运行时…") }}</h2>
        <p>
          {{ t("在本机拉起 Agent 执行内核。") }}
        </p>
      </div>

      <div v-else-if="store.runtime.state !== 'ready'" class="gate">
        <h2>{{ store.runtime.state === "failed" ? t("本地运行时启动失败") : t("本地运行时未启动") }}</h2>
        <p>
          {{ t("启动后会在本机拉起 Agent 执行内核。命令会直接在这台电脑上执行，没有沙箱。") }}
        </p>
        <button class="primary" @click="actions.startRuntime()">
          {{ store.runtime.state === "failed" ? t("重试") : t("启动并开始对话") }}
        </button>
      </div>

      <template v-else>
        <div ref="scroller" class="stream" :class="{ 'is-welcome': showWelcome }">
          <WorkPanel />
          <p v-if="forkError" role="alert">{{ forkError }}</p>
          <!-- 切会话时先切过去、历史随后到：这几秒里要有话说，不能是「还没有内容」，
               那句话在一个有几十条记录的会话上是假的。 -->
          <p v-if="store.loadingSession && store.loadingSession === store.sessionId && store.timeline.length === 0" class="blank">
            {{ t("正在载入这个会话…") }}
          </p>
          <div v-else-if="store.sessionId && store.sessionLoadError" class="blank session-retry" role="alert">
            <p>{{ store.sessionLoadError }}</p>
            <button class="ghost" @click="actions.openSession(store.sessionId)">{{ t("重试") }}</button>
          </div>
          <WorkspaceWelcome v-else-if="showWelcome" :workspace="workspaceLabel" :model="store.model" @workspace="chooseWorkspace" @model="openModelMenu" />

          <!-- 按原始顺序展示进展正文与工具活动，细节默认折叠。 -->
          <template v-for="turn in turns" :key="turn.key">
            <!-- 用户消息是纯文本气泡：他自己打的字，不该被 Markdown 重新解释
                 （写个 *星号* 不该变成斜体）。助手消息才渲染 Markdown。 -->
            <!-- 提问与它下面那一行包在一起：鼠标在这块上面时才显示时间与复制
                 （与 Codex / Claude 一样），平时整屏只有正文。 -->
            <div v-if="turn.user" class="say" :data-history-item="turn.user.id">
            <MessageIdentity v-if="store.config?.theme === 'mint'" user :at="turn.user.at" />
            <div class="msg user">
              <div class="bubble">
                <div v-if="(turn.user.images ?? []).length > 0" class="shots">
                  <button v-for="(shot, index) in turn.user.images" :key="index" type="button" class="image-preview" :aria-label="t('查看大图')">
                    <img :src="shot" :alt="t('附带的图片')" />
                  </button>
                </div>
                {{ attachmentDisplayText(turn.user.text) }}
              </div>
            </div>
            <!-- 这条消息引用的会话：点一下打开它。 -->
            <div v-if="(turn.user.references ?? []).length > 0" class="refs">
              <button
                v-for="ref in turn.user.references"
                :key="ref.id"
                class="ref"
                :title="t(`打开「{title}」`, { title: ref.title })"
                @click="actions.openSession(ref.id)"
              >
                ↪ {{ ref.title }}
              </button>
            </div>
            <!-- 时间与复制放在气泡外面一行：塞进气泡里会和正文挤在一起，
                 而且用户复制的只是自己打的字，不该带上时间。 -->
            <div class="msg-meta user-meta" :class="{ pinned: isMarked(`u-${turn.key}`) }">
              <time v-if="turn.user.at" :title="fullMessageTime(turn.user.at)">
                {{ formatMessageTime(turn.user.at) }}
              </time>
              <button
                class="meta-copy"
                :title="copyLabel(`u-${turn.key}`)"
                :aria-label="copyLabel(`u-${turn.key}`)"
                @click="copyText(`u-${turn.key}`, turn.user.text)"
              >
                <svg v-if="copiedKey === `u-${turn.key}`" viewBox="0 0 16 16" aria-hidden="true"><path d="M3.5 8.5l3 3 6-7" /></svg>
                <svg v-else-if="failedKey === `u-${turn.key}`" viewBox="0 0 16 16" aria-hidden="true"><path d="M4.5 4.5l7 7M11.5 4.5l-7 7" /></svg>
                <svg v-else viewBox="0 0 16 16" aria-hidden="true">
                  <rect x="5.5" y="5.5" width="8" height="8" rx="1.5" />
                  <path d="M10.5 5.5V3.5a1 1 0 0 0-1-1h-6a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2" />
                </svg>
              </button>
              <button class="meta-fork" :title="t('从这里分叉')" :aria-label="t('从这里分叉')" :disabled="store.busy || forking || turn.user.pending" @click="forkAt(turn.user.id)">
                <svg viewBox="0 0 16 16" aria-hidden="true">
                  <path d="M4 11V5m0 4h3a5 5 0 0 0 5-5" />
                  <circle cx="4" cy="3" r="1.5" /><circle cx="4" cy="13" r="1.5" /><circle cx="12" cy="2.5" r="1.5" />
                </svg>
              </button>
            </div>
            </div>

            <section v-if="turn.steps.length > 0 || turnBlocks(turn, turn.key === runningKey).length > 0" class="turn-process">
              <button class="process-head" :aria-expanded="processOpen(turn)" @click="toggleProcess(turn)">
                {{ stepsSummary(turn) }}
                <span class="process-chevron" :class="{ open: processOpen(turn) }" aria-hidden="true">›</span>
              </button>
              <div v-if="processOpen(turn)" class="process-body">
                <template v-for="block in turnBlocks(turn, turn.key === runningKey)" :key="block.key">
                  <div v-if="block.kind === 'message'" class="msg agent progress-message" :data-history-item="block.message.id">
                    <MessageIdentity v-if="store.config?.theme === 'mint'" :at="block.message.at" />
                    <FileReferences class="prose" :html="renderMarkdown(block.message.text)" :session-id="store.sessionId" :run-scope="block.message.streaming ? undefined : block.message.id" />
                    <span v-if="block.message.streaming" class="caret">▌</span>
                  </div>
                  <StepsBlock v-else :session-id="store.sessionId"
                    class="activity-block"
                    :turn="{ ...turn, steps: block.steps }"
                    :open="thinkingOnly(turn) || stepsOpen(block.key)"
                    :hide-header="thinkingOnly(turn)"
                    :live="block.steps.some(step => step.state === 'running')"
                    :summary="activitySummary(block.steps)"
                    @toggle="toggleSteps(block.key)"
                  />
                </template>
              </div>
            </section>

            <!-- 最终回答独立于过程；复制、反馈和交付文件均只属于这条回答。 -->
            <div v-if="answerDone(turn)" class="say final-answer" :data-history-item="finalMessage(turn)?.id">
            <MessageIdentity v-if="store.config?.theme === 'mint'" :at="finalMessage(turn)?.at" :steps="turn.steps" />
            <div v-else class="answer-byline"><BrandLogo compact />AIClaw</div>
            <div v-if="answerDone(turn)" class="msg agent">
              <FileReferences class="prose" :html="renderAnswerMarkdown(finalMessage(turn)!.text)" :session-id="store.sessionId" :run-scope="finalMessage(turn)!.id" @loaded="turn.key === turns.at(-1)?.key && scrollToEnd()" />
            </div>
            <div v-if="answerDone(turn) || turnSources(turn).length > 0" class="answer-footer">
            <SearchSources v-if="turnSources(turn).length > 0" :key="`${store.sessionId}:${turn.key}`" :sources="turnSources(turn)" />
            <!-- 一轮一行，不是每截一行：一轮里模型会被采样好几次，回答散成几截，
                 每截都挂一个复制按钮只会满屏按钮，而用户要的是整段回答。 -->
            <div v-if="answerDone(turn)" class="msg-meta agent-meta" :class="{ pinned: isMarked(`a-${turn.key}`) }">
              <time v-if="finalMessage(turn)?.at ?? 0" :title="fullMessageTime(finalMessage(turn)?.at ?? 0)">
                {{ formatMessageTime(finalMessage(turn)?.at ?? 0) }}
              </time>
              <button
                class="meta-copy"
                :title="copiedKey === `a-${turn.key}` || failedKey === `a-${turn.key}` ? copyLabel(`a-${turn.key}`) : t(`复制回答（Markdown 原文）`)"
                :aria-label="copyLabel(`a-${turn.key}`)"
                @click="copyText(`a-${turn.key}`, finalMessage(turn)!.text, renderMarkdown(finalMessage(turn)!.text))"
              >
                <svg v-if="copiedKey === `a-${turn.key}`" viewBox="0 0 16 16" aria-hidden="true"><path d="M3.5 8.5l3 3 6-7" /></svg>
                <svg v-else-if="failedKey === `a-${turn.key}`" viewBox="0 0 16 16" aria-hidden="true"><path d="M4.5 4.5l7 7M11.5 4.5l-7 7" /></svg>
                <svg v-else viewBox="0 0 16 16" aria-hidden="true">
                  <rect x="5.5" y="5.5" width="8" height="8" rx="1.5" />
                  <path d="M10.5 5.5V3.5a1 1 0 0 0-1-1h-6a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2" />
                </svg>
              </button>
              <button class="meta-fork" :title="t('从这里分叉')" :aria-label="t('从这里分叉')" :disabled="store.busy || forking" @click="forkAt(finalMessage(turn)!.id)">
                <svg viewBox="0 0 16 16" aria-hidden="true">
                  <path d="M4 11V5m0 4h3a5 5 0 0 0 5-5" />
                  <circle cx="4" cy="3" r="1.5" /><circle cx="4" cy="13" r="1.5" /><circle cx="12" cy="2.5" r="1.5" />
                </svg>
              </button>

              <button v-for="rating in (['helpful', 'unhelpful'] as const)" :key="rating"
                class="meta-feedback" :class="{ selected: feedback[turn.key] === rating }"
                :title="rating === 'helpful' ? t('有帮助') : t('没帮助')"
                :aria-label="rating === 'helpful' ? t('有帮助') : t('没帮助')"
                :aria-pressed="feedback[turn.key] === rating" @click="rateAnswer(turn.key, rating)">
                <svg viewBox="0 0 16 16" aria-hidden="true" :class="{ down: rating === 'unhelpful' }">
                  <path d="M5.5 7l2.7-4.5c.7-1.1 2-.5 1.8.7L9.5 6H13c.8 0 1.3.7 1.1 1.5l-1.3 5c-.1.6-.7 1-1.3 1h-6z" />
                  <rect x="1.5" y="7" width="4" height="6.5" rx="1" />
                </svg>
              </button>
            </div>
            </div>
            </div>

          </template>
        </div>

        <footer v-if="!isChannelSession(store.sessionId)" class="composer-wrap">
          <!-- 一个圆角容器裹住输入框与工具条，工具条在里面而不是外面：
               视觉上它们是一件东西，用户的注意力不用在两个框之间跳。 -->
          <!-- 透明背板：点菜单以外的任何地方都关掉它。没有它的话菜单开了
               就只能再点一次原按钮才关得掉，用户会以为界面卡住了。 -->
          <div
            v-if="modelOpen || policyOpen || addOpen || addPicker"
            class="backdrop"
            @click="modelOpen = policyOpen = addOpen = false; closeSuggestions()"
          />

          <!-- 模型在等你回答的问题（ask_user）。在输入框上方而不是弹窗：上面模型做到
               哪一步还看得见；卡片有自己的输入框，不动你正在写的草稿。 -->
          <div v-if="store.configurationNotice?.sessionId === store.sessionId" class="configuration-notice" role="status">
            <span>{{ store.configurationNotice.text }}</span><button :aria-label="t('关闭')" @click="actions.dismissConfigurationNotice()">×</button>
          </div>
          <ConfigurationCard v-for="card in store.configurations.filter(item => item.sessionId === store.sessionId)" :key="card.id" :card="card" />
          <QuestionCard
            v-for="question in currentQuestions"
            :key="question.id"
            :question="question"
            :answer="(answer) => actions.answerQuestion(question.id, answer)"
          />

          <section v-if="queuedInputs.length || queueEdit" class="input-queue" :aria-label="t('待发送消息')">
            <div v-if="queuedInputs.length" class="queue-head">{{ t('待发送消息') }} · {{ queuedInputs.length }}<span>{{ queuedAutomatic.length ? t('当前轮结束后依次发送') : t('已暂停，请选择发送或取消') }}</span></div>
            <article v-for="item in queuedInputs" :key="item.requestId" class="queue-item">
              <p>{{ item.payload.text || t('附件消息') }}</p>
              <span v-if="!queuedAutomatic.includes(item.requestId)" class="queue-paused">{{ t('已暂停') }}</span>
              <button :disabled="!!queueAction || !!queueEdit" :title="t('立即影响当前轮次，而不是等待下一轮')" @click="handleQueued(item.requestId, 'steer')">{{ store.busy ? t('立即引导') : t('立即发送') }}</button>
              <button :disabled="!!queueAction || !!queueEdit" :aria-label="t('取消排队')" :title="t('取消排队')" @click="handleQueued(item.requestId, 'dismiss')">×</button>
              <button :disabled="!!queueAction || !!queueEdit" aria-haspopup="menu" :aria-label="t('排队消息更多操作')" :title="t('排队消息更多操作')" @click="openQueueMenu(item.requestId, $event)">⋯</button>
            </article>
            <div ref="queueMenu" popover class="queue-menu" role="menu" :style="queueMenuPosition">
              <button role="menuitem" @click="editQueueMessage()">✎ {{ t('编辑消息') }}</button>
            </div>
            <form v-if="queueEdit" class="queue-editor" @submit.prevent="saveQueueEdit()">
              <label for="queue-message-editor">{{ t('编辑消息') }}</label>
              <textarea id="queue-message-editor" ref="queueTextarea" v-model="queueEdit.text" :disabled="!!queueAction" @keydown.ctrl.enter.prevent="saveQueueEdit()" @keydown.meta.enter.prevent="saveQueueEdit()" @keydown.esc.prevent="!queueAction && cancelQueueEdit()"></textarea>
              <p v-if="queueEditGone" role="alert">{{ t('消息已离开队列，无法编辑；你可以复制编辑内容。') }}</p>
              <p v-if="queueEditError" role="alert">{{ queueEditError }}</p>
              <div><button type="button" :disabled="!!queueAction" @click="cancelQueueEdit()">{{ t('取消') }}</button><button type="submit" :disabled="!!queueAction || queueEditGone">{{ queueAction ? t('保存中…') : t('保存修改') }}</button></div>
            </form>
          </section>
          <div
            class="composer"
            :class="{ busy: store.busy, dragging }"
            @dragover.prevent="dragging = true"
            @dragleave="dragging = false"
            @drop="onDrop"
          >
            <!-- 附件排在输入框上面：它们是这条消息的一部分，
                 放在下面会被工具条挤成「设置」的样子。 -->
            <div v-if="attachments.length > 0" class="chips">
              <div v-for="(item, index) in attachments" :key="index" class="attach">
                <button v-if="item.kind === 'image'" type="button" class="image-preview" :aria-label="t('查看大图')"><img :src="item.preview" :alt="item.name" /></button>
                <span v-else-if="item.kind === 'audio'" class="attach-icon">🎙</span>
                <span class="attach-name">{{ attachmentLabel(item) }}</span>
                <button class="attach-x" :title="t(`移除`)" @click="removeAttachment(index)">×</button>
              </div>
            </div>
            <p v-if="attachError" class="attach-error">{{ attachError }}</p>
            <p v-if="parsingAttachments" class="attach-error" role="status">{{ t("正在读取附件…") }}</p>
            <p v-if="voiceError" class="attach-error">
              {{ voiceError }}
              <button v-if="!sttReady" class="link" @click="actions.setView('settings')">{{ t("去配置") }}</button>
            </p>

            <div v-if="slash" id="composer-skills" ref="skillMenu" class="mention-menu skill-menu" role="listbox" :aria-label="t('选择技能')">
              <input v-if="addPicker" ref="addSearch" class="menu-search" :placeholder="t('搜索技能')" :aria-label="t('搜索技能')" @input="updateAddSearch(($event.target as HTMLInputElement).value)" @keydown="onAddPickerKey" />
              <div v-else class="mention-head">{{ t('技能与常用提示词 · ↑↓ 选择，Enter / Tab 插入，Esc 关闭') }}</div>
              <p v-if="skillsLoading" class="mention-head" role="status">{{ t('正在读取技能…') }}</p>
              <p v-else-if="skillsError" class="attach-error" role="alert">{{ skillsError }}</p>
              <p v-else-if="!slashList.length" class="mention-head" role="status">{{ t('没有匹配的已启用技能') }}</p>
              <button v-for="(choice,index) in slashList" :id="`composer-skill-${index}`" :key="choice.id" class="mention-option" :class="{on:index===skillIndex,'skill-option':choice.kind==='skill','preset-option':choice.kind!=='skill'}" role="option" :aria-selected="index===skillIndex" tabindex="-1" @mousedown.prevent @click="pickSuggestion(index)" @mouseenter="skillIndex=index">
                <span class="mention-title">{{ choice.name }}</span>
                <span v-if="choice.description" class="skill-description">{{ choice.description }}</span>
              </button>
            </div>
            <!-- @ 引用会话的候选列表：浮在输入框上面。 -->
            <div v-if="mention && (addPicker || mentionList.length)" id="composer-sessions" class="mention-menu" role="listbox" :aria-label="t('引用会话')">
              <input v-if="addPicker" ref="addSearch" class="menu-search" :placeholder="t('搜索会话')" :aria-label="t('搜索会话')" @input="updateAddSearch(($event.target as HTMLInputElement).value)" @keydown="onAddPickerKey" />
              <div v-else class="mention-head">{{ t("引用会话：模型会先读它，再回答你") }}</div>
              <p v-if="!mentionList.length" class="mention-head" role="status">{{ t("没有匹配的会话") }}</p>
              <button
                v-for="(session, index) in mentionList"
                :key="session.id"
                class="mention-option"
                :class="{ on: index === mentionIndex }"
                role="option"
                :aria-selected="index === mentionIndex"
                @mousedown.prevent
                @click="pickMention(session)"
                @mouseenter="mentionIndex = index"
              >
                <span class="mention-title">{{ session.title || t("未命名会话") }}</span>
                <span class="mention-meta">{{ session.parentId ? t("子 agent · ") : "" }}{{ formatMessageTime(Date.parse(session.updatedAt)) }}</span>
              </button>
            </div>
            <textarea
              ref="input"
              v-model="draft"
              rows="2"
              @beforeinput="beforeDraftInput"
              @compositionstart="rememberDraftEdit"
              @input="updateSuggestions"
              @click="updateSuggestions"
              @keyup="(event: KeyboardEvent) => { if (!['ArrowUp', 'ArrowDown', 'Enter', 'Tab', 'Escape'].includes(event.key)) updateSuggestions(); }"
              @blur="!addPicker && closeSuggestions()"
              aria-autocomplete="list"
              :aria-controls="slash ? 'composer-skills' : mention ? 'composer-sessions' : undefined"
              :aria-activedescendant="slash && slashList[skillIndex] ? `composer-skill-${skillIndex}` : undefined"
              @paste="onPaste"
              :placeholder="
                store.busy
                  ? t(`正在执行，发送后排队；可在队列中选择立即引导`)
                  : t(`随心输入…… / 引用技能，@ 引用会话`)
              "
              @keydown="onKeydown"
            />
            <input
              ref="picker"
              type="file"
              multiple
              hidden
              @change="accept(($event.target as HTMLInputElement).files); (($event.target as HTMLInputElement).value = '')"
            />

            <div class="bar">
              <div class="bar-left">
                <button ref="addButton" class="chip add-chip" :title="t('添加到消息')" :aria-label="t('添加到消息')" :aria-expanded="addOpen" aria-controls="composer-add" @click="toggleAddMenu">
                  <svg viewBox="0 0 20 20" aria-hidden="true"><path d="M10 5v10M5 10h10" /></svg>
                </button>
                <div v-if="addOpen" id="composer-add" ref="addOptions" class="menu add-menu" :aria-label="t('添加到消息')" @keydown.esc.stop.prevent="addOpen = false; addButton?.focus()">
                  <button class="menu-item" :disabled="parsingAttachments" @click="addFiles">
                    <svg viewBox="0 0 20 20" aria-hidden="true"><path d="M12.9 6.3 7.4 11.8a1.65 1.65 0 0 0 2.3 2.3l6-6a3.25 3.25 0 0 0-4.6-4.6l-6 6a4.9 4.9 0 0 0 6.9 6.9l5.2-5.2" /></svg>
                    <span>{{ t("添加文件") }}</span>
                  </button>
                  <button class="menu-item" @click="openAddPicker('skill')">
                    <svg viewBox="0 0 20 20" aria-hidden="true"><path d="M9 3l1.8 4.2L15 9l-4.2 1.8L9 15l-1.8-4.2L3 9l4.2-1.8L9 3ZM15.5 12.5v5m-2.5-2.5h5" /></svg>
                    <span>{{ t("引用技能") }}</span>
                    <kbd aria-hidden="true">/</kbd>
                  </button>
                  <button class="menu-item" @click="openAddPicker('session')">
                    <svg viewBox="0 0 20 20" aria-hidden="true"><path d="M5 4h10a2 2 0 0 1 2 2v6a2 2 0 0 1-2 2H8l-5 3V6a2 2 0 0 1 2-2Zm2 4h6m-6 3h4" /></svg>
                    <span>{{ t("引用会话") }}</span>
                    <kbd aria-hidden="true">@</kbd>
                  </button>
                </div>

                <button class="chip" :disabled="store.policyChanging" :data-policy="store.config?.profile" @click="policyOpen = !policyOpen">
                  <span class="chip-icon">!</span>
                  {{ policy?.label ?? t("审批") }}
                </button>
                <div v-if="policyOpen" class="menu" @click.stop>
                  <p class="menu-note">{{ t("收紧权限从下一次工具操作生效，放宽权限从下一轮生效。") }}</p>
                  <button
                    v-for="profile in store.profiles"
                    :key="profile.id"
                    class="menu-item"
                    :class="{ picked: profile.id === store.config?.profile }"
                    @click="pickPolicy(profile.id)"
                  >
                    <span class="menu-name">{{ profile.label }}</span>
                    <span class="menu-note">{{ profile.description }}</span>
                  </button>
                </div>
              </div>

              <div class="bar-right">
                <ContextIndicator v-if="store.sessionId" />
                <div class="model">
                  <button ref="modelButton" class="model-button" :title="currentChannel" :aria-expanded="modelOpen" :aria-controls="modelOpen ? 'composer-model-picker' : undefined" @click="openModelMenu()">
                    {{ store.model || t("选择模型") }}
                  </button>
                  <div v-if="modelOpen" id="composer-model-picker" class="menu model-menu" @click.stop @keydown.esc.stop.prevent="closeModelMenu">
                    <button
                      v-if="!modelListOpen"
                      ref="modelListButton"
                      class="model-current"
                      :title="t('选择模型')"
                      @click="toggleModelList"
                    >
                      <span>{{ store.model || t('选择模型') }}<small v-if="currentChannel"> · {{ currentChannel }}</small></span>
                      <span class="model-disclosure" aria-hidden="true">›</span>
                    </button>
                    <div v-if="!modelListOpen && store.sessionId && reasoningOptions.length" class="reasoning-picker">
                      <span>{{ t('推理强度') }}</span>
                      <div class="reasoning-levels" role="group" :aria-label="t('会话推理强度')" :title="t('从下一次模型请求生效；按模型能力校验。')">
                        <button
                          v-for="effort in ['', ...reasoningOptions]"
                          :key="effort"
                          :value="effort"
                          :aria-pressed="reasoningEffort === effort"
                          :disabled="store.modelChanging"
                          @click="actions.switchReasoning(effort)"
                        >{{ t(reasoningLabels[effort] ?? effort) }}</button>
                      </div>
                    </div>
                    <div v-if="modelListOpen" class="model-list">
                      <header class="model-list-header">
                        <button class="model-back" :aria-label="t('返回模型设置')" :title="t('返回模型设置')" @click="toggleModelList">
                          <span aria-hidden="true">‹</span>
                        </button>
                        <strong>{{ t('选择模型') }}</strong>
                      </header>
                      <div class="model-search-row">
                        <input
                          ref="searchBox"
                          v-model="modelSearch"
                          class="menu-search"
                          :placeholder="t('搜索模型或服务名')"
                          :aria-label="t('搜索模型或服务名')"
                          @keydown.enter="!$event.isComposing && choices[0] && !store.modelChanging && pickModel(choices[0])"
                        />
                        <button class="model-refresh" :disabled="store.providersLoading" @click="actions.loadProviders()">{{ t("刷新") }}</button>
                      </div>
                      <div class="model-results">
                        <p v-if="store.providersLoading" class="menu-note model-status" role="status">{{ t("正在读取模型服务…") }}</p>
                        <p v-else-if="store.providersError" class="menu-note model-status warn" role="status">{{ store.providersError }}</p>
                        <p v-else-if="allChoices.length === 0" class="menu-note model-status">{{ t("还没有能用的模型。到「模型服务」页添加端点、填 Key、写上模型名。") }}</p>
                        <p v-else-if="choices.length === 0" class="menu-note model-status" role="status">{{ t("没有匹配「{query}」的模型。", { query: modelSearch }) }}</p>
                        <section v-for="group in modelGroups" :key="group.providerId">
                          <h4 class="model-channel">{{ group.providerName }}</h4>
                          <button
                            v-for="choice in group.models"
                            :key="`${choice.providerId}/${choice.model}`"
                            class="menu-item"
                            :class="{ picked: choice.providerId === store.providerId && choice.model === store.model }"
                            :aria-pressed="choice.providerId === store.providerId && choice.model === store.model"
                            :disabled="store.modelChanging"
                            @click="pickModel(choice)"
                          >
                            <span class="model-caption">
                              <span class="menu-name" :title="choice.model">{{ choice.model }}</span>
                              <span v-if="choice.context" class="menu-note">{{ formatWindow(choice.context) }}</span>
                            </span>
                            <span v-if="choice.providerId === store.providerId && choice.model === store.model" class="model-check" aria-hidden="true">✓</span>
                          </button>
                        </section>
                      </div>
                    </div>
                  </div>
                </div>

                <!-- 语音输入：录音时显示时长与音量，旁边的 × 丢掉这段。 -->
                <span v-if="voiceState === 'recording'" class="voice-live">
                  <span class="voice-dot" :style="{ transform: `scale(${1 + voiceLevel * 0.9})` }"></span>
                  {{ formatVoiceTime(voiceElapsed) }}
                  <button class="voice-cancel" :title="t(`丢掉这段（Esc）`)" @click="cancelVoice()">×</button>
                </span>
                <button
                  class="mic"
                  :class="{ recording: voiceState === 'recording', busy: voiceState === 'transcribing', off: !sttReady }"
                  :disabled="voiceState === 'transcribing' || voiceState === 'requesting'"
                  :title="voiceTitle"
                  :aria-label="voiceTitle"
                  @click="toggleVoice()"
                >
                  <svg v-if="voiceState !== 'transcribing'" viewBox="0 0 24 24" width="15" height="15" aria-hidden="true">
                    <path
                      fill="currentColor"
                      d="M12 14a3 3 0 0 0 3-3V5a3 3 0 1 0-6 0v6a3 3 0 0 0 3 3Zm5-3a5 5 0 0 1-10 0H5a7 7 0 0 0 6 6.92V21h2v-3.08A7 7 0 0 0 19 11h-2Z"
                    />
                  </svg>
                  <span v-else class="voice-spin" aria-hidden="true"></span>
                </button>
                <button v-if="store.busy" class="stop" :title="t(`停止`)" @click="actions.interrupt()">
                  ■
                </button>
                <button
                  class="send"
                  :disabled="submitting || parsingAttachments || !!store.sessionLoadError || !!store.loadingSession || (!draft.trim() && !attachments.length)"
                  :title="store.busy ? t('排队发送') : t('发送')"
                  :aria-label="store.busy ? t('排队发送') : t('发送')"
                  @click="submit()"
                >
                  ↑
                </button>
              </div>
            </div>
          </div>

        </footer>
        <WorkspaceActivity v-if="showWelcome" />
      </template>
    </template>
  </div>
</template>

<style scoped>
.configuration-notice { display:flex; align-items:flex-start; gap:12px; margin-bottom:10px; padding:10px 14px; border:1px solid var(--rule); border-radius:var(--r-md); background:var(--paper,var(--bg)); color:var(--muted); font-size:12px; line-height:1.6; }
.configuration-notice span { flex:1; }
.configuration-notice button { padding:0 4px; }

.input-queue { max-width: var(--content-width); margin: 0 auto 8px; padding: 10px 12px; max-height: 180px; overflow: auto; border: 1px solid var(--rule); border-radius: 12px; background: var(--surface); font-size: 12px; }
.input-queue:has(.queue-editor) { max-height:300px; }
.queue-head { display: flex; flex-wrap: wrap; gap: 6px; color: var(--ink-2); }
.queue-head span { margin-left: auto; color: var(--muted); }
.queue-item { display: flex; align-items: center; gap: 8px; padding-top: 8px; }
.queue-item p { flex: 1; min-width: 0; margin: 0; white-space: pre-wrap; overflow-wrap: anywhere; display: -webkit-box; -webkit-line-clamp: 2; -webkit-box-orient: vertical; overflow: hidden; }
.queue-item button { flex-shrink: 0; border: 0; border-radius: 6px; padding: 4px 6px; background: var(--hover); color: var(--ink-2); font: inherit; cursor: pointer; }
.queue-item button:disabled { opacity: .5; cursor: default; }
.queue-menu { position:fixed; inset:auto; margin:0; padding:4px; width:160px; border:1px solid var(--rule); border-radius:10px; background:var(--surface); color:var(--ink); box-shadow:0 6px 24px #0002; }
.queue-menu button { width:100%; padding:8px 10px; border:0; border-radius:6px; background:transparent; color:inherit; font:inherit; text-align:left; cursor:pointer; }
.queue-menu button:hover { background:var(--hover); }
.queue-editor { display:grid; gap:8px; padding-top:10px; }
.queue-editor textarea { box-sizing:border-box; width:100%; min-height:72px; resize:vertical; border:1px solid var(--rule); border-radius:8px; padding:8px; background:var(--surface); color:var(--ink); font:inherit; }
.queue-editor p { margin:0; color:var(--danger); }
.queue-editor > div { display:flex; justify-content:flex-end; gap:8px; }
.queue-editor button { padding:5px 10px; border:1px solid var(--rule); border-radius:6px; background:var(--hover); color:var(--ink); font:inherit; cursor:pointer; }
.queue-editor button:disabled { opacity:.5; cursor:default; }
.queue-paused { color: var(--muted); white-space: nowrap; }
.chat {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
  background: var(--ground);

  /* 消息、步骤与输入框共用栏宽；并排阅读时避免重复的内边距挤窄正文。 */
  --content-width: min(790px, 100% - 48px);
}


.gate {
  margin: auto;
  max-width: 44ch;
  text-align: center;
  line-height: 1.7;
}

.gate h2 {
  margin: 0 0 8px;
  font-size: 15px;
}

.gate p {
  margin: 0 0 16px;
  color: var(--muted);
  font-size: 13px;
}

.stream {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 20px 0 8px;
}
.chat:has(.stream.is-welcome) { overflow-y:auto; padding-block:24px; }
.stream.is-welcome { flex:none; margin-top:auto; overflow:visible; padding:0; }
.stream.is-welcome + .composer-wrap { flex:none; padding:0; }
.stream.is-welcome + .composer-wrap textarea { min-height:78px; }
.stream.is-welcome + .composer-wrap :is(.menu, .mention-menu),
.stream.is-welcome + .composer-wrap :deep(.context-details) {
  top:calc(100% + 6px);
  bottom:auto;
  max-height:min(300px, 35vh);
}

.blank {
  margin: 48px auto;
  max-width: 60ch;
  color: var(--muted);
  font-size: 13px;
  text-align: center;
}

/* 用户消息靠右、带底色的气泡；助手消息占满宽度、无底色。
   这个不对称是刻意的：用户说的话短而少，气泡把它们标出来；助手的回答长，
   套在气泡里会挤成一条窄柱子，读长文最费劲的就是行宽不够。 */
.msg {
  font-size: var(--conversation-font-size, 14px);
  max-width: var(--content-width);
  margin: 0 auto 20px;
  padding: 0;
}

.answer-byline { display:flex; align-items:center; gap:7px; width:var(--content-width); margin:0 auto 10px; color:var(--ink-2); font-size:13px; font-weight:650; }
.answer-byline :deep(.mark) { width:19px; height:19px; }
.answer-byline::after { content:""; flex:1; height:1px; margin-left:4px; background:var(--rule); }
.msg.user {
  display: flex;
  justify-content: flex-end;
}

.bubble {
  max-width: 92%;
  padding: 9px 14px;
  border-radius: 14px 14px 3px 14px;
  background: var(--message-tint, var(--surface-2));
  line-height: 1.7;
  white-space: pre-wrap;
  word-break: break-word;
}

.turn-process {
  max-width: var(--content-width);
  margin: 0 auto 16px;
}
.process-head {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  padding: 0;
  min-height: 28px;
  border: 0;
  background: transparent;
  color: var(--muted);
  font: inherit;
  font-size: 13px;
  cursor: pointer;
}
.process-head:hover { color: var(--ink-2); }
.process-head:focus-visible { outline: 2px solid var(--accent); outline-offset: 4px; }
.process-chevron { display: inline-block; transition: transform 0.15s; }
.process-chevron.open { transform: rotate(90deg); }
.process-body { padding-top: 14px; }
.activity-block { margin: 4px 0 18px; }
@media (prefers-reduced-motion: reduce) {
  .process-chevron { transition: none; }
}

.msg.agent {
  margin-bottom: 12px;
  line-height: 1.75;
}

/* 消息下面那一行：复制与时间。**鼠标移到这条消息上才出现**（与 Codex / Claude
   一样）——一屏几十条消息，每条下面常驻一行按钮会盖过正文。用 opacity 而不是
   display:none：位置先占好，出现时正文不会跳。键盘聚焦进来也显示。 */
.msg-meta {
  display: flex;
  align-items: center;
  gap: 6px;
  max-width: var(--content-width);
  margin: -16px auto 14px;
  padding: 0;
  color: var(--muted);
  font-size: 11px;
  opacity: 0;
  transition: opacity 0.12s;
}

.say:hover .msg-meta,
.say:focus-within .msg-meta,
.msg-meta.pinned {
  opacity: 1;
}

/* 与气泡使用同一栏宽和内边距，操作行沿气泡右侧对齐。 */
.user-meta {
  justify-content: flex-end;
  padding: 0;
  gap: 4px;
  font-size: 14px;
  opacity: 1;
}

.meta-copy {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 24px;
  height: 24px;
  padding: 0;
  border: none;
  border-radius: 6px;
  background: transparent;
  color: inherit;
  cursor: pointer;
}

.meta-copy:hover {
  background: var(--active);
  color: var(--ink);
}

.meta-copy svg,
.meta-fork svg {
  width: 14px;
  height: 14px;
  fill: none;
  stroke: currentColor;
  stroke-width: 1.4;
  stroke-linecap: round;
  stroke-linejoin: round;
}


.meta-fork {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  min-height: 24px;
  padding: 3px 7px;
  border: none;
  border-radius: 6px;
  background: transparent;
  color: inherit;
  font: inherit;
  line-height: 18px;
  white-space: nowrap;
  cursor: pointer;
  transition: color 0.12s, background-color 0.12s;
}

.meta-fork svg {
  flex-shrink: 0;
}

.meta-fork:hover:not(:disabled) {
  background: var(--accent-soft);
  color: var(--accent);
}

.meta-fork:active:not(:disabled) {
  background: var(--active);
}

.meta-fork:focus-visible,
.meta-copy:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: 2px;
}

.meta-fork:disabled {
  opacity: 0.4;
  cursor: default;
}

.answer-footer { display:flex; flex-wrap:wrap; align-items:center; gap:6px 10px; max-width:var(--content-width); margin:4px auto 6px; }
.agent-meta { flex-wrap:wrap; margin:0; padding:0; gap:2px; opacity:1; font-size:12px; }
.agent-meta time, .user-meta time { margin-right: 8px; font-size: 11px; font-variant-numeric: tabular-nums; }
.agent-meta button, .user-meta button { display: inline-flex; align-items: center; justify-content: center; width: 28px; min-height: 28px; padding: 0; border: 0; border-radius: 6px; background: transparent; color: var(--muted); cursor: pointer; }
.agent-meta button:hover:not(:disabled), .agent-meta button.selected, .user-meta button:hover:not(:disabled) { background: var(--accent-soft); color: var(--accent); }
.agent-meta button:focus-visible, .user-meta button:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
.meta-feedback svg { width: 14px; height: 14px; fill: none; stroke: currentColor; stroke-width: 1.4; stroke-linecap: round; stroke-linejoin: round; }
.meta-feedback svg.down { transform: rotate(180deg); }

.caret {
  color: var(--accent);
  margin-left: 1px;
}

/* ---------- 助手正文的 Markdown ---------- */

.prose {
  word-break: break-word;
}

.prose :deep(p) {
  margin: 0 0 0.85em;
}

.prose :deep(p:last-child) {
  margin-bottom: 0;
}

.prose :deep(h3),
.prose :deep(h4),
.prose :deep(h5),
.prose :deep(h6) {
  margin: 1.4em 0 0.5em;
  font-size: 1em;
  font-weight: 650;
}

.prose :deep(h3):first-child,
.prose :deep(h4):first-child {
  margin-top: 0;
}

.prose :deep(ul),
.prose :deep(ol) {
  margin: 0 0 0.85em;
  padding-left: 1.4em;
}

.prose :deep(li) {
  margin: 0.25em 0;
}

.prose :deep(.answer-citations) {
  margin-block: 1em;
  padding-top: 0.75em;
  border-top: 1px solid var(--rule);
}

.prose :deep(.answer-citations:last-child) {
  margin-bottom: 0;
}

.prose :deep(.answer-citations-label) {
  margin: 0 0 0.45em;
  color: var(--muted);
  font-size: 0.9em;
  font-weight: 600;
}

.prose :deep(.answer-citations ul) {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(min(100%, 300px), 1fr));
  gap: 6px 8px;
  margin: 0;
  padding: 0;
  list-style: none;
}

.prose :deep(.answer-citations li) {
  display: flex;
  min-width: 0;
  margin: 0;
}

.prose :deep(.answer-citations a) {
  display: block;
  width: 100%;
  padding: 6px 9px;
  border: 1px solid var(--rule);
  border-radius: var(--r-sm);
  line-height: 1.45;
  text-decoration: none;
  overflow-wrap: anywhere;
}

.prose :deep(.answer-citations a:hover),
.prose :deep(.answer-citations a:focus-visible) {
  background: var(--accent-soft);
  text-decoration: underline;
}

.prose :deep(li::marker) {
  color: var(--muted);
}

.prose :deep(code) {
  padding: 0.12em 0.4em;
  border-radius: 4px;
  background: var(--surface-2);
  font-family: var(--mono);
  font-size: 0.88em;
}

.prose :deep(pre) {
  margin: 0 0 0.85em;
  padding: 11px 13px;
  /* 代码块自己横向滚动，别让整页跟着横向滚。 */
  overflow-x: auto;
  border: 1px solid var(--rule);
  border-radius: 10px;
  background: var(--surface-2);
  line-height: 1.55;
}


.prose :deep(pre code) {
  padding: 0;
  background: none;
  font-size: 12px;
}

.prose :deep(blockquote) {
  margin: 0 0 0.85em;
  padding-left: 0.9em;
  border-left: 2px solid var(--rule);
  color: var(--muted);
}

.prose :deep(a:not(.file-ref):not(.file-open-trigger)) {
  color: var(--accent);
  text-decoration-color: color-mix(in srgb, var(--accent) 40%, transparent);
  text-underline-offset: 2px;
}

/* 表格。列多的表（股东表这种）自己横向滚，不能让整页跟着横滚。 */
.prose :deep(.table-wrap) {
  margin: 10px 0;
  overflow-x: auto;
  border: 1px solid var(--rule);
  border-radius: var(--r-md);
}

.prose :deep(table) {
  border-collapse: collapse;
  width: 100%;
  font-size: 12.5px;
  /* 数字列对齐：表格里大多是比例和金额，不等宽会看得很累。 */
  font-variant-numeric: tabular-nums;
}

.prose :deep(th),
.prose :deep(td) {
  padding: 6px 10px;
  text-align: left;
  border-bottom: 1px solid var(--rule);
  white-space: nowrap;
}

.prose :deep(thead th) {
  background: var(--surface-2);
  font-weight: 600;
  color: var(--ink-2);
  position: sticky;
  top: 0;
}

.prose :deep(tbody tr:last-child td) {
  border-bottom: none;
}

.prose :deep(tbody tr:hover) {
  background: var(--hover);
}

.prose :deep(hr) {
  margin: 14px 0;
  border: none;
  border-top: 1px solid var(--rule);
}

.prose :deep(del) {
  color: var(--muted);
}

/* 任务列表：去掉列表符号，复选框顶到左边。 */
.prose :deep(li.task-item) {
  list-style: none;
  margin-left: -1.2em;
}

.prose :deep(li.task-item input) {
  margin: 0 6px 0 0;
  vertical-align: baseline;
}

/* 图片按缩略图显示，点开看原图。 */
.prose :deep(.image-thumb) {
  display: inline-block;
  max-width: 100%;
  margin: 6px 0;
  line-height: 0;
  border: 1px solid var(--rule);
  border-radius: var(--r-md);
  overflow: hidden;
}

.prose :deep(.image-thumb img),
.prose :deep(img) {
  display: block;
  max-width: 100%;
  /* 限高而不是限宽：对话气泡里塞一张原尺寸的图会把整屏顶掉，
     而这里的图多半只是「看一眼是不是这个」。 */
  max-height: 220px;
  width: auto;
  object-fit: contain;
}

/* 模型写的展示型 HTML 也得有个样子。 */
.prose :deep(details) {
  margin: 8px 0;
  padding: 8px 12px;
  border: 1px solid var(--rule);
  border-radius: var(--r-md);
  background: var(--surface-2);
}

.prose :deep(summary) {
  cursor: pointer;
  font-weight: 500;
}

.prose :deep(mark) {
  background: var(--accent-soft);
  color: inherit;
  padding: 0 2px;
  border-radius: 2px;
}

.prose :deep(kbd) {
  padding: 1px 5px;
  border: 1px solid var(--rule-strong);
  border-bottom-width: 2px;
  border-radius: 4px;
  font-family: var(--mono);
  font-size: 11px;
}

/* 脚注区：正文之后的小字，别跟正文抢注意力。 */
.prose :deep(.footnotes) {
  margin-top: 10px;
  font-size: 12px;
  color: var(--muted);
}

.prose :deep(.footnotes-sep) {
  margin: 12px 0 8px;
}

.prose :deep(.footnote-ref a) {
  text-decoration: none;
}

.prose :deep(strong) {
  font-weight: 650;
}

/* ---------- 输入区 ---------- */

/* 贴进来的图片按缩略图显示：气泡里铺一张原图会把对话挤没。 */
.shots {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  margin-bottom: 6px;
}

.shots img {
  max-width: 180px;
  max-height: 140px;
  border-radius: var(--r-sm);
  object-fit: cover;
}

.chips {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  padding: 8px 10px 0;
}

.attach {
  display: flex;
  align-items: center;
  gap: 6px;
  max-width: 220px;
  padding: 3px 6px 3px 3px;
  border: 1px solid var(--rule);
  border-radius: var(--r-full);
  background: var(--surface-2);
}

.attach img {
  width: 22px;
  height: 22px;
  border-radius: var(--r-full);
  object-fit: cover;
}

.attach-icon {
  font-size: 14px;
}

.attach-name {
  min-width: 0;
  font-size: 11.5px;
  color: var(--ink-2);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.attach-x {
  flex: 0 0 auto;
  border: none;
  background: none;
  color: var(--muted);
  font-size: 13px;
  line-height: 1;
  cursor: pointer;
}

.attach-error {
  margin: 6px 10px 0;
  color: var(--danger);
  font-size: 11.5px;
  line-height: 1.5;
}

/* 拖到上面时给一条明显的边：没有反馈的话用户不知道该松手了没有。 */
.composer.dragging {
  border-color: var(--accent, var(--rule-strong));
  background: var(--surface-2);
}

.composer-wrap {
  position: relative;
  padding: 12px 0 16px;
}

.backdrop {
  position: fixed;
  inset: 0;
  z-index: 10;
}

.composer {
  position: relative;
  max-width: var(--content-width);
  margin: 0 auto;
  border: 1px solid var(--rule-strong);
  border-radius: var(--r-lg);
  background: var(--surface);
  box-shadow: var(--shadow-1);
  transition: border-color 0.15s, box-shadow 0.15s;
}


.composer:focus-within {
  border-color: var(--accent);
  box-shadow: 0 0 0 2px var(--accent-soft);
}

/* 输入框本身不要全局表单样式的边框与内阴影——它已经在容器里了。 */
.composer textarea:focus {
  border: none;
  box-shadow: none;
}

.composer textarea {
  display: block;
  width: 100%;
  border: none;
  background: none;
  resize: none;
  padding: 14px 16px 6px;
  font: inherit;
  font-size: var(--conversation-font-size, 14px);
  line-height: 1.6;
  color: inherit;
  outline: none;
}

.bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 6px 8px 8px 12px;
  flex-wrap: wrap;
}

.bar-left,
.bar-right {
  position: relative;
  display: flex;
  align-items: center;
  gap: 4px;
  min-width: 0;
  flex-wrap: wrap;
}
.bar-right { margin-left:auto; }

.chip {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  padding: 3px 9px 3px 6px;
  border: 1px solid transparent;
  border-radius: 999px;
  background: none;
  font-size: 12px;
  color: var(--muted);
  cursor: pointer;
}

.chip:hover {
  border-color: var(--rule);
}

.chip-icon {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 14px;
  height: 14px;
  border: 1.5px solid currentcolor;
  border-radius: 50%;
  font-size: 9px;
  font-weight: 700;
}

/* 全部放行不弹操作确认，用户必须一眼看见自己开着它。 */
.chip[data-policy="auto"] {
  color: var(--muted);
}

.chip[data-policy="always"] {
  color: var(--accent);
}

.chip[data-policy="bypass"] {
  color: var(--danger);
}

.model-button {
  display: block;
  padding: 3px 8px;
  border: 1px solid transparent;
  border-radius: 999px;
  background: none;
  font-size: 12px;
  color: var(--muted);
  cursor: pointer;
  max-width: 24ch;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.model-button:hover {
  border-color: var(--rule);
  color: inherit;
}

.send,
.stop {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 30px;
  height: 30px;
  border: none;
  border-radius: 9px;
  background: var(--action);
  color: var(--on-action);
  font-size: 14px;
  cursor: pointer;
  transition: background-color 0.12s, opacity 0.12s;
}

.send:hover:not(:disabled) {
  opacity: .86;
}

.mic {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 30px;
  height: 30px;
  border: 1px solid var(--rule);
  border-radius: 50%;
  background: transparent;
  color: var(--ink-2);
  cursor: pointer;
  transition: background-color 0.12s, color 0.12s;
}

.mic:hover:not(:disabled) {
  background: var(--surface-2, var(--accent-soft));
  color: var(--ink);
}

.mic.off {
  color: var(--muted);
}

.mic.recording {
  border-color: var(--danger);
  background: var(--danger);
  color: #fff;
}

.mic.busy {
  cursor: progress;
}

.voice-spin {
  width: 13px;
  height: 13px;
  border: 2px solid var(--rule);
  border-top-color: var(--accent);
  border-radius: 50%;
  animation: voice-spin 0.8s linear infinite;
}

@keyframes voice-spin {
  to {
    transform: rotate(360deg);
  }
}

.voice-live {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  color: var(--danger);
  font-size: 12px;
  font-variant-numeric: tabular-nums;
}

.voice-dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  background: var(--danger);
  transition: transform 0.1s linear;
}

.voice-cancel {
  border: none;
  background: transparent;
  color: var(--muted);
  font-size: 14px;
  line-height: 1;
  cursor: pointer;
}

.attach-error .link {
  margin-left: 6px;
  border: none;
  background: none;
  color: var(--accent);
  font-size: inherit;
  cursor: pointer;
  text-decoration: underline;
}

.send:disabled {
  opacity: 0.25;
  cursor: not-allowed;
}

.stop {
  background: var(--danger);
  font-size: 10px;
}

.menu {
  position: absolute;
  bottom: 34px;
  z-index: 20;
  display: flex;
  flex-direction: column;
  min-width: 260px;
  max-height: 320px;
  overflow-y: auto;
  padding: 4px;
  border: 1px solid var(--rule);
  border-radius: var(--r-md);
  background: var(--surface);
  box-shadow: var(--shadow-3);
}

.bar-left .menu {
  left: 0;
}

.bar-left .add-menu {
  min-width: 200px;
  gap: 2px;
  padding: 5px;
}

.add-chip {
  width: 26px;
  height: 26px;
  justify-content: center;
  padding: 0;
  border-radius: var(--r-sm);
}

.add-chip[aria-expanded="true"] {
  background: var(--active);
  color: var(--accent);
}

.add-menu .menu-item {
  min-height: 34px;
  flex-direction: row;
  align-items: center;
  gap: 9px;
  padding: 5px 8px;
  font-size: 13px;
}

.add-chip svg,
.add-menu svg {
  width: 16px;
  height: 16px;
  flex: none;
  fill: none;
  stroke: currentColor;
  stroke-width: 1.5;
  stroke-linecap: round;
  stroke-linejoin: round;
}

.add-menu svg { color: var(--muted); }

.add-menu kbd {
  min-width: 21px;
  margin-left: auto;
  padding: 1px 4px;
  border: 1px solid var(--rule);
  border-radius: 4px;
  color: var(--muted);
  font-size: 11px;
  text-align: center;
}

.add-menu .menu-item:focus-visible {
  background: var(--hover);
  outline: 1px solid var(--accent);
  outline-offset: -1px;
}

.add-menu .menu-item:disabled {
  opacity: 0.5;
  background: none;
  cursor: default;
}

.model-menu {
  right: 0;
  width: min(280px, calc(100vw - 32px));
  min-width: 0;
  max-height: min(360px, 60vh);
  padding: 6px;
  overflow: hidden;
}

.model-menu:has(.model-list) {
  width: min(320px, calc(100vw - 32px));
}

.model-current {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  width: 100%;
  min-height: 32px;
  padding: 5px 8px;
  border: none;
  border-radius: var(--r-sm);
  background: transparent;
  color: var(--ink);
  font: inherit;
  font-size: 13px;
  font-weight: 600;
  text-align: start;
  cursor: pointer;
}

.model-current:hover {
  background: var(--hover);
}

.model-current span:first-child {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.model-disclosure {
  flex: none;
  color: var(--muted);
  font-size: 18px;
  line-height: 1;
}

.model-list {
  display: flex;
  flex-direction: column;
  min-height: 0;
}

.model-list-header {
  display: flex;
  align-items: center;
  gap: 4px;
  padding: 2px 4px 4px;
  font-size: 13px;
}

.model-back {
  display: grid;
  place-items: center;
  width: 26px;
  height: 26px;
  padding: 0;
  border: none;
  border-radius: var(--r-sm);
  background: transparent;
  color: var(--muted);
  font: inherit;
  font-size: 20px;
  line-height: 1;
  cursor: pointer;
}

.model-back:hover {
  background: var(--hover);
  color: var(--ink);
}

.model-search-row {
  display: grid;
  grid-template-columns: minmax(0, 1fr) auto;
  align-items: center;
  gap: 6px;
  padding: 4px 4px 8px;
}

.model-search-row .menu-search {
  position: static;
  width: 100%;
  height: 32px;
  margin: 0;
  background: var(--surface-2);
}

.model-refresh {
  height: 32px;
  padding: 0 9px;
  border: 1px solid transparent;
  border-radius: var(--r-sm);
  background: var(--surface);
  color: var(--ink);
  font: inherit;
  font-size: 12px;
  cursor: pointer;
}

.model-refresh:hover:not(:disabled) {
  background: var(--hover);
}

.model-refresh:disabled {
  opacity: 0.55;
  cursor: default;
}

.reasoning-picker {
  display: grid;
  gap: 5px;
  padding: 4px 2px 2px;
  color: var(--muted);
  font-size: 11px;
}

.reasoning-levels {
  display: flex;
  flex-wrap: wrap;
  gap: 2px;
  padding: 3px;
  border-radius: var(--r-sm);
  background: var(--surface-2);
}

.reasoning-levels button {
  flex: 1 0 auto;
  min-height: 26px;
  padding: 3px 5px;
  border: 1px solid transparent;
  border-radius: var(--r-sm);
  background: none;
  color: var(--ink);
  font: inherit;
  cursor: pointer;
}

.reasoning-levels button:hover:not(:disabled) {
  background: var(--hover);
}

.reasoning-levels button[aria-pressed="true"] {
  border-color: var(--rule);
  background: var(--surface);
  color: var(--accent);
  font-weight: 600;
}

.reasoning-levels button:disabled {
  cursor: default;
}

.model-results {
  min-height: 0;
  overflow-y: auto;
  overscroll-behavior: contain;
  border-top: 1px solid var(--rule);
  padding: 4px 2px 2px;
}

.model-channel {
  position: sticky;
  top: 0;
  margin: 0;
  padding: 7px 10px;
  font-size: 11px;
  color: var(--muted);
  background: var(--surface);
  overflow-wrap: anywhere;
}
.model-results .menu-item {
  display: flex;
  flex-direction: row;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  width: 100%;
  min-height: 43px;
  padding: 6px 8px;
}

.model-results .menu-item.picked {
  background: var(--hover);
}

.model-results .picked .menu-name {
  font-weight: 600;
}

.model-caption {
  display: grid;
  min-width: 0;
  gap: 2px;
}

.model-caption > span {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.model-check {
  color: var(--accent);
  font-size: 13px;
}

.model-status {
  margin: 0;
  padding: 8px;
}

/* 搜索框不跟着列表滚：菜单里一滚就找不到输入框在哪儿了。 */
.menu-search {
  position: sticky;
  top: 0;
  z-index: 1;
  width: calc(100% - 12px);
  margin: 0 6px 4px;
  padding: 5px 8px;
  border: 1px solid var(--rule);
  border-radius: var(--r-sm);
  background: var(--surface);
  color: inherit;
  font-size: 12.5px;
}

.link {
  border: none;
  background: none;
  color: var(--accent);
  font-size: 11px;
  cursor: pointer;
  padding: 0;
}

.menu-item {
  display: flex;
  flex-direction: column;
  gap: 2px;
  padding: 7px 10px;
  border: none;
  border-radius: var(--r-sm);
  background: none;
  text-align: left;
  color: inherit;
  cursor: pointer;
}

.menu-item:hover {
  background: var(--hover);
}

.menu-item.picked {
  background: var(--active);
}

.menu-name {
  font-size: 13px;
}

.menu-note {
  color: var(--muted);
  font-size: 11px;
  line-height: 1.5;
}

.menu-note.warn {
  color: var(--danger);
}


/* @ 引用会话 */
.mention-menu {
  position: absolute;
  left: 8px;
  right: 8px;
  bottom: calc(100% + 6px);
  z-index: 30;
  display: flex;
  flex-direction: column;
  max-height: 300px;
  overflow-y: auto;
  padding: 4px;
  border: 1px solid var(--rule);
  border-radius: var(--r-md);
  background: var(--surface);
  box-shadow: var(--shadow-3);
}

.mention-head {
  padding: 4px 8px 6px;
  color: var(--muted);
  font-size: 11px;
}

.skill-option { flex-direction:column; align-items:stretch; gap:3px; flex-shrink:0; padding:9px 10px; }
.skill-description { color:var(--muted); font-size:12px; line-height:1.5; display:-webkit-box; -webkit-line-clamp:2; -webkit-box-orient:vertical; overflow:hidden; overflow-wrap:anywhere; }

.mention-option {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 12px;
  padding: 6px 8px;
  border: none;
  border-radius: var(--r-sm);
  background: transparent;
  color: var(--ink);
  text-align: left;
  cursor: pointer;
}

.mention-option.on {
  background: var(--accent-soft);
}

.mention-title {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 13px;
}

.mention-meta {
  flex: 0 0 auto;
  color: var(--muted);
  font-size: 11px;
}

/* 与消息同一条中线、同样的左右留白，标签贴着气泡的右边缘。 */
.refs {
  display: flex;
  flex-wrap: wrap;
  justify-content: flex-end;
  gap: 6px;
  max-width: var(--content-width);
  margin: -14px auto 20px;
  padding: 0 28px;
}

.ref {
  max-width: 260px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  padding: 2px 9px;
  border: 1px solid var(--rule);
  border-radius: var(--r-full);
  background: var(--surface);
  color: var(--accent);
  font-size: 11.5px;
  cursor: pointer;
}

.ref:hover {
  background: var(--accent-soft);
}

</style>
