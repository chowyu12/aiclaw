<script setup lang="ts">
import SettingsIcon from "./SettingsIcon.vue";
import SettingsHeading from "./SettingsHeading.vue";
import { computed, onMounted, ref } from "vue";
import { actions, store } from "../store";
import { t } from "../i18n";

/**
 * 技能管理：这台机器上所有能用的技能，按来源分组。
 *
 * 分组就是目录：自己的 ~/.agents/skills（「通用」，Codex、Cursor 等也读它）、插件带的、
 * 项目里的 .claude/skills、Claude Code、Codex、npm 全局包。同名技能只保留优先级最高那组里的一个，
 * 所以组的顺序也是「同名时谁说了算」的顺序。
 *
 * 自己目录里的能删能关；别处的只能关——那是人家的目录，在这里删掉会让那边也一起没了。
 */

type SkillRow = (typeof store.skills)[number];

interface SkillGroup {
  source: string;
  /** 这一组技能所在的目录，给人看「它们在哪儿」。 */
  dir: string;
  writable: boolean;
  skills: SkillRow[];
}

/** 组的顺序，与主进程 skill-roots.ts 里的优先级一致。插件来源不止一个，按前缀归到同一位。 */
const ORDER = ["通用", "AIClaw", "插件", "项目", "Claude Code", "Codex", "npm 全局"];

/** 插件来源的标签形如「插件 · 名字」（见主进程 skills.ts）。 */
const PLUGIN_PREFIX = "插件 · ";

/**
 * 来源标签给人看的说法。标签本身由主进程按中文给出（分组、排序都认它），
 * 这里只在显示时换成当前语言；认不出的（Claude Code、Codex 这类专名）原样显示。
 */
function sourceLabel(source: string): string {
  if (source === "通用") return t("通用");
  if (source === "项目") return t("项目");
  if (source === "npm 全局") return t("npm 全局");
  if (source.startsWith(PLUGIN_PREFIX)) return t("插件 · {name}", { name: source.slice(PLUGIN_PREFIX.length) });
  return source;
}

function rank(source: string): number {
  const index = ORDER.findIndex((label) => source === label || source.startsWith(`${label} `));
  return index < 0 ? ORDER.length : index;
}

/** 技能目录的上一级，就是这组的根。渲染层没有 node 的 path，按两种分隔符手切。 */
function parentDir(dir: string): string {
  const cut = Math.max(dir.lastIndexOf("/"), dir.lastIndexOf("\\"));
  return cut > 0 ? dir.slice(0, cut) : dir;
}

const groups = computed<SkillGroup[]>(() => {
  const byLabel = new Map<string, SkillGroup>();
  for (const skill of store.skills) {
    const group = byLabel.get(skill.source);
    if (group) {
      group.skills.push(skill);
      // 同一来源的技能不一定在同一个目录下（npm 全局有好几个 node_modules），
      // 目录只在全组一致时显示，否则留空。
      if (group.dir !== parentDir(skill.dir)) group.dir = "";
    } else {
      byLabel.set(skill.source, {
        source: skill.source,
        dir: parentDir(skill.dir),
        writable: skill.writable,
        skills: [skill],
      });
    }
  }
  return [...byLabel.values()].sort(
    (a, b) => rank(a.source) - rank(b.source) || a.source.localeCompare(b.source, "zh"),
  );
});

/**
 * 收起的组。记在 localStorage 里：这是「我不想看 Codex 那一堆」这种个人偏好，
 * 重开应用不该复位；但它只是便利，读写失败（隐私模式、被清空）就当全展开。
 */
const COLLAPSED_KEY = "skills.collapsedGroups";
const collapsed = ref<Set<string>>(new Set());
try {
  const raw = localStorage.getItem(COLLAPSED_KEY);
  if (raw) collapsed.value = new Set(JSON.parse(raw) as string[]);
} catch {
  // 见上面的说明。
}

function toggleGroup(source: string): void {
  const next = new Set(collapsed.value);
  if (next.has(source)) next.delete(source);
  else next.add(source);
  collapsed.value = next;
  try {
    localStorage.setItem(COLLAPSED_KEY, JSON.stringify([...next]));
  } catch {
    // 记不住就记不住，本次会话里照样生效。
  }
}

onMounted(() => void actions.refreshSkills());

async function remove(id: string, name: string): Promise<void> {
  if (!confirm(t("删除技能「{name}」？目录会从本机移除，不可恢复。", { name }))) return;
  await actions.deleteSkill(id);
}
</script>

<template>
  <div class="page settings-screen">
    <section>
      <SettingsHeading icon="skills" :title="t('技能')">
        <template #actions>
          <button class="ghost" @click="actions.openSkillsDir()">{{ t("打开技能目录") }}</button>
          <button class="ghost" @click="actions.refreshSkills()">{{ t("刷新") }}</button>
        </template>
      </SettingsHeading>
      <details class="skills-help">
        <summary>{{ t("技能目录与加载规则") }}</summary>
        <p class="sub">
          {{ t("一个技能就是一个目录，里面放") }} <code>SKILL.md</code>{{ t("：开头写 name 与 description，下面写清楚什么时候用、怎么做。模型只在系统提示词里看到名字与用途，判断用得上时才把正文取出来——所以 description 要写清楚") }}<strong>{{ t("什么时候用") }}</strong>{{ t("。") }}
        </p>
        <p class="sub">
          {{ t("AIClaw 的技能目录是") }} <code>~/.agents/skills</code>{{ t("——") }}<code>npx skills add -g</code> {{ t("装的就在这里，Codex、Cursor、Gemini CLI 等也读它，装一次各处都能用。这里还会一并列出 Claude Code（") }}<code>~/.claude/skills</code>{{ t("）、Codex（") }}<code>~/.codex/skills</code>{{ t("）、当前工作目录的") }} <code>.claude/skills</code>{{ t("、npm 全局包里的技能，以及启用中的插件带来的——它们是同一种格式，没必要在这里再装一遍。别处的技能可以关掉但删不了，去它自己的位置删（插件带的随插件停用一起消失）。同名时按这个顺序取第一个：通用 > 插件 > 项目 > Claude Code > Codex > npm。") }}
        </p>
      </details>

      <p v-if="store.skills.length === 0" class="note settings-empty-state">
        {{ t("还没有技能。点「打开技能目录」，在里面建一个子目录放 SKILL.md。") }}
      </p>

      <div v-for="group in groups" :key="group.source" class="group">
        <!-- 整行都能点，收起/展开这一组。收起时顺带说有几个开着的，别让人为此展开。 -->
        <button class="group-head" :aria-expanded="!collapsed.has(group.source)" @click="toggleGroup(group.source)">
          <SettingsIcon class="disclosure-icon" name="chevron" />
          <span class="badge" :class="{ external: !group.writable }">{{ sourceLabel(group.source) }}</span>
          <span class="count">
            {{ t("{n} 个", { n: group.skills.length }) }}<template v-if="collapsed.has(group.source)"> {{ t("· {n} 个启用", { n: group.skills.filter((s) => s.enabled).length }) }}</template>
          </span>
          <span v-if="group.dir" class="group-dir" :title="group.dir">{{ group.dir }}</span>
          <span v-if="!group.writable" class="group-note">{{ t("只能关，不能删") }}</span>
        </button>

        <article
          v-for="skill in collapsed.has(group.source) ? [] : group.skills"
          :key="skill.id"
          class="card"
          :class="{ off: !skill.enabled }"
        >
        <div class="card-head">
          <div class="who">
            <span class="name">{{ skill.name }}</span>
            <span class="dir" :title="skill.dir">{{ skill.dirName }}</span>
          </div>
          <label class="toggle">
            <input
              type="checkbox"
              :checked="skill.enabled"
              @change="actions.toggleSkill(skill.id, ($event.target as HTMLInputElement).checked)"
            />
            {{ t("启用") }}
          </label>
          <!-- 别处目录里的技能不给删按钮：那是人家 Claude Code / Codex 的东西，
               在这里删掉会让那边也一起没了。 -->
          <button
            v-if="skill.writable"
            class="icon"
            :title="t(`删除`)"
            @click="remove(skill.id, skill.name)"
          ><SettingsIcon name="trash" /></button>
        </div>
        <p class="desc">{{ skill.description || t("（没写 description——模型无从判断什么时候该用它）") }}</p>
        </article>
      </div>
    </section>
  </div>
</template>

<style scoped>
.skills-help { border-inline-start: 2px solid var(--rule-strong); padding-inline-start: 12px; }
.skills-help summary { cursor: pointer; color: var(--ink-2); font-size: 13px; }
.skills-help .sub { margin: 8px 0 0; overflow-wrap: anywhere; }

section {
  display: flex;
  flex-direction: column;
  gap: 14px;
  margin: 0 auto 26px;
}

.sub {
  margin: 0;
  color: var(--muted);
  font-size: 12px;
  line-height: 1.75;
}

.actions {
  display: flex;
  gap: 8px;
  align-items: center;
}

.group {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

/* 组头压得比卡片轻：它是分隔，不是内容。整行是一个按钮，点哪儿都能收起。 */
.group-head {
  display: flex;
  align-items: baseline;
  gap: 8px;
  min-width: 0;
  padding: 6px 4px;
  border: none;
  border-radius: var(--r-sm);
  background: none;
  text-align: left;
  color: inherit;
  cursor: pointer;
}

.group-head:hover {
  background: var(--hover);
}

.count {
  color: var(--muted);
  font-size: 11.5px;
  white-space: nowrap;
}

.group-dir {
  flex: 1;
  min-width: 0;
  color: var(--muted);
  font-family: var(--mono);
  font-size: 11px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.group-note {
  color: var(--muted);
  font-size: 11px;
  white-space: nowrap;
}

.card {
  display: flex;
  flex-direction: column;
  gap: 7px;
  padding: 14px 16px;
  border: 1px solid var(--rule);
  border-radius: var(--r-lg);
  background: var(--surface);
  box-shadow: var(--shadow-1);
}

/* 停用的技能压暗但不隐藏：让用户看得见自己关了什么。 */
.card.off {
  background: var(--surface-2);
}

.card-head {
  display: flex;
  align-items: center;
  gap: 10px;
}

.who {
  flex: 1;
  min-width: 0;
  display: flex;
  align-items: baseline;
  gap: 8px;
}

.name {
  font-size: 13.5px;
  font-weight: 550;
}

.dir {
  color: var(--muted);
  font-family: var(--mono);
  font-size: 11px;
}

.badge {
  padding: 1px 7px;
  border-radius: var(--r-full);
  background: var(--accent-soft);
  color: var(--accent);
  font-size: 10.5px;
  white-space: nowrap;
}

/* 别处来的用中性色：强调色留给「这是我们自己的」。 */
.badge.external {
  background: var(--surface-2);
  color: var(--muted);
}

.toggle {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  gap: 5px;
  font-size: 12px;
  color: var(--ink-2);
  cursor: pointer;
  /* 不加这条「启用」会被挤到复选框下面一行。 */
  white-space: nowrap;
}

.toggle input {
  width: auto;
}

.icon {
  flex: 0 0 auto;
  width: 24px;
  height: 24px;
  border: none;
  border-radius: var(--r-sm);
  background: none;
  color: var(--muted);
  font-size: 15px;
  line-height: 1;
  cursor: pointer;
}

.icon:hover {
  background: var(--danger-soft);
  color: var(--danger);
}

.desc {
  margin: 0;
  color: var(--ink-2);
  font-size: 12.5px;
  line-height: 1.7;
}

.note {
  margin: 0;
  color: var(--muted);
  font-size: 12px;
  line-height: 1.7;
}

.note.warn {
  color: var(--danger);
  background: var(--danger-soft);
  padding: 10px 13px;
  border-radius: var(--r-md);
}
</style>
