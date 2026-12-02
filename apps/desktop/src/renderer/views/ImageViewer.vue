<script setup lang="ts">
import { ref } from "vue";
import { t } from "../i18n";

const dialog = ref<HTMLDialogElement>();
const image = ref<{ src: string; alt: string }>();
const originalSize = ref(false);

function openFrom(event: MouseEvent): void {
  if (!(event.target instanceof Element)) return;
  const trigger = event.target.closest("button.image-preview, a.image-thumb");
  const thumbnail = trigger?.querySelector("img") ??
    (event.target.matches(".prose img") ? event.target as HTMLImageElement : null);
  if (!thumbnail?.getAttribute("src") || !dialog.value) return;
  event.preventDefault();
  image.value = { src: thumbnail.currentSrc || thumbnail.src, alt: thumbnail.alt };
  originalSize.value = false;
  dialog.value.showModal();
}
defineExpose({ openFrom });
</script>

<template>
  <dialog ref="dialog" class="image-viewer" :aria-label="t('查看大图')" @keydown.esc.stop @close="image = undefined" @click.self="dialog?.close()">
    <div class="viewer-stage" @click.self="dialog?.close()">
      <button v-if="image" type="button" class="viewer-zoom" :class="{ original: originalSize }" :aria-label="t('原始尺寸')" :aria-pressed="originalSize" @click="originalSize = !originalSize">
        <img referrerpolicy="no-referrer" :src="image.src" :alt="image.alt" />
      </button>
    </div>
    <button type="button" class="viewer-close" :aria-label="t('关闭图片预览')" autofocus @click="dialog?.close()">×</button>
  </dialog>
</template>

<style scoped>
.image-viewer { position: fixed; inset: 0; width: 100%; height: 100%; max-width: none; max-height: none; padding: 0; margin: 0; border: 0; background: transparent; color: var(--ink); }
.image-viewer::backdrop { background: color-mix(in srgb, var(--surface) 64%, transparent); backdrop-filter: blur(4px); }
.viewer-stage { position: absolute; inset: 0; display: flex; overflow: auto; padding: 40px 24px; overscroll-behavior: contain; }
.viewer-zoom { flex: none; margin: auto; padding: 0; border: 0; background: transparent; box-shadow: 0 6px 30px #0003; cursor: zoom-in; }
.viewer-zoom img { display: block; width: auto; height: auto; max-width: calc(100vw - 48px); max-height: calc(100vh - 80px); }
.viewer-zoom.original { cursor: zoom-out; }
.viewer-zoom.original img { max-width: none; max-height: none; }
.viewer-close { position: absolute; top: 10px; right: 16px; width: 30px; height: 30px; padding: 0; border: 1px solid var(--rule); border-radius: 50%; background: var(--surface); color: inherit; font-size: 20px; line-height: 1; cursor: pointer; }
</style>
