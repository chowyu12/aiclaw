import { createApp } from "vue";
import App from "./App.vue";
import "./styles.css";
import "./modern-theme.css";
import "./mint-theme.css";

async function mount(): Promise<void> {
  if (import.meta.env.MODE === "tauri") {
    const { installTauriBridge } = await import("./tauri-bridge");
    await installTauriBridge();
  }
  createApp(App).mount("#app");
}

void mount().catch(error => {
  const root = document.querySelector("#app");
  if (root) root.textContent = error instanceof Error ? error.message : String(error);
});
