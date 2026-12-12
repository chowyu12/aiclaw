import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./tauri-computer-overlay.css";

interface OverlayState {
  phase: "observing" | "controlling" | "paused";
  app: string;
  pid: number;
  window: number;
  english: boolean;
}

const copy = {
  en: {
    observing: "AIClaw is observing",
    controlling: "AIClaw is controlling",
    paused: "AIClaw paused",
    pause: "Pause",
    resume: "Resume",
    stop: "Stop",
    failure: "Action failed",
  },
  zh: {
    observing: "AIClaw 正在观察",
    controlling: "AIClaw 正在控制",
    paused: "AIClaw 已暂停",
    pause: "暂停",
    resume: "恢复",
    stop: "停止",
    failure: "操作失败",
  },
};

const status = document.querySelector<HTMLElement>("#status")!;
const target = document.querySelector<HTMLElement>("#target")!;
const buttons = {
  pause: document.querySelector<HTMLButtonElement>("#pause")!,
  resume: document.querySelector<HTMLButtonElement>("#resume")!,
  stop: document.querySelector<HTMLButtonElement>("#stop")!,
};
let revision = 0;
let state: OverlayState | null = null;

function render(next: OverlayState | null): void {
  state = next;
  buttons.pause.hidden = next === null || next.phase === "paused";
  buttons.resume.hidden = next?.phase !== "paused";
  buttons.stop.hidden = next === null;
  if (!next) return;
  const labels = next.english ? copy.en : copy.zh;
  document.documentElement.lang = next.english ? "en" : "zh-CN";
  document.body.dataset.mode = next.phase;
  status.textContent = labels[next.phase];
  const identity = next.english
    ? `Process ${next.pid} · Window ${next.window}`
    : `进程 ${next.pid} · 窗口 ${next.window}`;
  target.textContent = next.app ? `${next.app} · ${identity}` : identity;
  for (const action of ["pause", "resume", "stop"] as const) {
    buttons[action].textContent = labels[action];
  }
}

for (const action of ["pause", "resume", "stop"] as const) {
  buttons[action].addEventListener("click", (event) => {
    if (!event.isTrusted || !state || buttons[action].hidden) return;
    const requestedRevision = revision;
    const labels = state.english ? copy.en : copy.zh;
    void invoke("desktop_overlay_control", { action }).catch(() => {
      if (revision === requestedRevision) status.textContent = labels.failure;
    });
  });
}

async function initialize(): Promise<void> {
  await listen<OverlayState | null>("aiclaw://computer-overlay", ({ payload }) => {
    revision++;
    render(payload);
  });
  const initial = revision;
  const current = await invoke<OverlayState | null>("desktop_overlay_status");
  if (revision === initial) render(current);
}

void initialize().catch(console.error);
