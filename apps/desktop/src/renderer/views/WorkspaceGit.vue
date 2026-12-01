<script setup lang="ts">
import { computed, ref } from "vue";
import type { WorkspaceGitGroup, WorkspaceGitView } from "../../shared/types";
import { t } from "../i18n";

const props = defineProps<{ sessionId: string }>();
const view = ref<WorkspaceGitView>();
const loading = ref(false);
const failed = ref(false);
const selected = ref<{ path: string; group: WorkspaceGitGroup }>();
const diff = ref<Extract<WorkspaceGitView, { kind: "diff" }>>();
const diffFailed = ref(false);
let previewRequest = 0;
const groups = computed(() => {
  const entries = view.value?.kind === "status" ? view.value.entries : [];
  return [
    { id: "staged", label: "已暂存", files: entries.filter(file => file.index !== " " && file.index !== "?") },
    { id: "unstaged", label: "未暂存", files: entries.filter(file => file.worktree !== " " && file.worktree !== "?") },
    { id: "untracked", label: "未跟踪", files: entries.filter(file => file.index === "?" && file.worktree === "?") },
  ] as const;
});

async function refresh() {
  if (loading.value) return;
  loading.value = true;
  failed.value = false;
  selected.value = undefined;
  diff.value = undefined;
  previewRequest++;
  try {
    view.value = await window.aiclaw.files.git(props.sessionId, { kind: "status" });
  } catch {
    view.value = undefined;
    failed.value = true;
  } finally {
    loading.value = false;
  }
}

function onToggle(event: Event) {
  if ((event.currentTarget as HTMLDetailsElement).open && !view.value && !failed.value) void refresh();
}

async function preview(path: string, group: WorkspaceGitGroup) {
  const request = ++previewRequest;
  selected.value = { path, group };
  diff.value = undefined;
  diffFailed.value = false;
  try {
    const result = await window.aiclaw.files.git(props.sessionId, { kind: "diff", path, group });
    if (request !== previewRequest) return;
    if (result.kind === "diff") diff.value = result;
    else diffFailed.value = true;
  } catch {
    if (request === previewRequest) diffFailed.value = true;
  }
}
</script>

<template>
  <section class="workspace-git">
    <details @toggle="onToggle">
      <summary>{{ t("Git 工作区") }}</summary>
      <div class="git-actions">
        <small>{{ t("只读") }}</small>
        <button type="button" class="git-refresh" :disabled="loading" @click="refresh">{{ t("刷新") }}</button>
      </div>
      <p v-if="loading">{{ t("加载中…") }}</p>
      <p v-else-if="failed" role="status">{{ t("无法读取 Git 状态") }}</p>
      <p v-else-if="view?.kind === 'no-repo'">{{ t("当前工作区没有 Git 仓库") }}</p>
      <template v-else-if="view?.kind === 'status'">
        <p v-if="!view.entries.length">{{ t("工作区没有 Git 变更") }}</p>
        <div v-for="group in groups" v-show="group.files.length" :key="group.id" class="git-group">
          <strong>{{ t(group.label) }} · {{ group.files.length }}</strong>
          <template v-for="file in group.files" :key="file.path">
            <span v-if="group.id === 'untracked'" class="git-file" :title="file.path">{{ file.path }}</span>
            <button v-else type="button" class="git-file" :title="file.path"
              :aria-pressed="selected?.path === file.path && selected.group === group.id" @click="preview(file.path, group.id)">
              <span>{{ file.path }}</span>
              <small>{{ group.id === 'staged' ? file.index : file.worktree }}</small>
            </button>
            <div v-if="selected?.path === file.path && selected.group === group.id">
              <p v-if="diffFailed" role="status">{{ t("无法读取 Git 差异") }}</p>
              <template v-else-if="diff">
                <pre v-if="diff.patch" tabindex="0">{{ diff.patch }}</pre>
                <p v-else>{{ t("该文件当前没有差异") }}</p>
                <p v-if="diff.truncated">{{ t("差异较长，已截断") }}</p>
              </template>
              <p v-else>{{ t("加载中…") }}</p>
            </div>
          </template>
        </div>
        <p v-if="view.truncated">{{ t("变更文件较多，仅显示前 300 项") }}</p>
      </template>
    </details>
  </section>
</template>

<style scoped>
summary {
  cursor: pointer;
  min-height: 26px;
  padding: 5px 6px;
  border-radius: 6px;
  font-size: 11px;
  font-weight: 600;
  color: var(--muted);
}
summary:hover { background: var(--hover); }
.git-actions, button.git-file {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
}
.git-actions, p, small, strong { color: var(--muted); }
.git-actions, .git-group { margin: 8px 0; }
.git-refresh, button.git-file {
  border: 0;
  border-radius: 6px;
  background: transparent;
  color: inherit;
  cursor: pointer;
}
.git-refresh { padding: 4px 6px; }
.git-file {
  display: block;
  width: 100%;
  padding: 5px 6px;
  text-align: left;
  font-size: 12px;
}
.git-file, .git-file span {
  overflow: hidden;
  white-space: nowrap;
  text-overflow: ellipsis;
}
button:hover, button[aria-pressed="true"], pre { background: var(--hover); }
pre {
  margin: 4px 0;
  padding: 8px;
  max-height: 240px;
  overflow: auto;
  border: 1px solid var(--rule);
  border-radius: 6px;
  font-size: 11px;
}
p { margin: 8px 0; font-size: 12px; }
</style>
