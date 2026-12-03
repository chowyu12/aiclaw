<script setup lang="ts">
withDefaults(defineProps<{ size?: "sm" | "md"; compact?: boolean }>(), { size: "md" });
</script>

<template>
  <div class="logo" :class="`logo--${size}`" role="img" aria-label="AIClaw">
    <img class="mark" src="../../../assets/icon.png" alt="" />
    <span v-if="!compact" class="wordmark">AIClaw</span>
  </div>
</template>

<style scoped>
.logo {
  display: inline-flex;
  align-items: center;
  gap: 9px;
  flex-shrink: 0;
  line-height: 1;
}

.mark {
  display: block;
  object-fit: contain;
}

.wordmark {
  font-weight: 650;
  letter-spacing: 0.01em;
  color: var(--ink);
  white-space: nowrap;
}

.logo--md .mark {
  width: 26px;
  height: 26px;
}

.logo--md .wordmark {
  font-size: 13.5px;
}

.logo--sm .mark {
  width: 22px;
  height: 22px;
  border-radius: 6px;
}

.logo--sm .wordmark {
  font-size: 12.5px;
}
</style>
