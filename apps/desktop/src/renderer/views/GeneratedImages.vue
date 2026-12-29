<script setup lang="ts">
import { onMounted, onUnmounted, reactive, ref, watch } from "vue";
import { svgPreview } from "../svg-preview";
import { actions } from "../store";
import { describeError } from "../errors";
import { t } from "../i18n";
import { filename } from "../file-card";

const props = defineProps<{ paths: string[]; sessionId?: string; embedded?: boolean; alt?: string }>();
defineEmits<{ loaded: [] }>();
const root = ref<HTMLElement | null>(null);
const visible = ref(false);
const media = reactive<Record<string, { dataUrl?: string; error?: string }>>({});
let observer: IntersectionObserver | undefined;

async function readImage(path: string, sessionId?: string) {
  if (!/\.svg$/i.test(path)) return actions.readMedia(path, sessionId);
  if (!sessionId) throw new Error(t("图片无法显示"));
  const file = await window.aiclaw.files.preview(path, sessionId) as { content: string } | null;
  const dataUrl = file && svgPreview(file.content);
  if (!dataUrl) throw new Error(t("图片无法显示"));
  return { kind: "image", dataUrl };
}

// Load only turns that enter the viewport, including restored history.
onMounted(() => {
  observer = new IntersectionObserver(entries => {
    if (entries.some(entry => entry.isIntersecting)) {
      visible.value = true;
      observer?.disconnect();
    }
  });
  if (root.value) observer.observe(root.value);
});
onUnmounted(() => observer?.disconnect());
let revision = 0;
watch(() => props.sessionId, () => { revision++; for (const path of Object.keys(media)) delete media[path]; });
watch(() => [visible.value, props.paths, props.sessionId] as const, () => {
  if (!visible.value) return;
  for (const path of props.paths) {
    if (media[path]) continue;
    media[path] = {};
    const request = revision;
    void readImage(path, props.sessionId).then(file => {
      if (request !== revision) return;
      media[path] = file.kind === "image" ? { dataUrl: file.dataUrl } : { error: t("图片无法显示") };
    }).catch(error => { if (request === revision) media[path] = { error: describeError(error) }; });
  }
}, { deep: true });
</script>

<template>
  <div ref="root" class="generated-images" :class="{ multiple: paths.length > 1, embedded }">
    <figure v-for="path in paths" :key="path">
      <button v-if="media[path]?.dataUrl && !media[path]?.error" class="image-preview" :aria-label="t('查看大图')">
        <img :src="media[path]!.dataUrl" :alt="alt || path" @load="$emit('loaded')" @error="media[path] = { error: t('图片无法显示') }" />
      </button>
      <p v-else-if="media[path]?.error" class="image-error" role="status">{{ media[path]!.error }}</p>
      <p v-else class="image-loading">{{ t("正在读取…") }}</p>
      <figcaption><button class="image-path" @click="actions.openFile(path, false, sessionId)">{{ filename(path) }}</button></figcaption>
    </figure>
  </div>
</template>

<style scoped>
.generated-images { display: flex; flex-wrap: wrap; gap: 16px; max-width: var(--content-width); margin: 12px auto 20px; padding: 0 28px; }
.generated-images.embedded { margin: 12px 0; padding: 0; max-width: 100%; }
figure { margin: 0; max-width: 100%; }
.image-preview img { display: block; max-width: min(480px, 100%); max-height: 480px; width: auto; height: auto; border-radius: 12px; }
.multiple figure { width: min(180px, 100%); }
.multiple .image-preview { width: 100%; }
.multiple .image-preview img { width: 100%; height: 180px; object-fit: contain; border-radius: 8px; }
.image-path { margin-top: 7px; padding: 0; border: 0; background: transparent; color: var(--muted); font-size: 12px; overflow-wrap: anywhere; text-align: left; cursor: pointer; }
.image-path:hover { text-decoration: underline; }
.image-loading, .image-error { margin: 8px 0; font-size: 13px; color: var(--muted); }
.image-error { color: var(--danger); }
</style>
