import { BrowserWindow, WebContentsView, type DownloadItem, type WebContents } from "electron";
import { randomUUID } from "node:crypto";
import { basename } from "node:path";

import { tr } from "../shared/i18n.js";
import { notConnected, type ExtensionBridge } from "./browser-bridge.js";
import { cdpKey, pngSize } from "./browser-cdp.js";
import {
  EXTRACT_SCRIPT,
  INDEX_SCRIPT,
  UNTRUSTED_OPEN,
  UNTRUSTED_CLOSE,
  formatExtract,
  formatSnapshot,
  formatTabs,
  type RawSnapshot,
  type TabInfo,
} from "./browser-snapshot.js";

/**
 * 浏览器工具的宿主侧：模型按元素编号操作一个页面。
 *
 * 页面有两种（设置 → 浏览器）：AIClaw 自己的 Chromium 窗口（下面几条说的是它），或者用户
 * 自己的 Chrome / Edge 里的一个后台标签页（经扩展，见 browser-bridge.ts 与 docs/design/browser.md）。
 * 动作只写一份，两种页面各是一个 PageDriver。
 *
 * 为什么用 Electron 自己的窗口而不是接 Playwright / CDP：Electron 里就带着 Chromium，
 * 多装一个浏览器驱动只会让安装包再大一百多兆、还多一层版本对齐。BrowserWindow 能
 * 做到我们要的全部：加载、执行页面脚本、合成输入、截图、后退。
 *
 * 几条约束：
 *   - **窗口可见。** 用户随时能看见模型在干什么、随时能接手（登录、验证码）。
 *     browser-use 默认也是有头的，理由相同。
 *   - **独立分区** `persist:agent-browser`：登录态跨会话留着，但与应用自己的渲染层
 *     完全隔开——网页拿不到 preload、拿不到 Node。
 *   - **页面里跑的脚本只读 DOM、只返回 JSON。** 网页可以改自己的 DOM 来骗这段脚本
 *     （比如把「删除」按钮叫成「下一页」），这与 browser-use 面对的是同一个问题，
 *     防线在两处：返回给模型的内容带不可信边界；打开网址要经用户确认。
 *   - 只放 http / https / data:。file: 能读本机文件，about: 之外的内部页也不该由模型打开。
 */

export type { BrowserResult } from "@aiclaw/agent-client";
import type { BrowserCondition, BrowserRequestParams, BrowserResult, BrowserStep } from "@aiclaw/agent-client";

export type BrowserAction = BrowserRequestParams["action"];
export type BrowserRequest = Omit<BrowserRequestParams, "sessionId" | "turnId">;

/** 等一次加载最多等多久。慢站点十几秒是常态，再久多半是挂了。 */
const LOAD_TIMEOUT_MS = 30_000;
const CONDITION_POLL_MS = 75;
const DEFAULT_CONDITION_MS = 3000;
const DEFAULT_OBSERVATION_MS = 1000;
const MAX_CONDITION_MS = 8000;
const MAX_BATCH_STEPS = 8;
const FORM_NAVIGATION_GRACE_MS = 150;
const POPUP_RETURN_GRACE_MS = 250;

type ConditionMatch = { evidence: string };
type DownloadState = { state: "complete"; path: string } | { state: "pending" | "interrupted" | "cancelled" };
interface DownloadWatch {
  status(): Promise<DownloadState>;
  close(timeoutMs: number): void;
}
const POPUP_RETURN = "The popup closed. Returned to its opener. Check the result before repeating any action.";
const DOWNLOAD_TIMEOUT_MS = 20_000;
const BROWSER_PARTITION = "persist:agent-browser";

const ELEMENT_READY = `el => {
  if (!el || !el.isConnected || !el.getClientRects().length) return false;
  const style = getComputedStyle(el);
  return style.visibility === "visible" && Number(style.opacity) > 0;
}`;
const ELEMENT_ENABLED = `el => !el.matches(":disabled") && !el.closest("[aria-disabled=true], [inert]")`;

function elementLookup(index: number, scope?: string): string {
  if (!scope) return `const el = document.querySelector('[data-aiclaw-i="${index}"]');`;
  return `
    const snapshot = globalThis.__aiclawSnapshot;
    if (snapshot?.id !== ${JSON.stringify(scope)} || snapshot.url !== location.href) return "stale";
    const el = snapshot.targets.get(${index});
    if (!el?.isConnected) return "stale";`;
}

function validateBatch(steps: BrowserStep[]): void {
  if (!Array.isArray(steps) || steps.length < 1 || steps.length > MAX_BATCH_STEPS) throw new Error("Browser batch requires 1–8 steps");
  for (const step of steps) {
    if (!step || !Number.isInteger(step.index) || step.index < 1 || step.index > 150) throw new Error("Invalid browser batch index");
    if (step.action === "click" && step.text === undefined && step.value === undefined) continue;
    if (step.action === "type" && typeof step.text === "string" && [...step.text].length <= 2048 && step.value === undefined) continue;
    if (step.action === "select" && typeof step.value === "string" && step.value.trim() && [...step.value].length <= 256 && step.text === undefined) continue;
    throw new Error("Invalid browser batch step");
  }
}

function conditionExpression(condition: BrowserCondition): string {
  const { kind, selector = "", value = "", timeout_ms: timeout = DEFAULT_CONDITION_MS } = condition;
  if (!Number.isInteger(timeout) || timeout < 100 || timeout > MAX_CONDITION_MS ||
    typeof selector !== "string" || [...selector].length > 300 ||
    typeof value !== "string" || [...value].length > 500) throw new Error("Invalid browser condition bounds");
  if (kind === "url_contains" && !selector && value.trim()) {
    return `location.href.includes(${JSON.stringify(value)}) && ({ evidence: location.href.slice(0, 600) })`;
  }
  if (!((kind === "text_contains" && value.trim()) ||
    ((kind === "visible" || kind === "enabled") && selector.trim() && !value))) throw new Error("Invalid browser condition");
  return `(() => {
    let el;
    try {
      el = ${selector ? `document.querySelector(${JSON.stringify(selector)})` : "document.body"};
    } catch { return "invalid-selector"; }
    if (!(${ELEMENT_READY})(el)) return false;
    ${kind === "text_contains" ? `
      const text = (el.innerText || "").replace(/\\s+/g, " ").trim();
      const wanted = ${JSON.stringify(value.replace(/\s+/g, " ").trim())};
      const at = text.indexOf(wanted);
      return at >= 0 && { evidence: text.slice(Math.max(0, at - 60), at + wanted.length + 60) };`
      : `return ${kind === "enabled" ? `(${ELEMENT_ENABLED})(el) && ` : ""}{ evidence: (el.innerText || "").trim().slice(0, 400) };`}
  })()`;
}

/** 浏览器工具在哪儿干活。 */
export type BrowserBackend = "builtin" | "extension";

/**
 * 一个能被驾驶的页面：AIClaw 自己的浏览器窗口，或者用户浏览器里的一个标签页。
 *
 * 上面的动作（快照、点击、输入、选择、滚动）全是往页面里跑脚本，两边共用一套；
 * 只有加载、按键、截图、后退这几样要各自的能力，放在驱动里。
 */
interface PageDriver {
  /** 有没有已经打开的页面。 */
  hasPage(): Promise<boolean>;
  url(): Promise<string>;
  load(url: string): Promise<void>;
  evaluate<T>(expression: string): Promise<T>;
  pressKey(name: string): Promise<void>;
  /** 后退。没有可以后退的页面返回 false。 */
  back(): Promise<boolean>;
  /** 点击 / 提交后等页面稳定。 */
  settle(graceMs?: number): Promise<void>;
  screenshot(): Promise<{ base64: string; width: number; height: number }>;
  hasPopup(): boolean;
  recoverPopup(): Promise<boolean>;
  startDownload(url: string, timeoutMs: number): DownloadWatch;
}

/** Each running turn owns its pages; completion waits for in-flight operations before cleanup. */
export class TurnBrowsers {
  private readonly turns = new Map<string, { browser: AgentBrowser; tail: Promise<unknown>; abort: AbortController }>();

  constructor(private readonly backend: () => BrowserBackend, private readonly bridge: ExtensionBridge) {}

  private key(sessionId: string, turnId: string): string {
    return JSON.stringify([sessionId, turnId]);
  }

  start(sessionId: string, turnId: string): void {
    this.turns.set(this.key(sessionId, turnId), { browser: new AgentBrowser(this.backend, this.bridge), tail: Promise.resolve(), abort: new AbortController() });
  }

  async perform(request: BrowserRequest & { sessionId: string; turnId: string }): Promise<BrowserResult> {
    const turn = this.turns.get(this.key(request.sessionId, request.turnId));
    if (!turn) throw new Error("Browser operation belongs to an inactive turn");
    const pending = turn.tail.then(() => {
      turn.abort.signal.throwIfAborted();
      return turn.browser.perform(request, turn.abort.signal);
    });
    turn.tail = pending.catch(() => {});
    return pending;
  }

  async finish(sessionId: string, turnId: string): Promise<void> {
    const key = this.key(sessionId, turnId);
    const turn = this.turns.get(key);
    if (!turn) return;
    this.turns.delete(key);
    turn.abort.abort();
    await turn.tail;
    await turn.browser.close();
  }

  async close(): Promise<void> {
    const keys = [...this.turns.keys()].map(key => JSON.parse(key) as [string, string]);
    const results = await Promise.allSettled(keys.map(([sessionId, turnId]) => this.finish(sessionId, turnId)));
    const failed = results.find(result => result.status === "rejected");
    if (failed?.status === "rejected") throw failed.reason;
  }
}

export class AgentBrowser {
  private readonly window = new WindowDriver();
  private readonly tab: ExtensionDriver;
  private readonly backend: () => BrowserBackend;
  private readonly snapshots = new WeakMap<PageDriver, string>();
  private readonly returnedDuringWait = new WeakSet<PageDriver>();

  /**
   * @param backend 现查用哪个后端：用户在设置页里换了，下一步就生效。
   * @param bridge 与浏览器扩展的连接。
   */
  constructor(backend: () => BrowserBackend = () => "builtin", bridge?: ExtensionBridge) {
    this.backend = backend;
    this.tab = new ExtensionDriver(bridge);
  }

  private driver(): PageDriver {
    return this.backend() === "extension" ? this.tab : this.window;
  }

  /** 执行一步。 */
  async perform(request: BrowserRequest, signal?: AbortSignal): Promise<BrowserResult> {
    if (request.action === "tabs" || request.action === "use_tab" || request.action === "navigate") {
      return this.dispatch(request, signal);
    }
    const driver = this.driver();
    if (await driver.recoverPopup()) return this.afterPopupReturn(driver, request, signal);
    try {
      return await this.dispatch(request, signal);
    } catch (error) {
      signal?.throwIfAborted();
      if (driver.hasPopup() && /Render frame was disposed|Object has been destroyed|Target closed/i.test(String(error))) {
        await sleep(POPUP_RETURN_GRACE_MS);
        signal?.throwIfAborted();
      }
      if (!await driver.recoverPopup()) throw error;
      return this.afterPopupReturn(driver, request, signal, true);
    }
  }

  private async afterPopupReturn(driver: PageDriver, request: BrowserRequest, signal?: AbortSignal, dispatched = false): Promise<BrowserResult> {
    this.snapshots.delete(driver);
    switch (request.action) {
      case "snapshot":
        return this.snapshotFrom(driver, POPUP_RETURN, true);
      case "wait":
      case "verify":
      case "extract":
      case "screenshot": {
        const result = await this.dispatch(request, signal);
        return { ...result, text: `${POPUP_RETURN}\n${result.text}` };
      }
      default: {
        const status = dispatched
          ? "The requested action's outcome is unknown. Inspect the opener before repeating it."
          : "The requested action was not executed. Use the new snapshot if the action is still needed.";
        return { ...await this.snapshotFrom(driver, `${POPUP_RETURN} ${status}`, true), failed: true };
      }
    }
  }

  private async dispatch(request: BrowserRequest, signal?: AbortSignal): Promise<BrowserResult> {
    switch (request.action) {
      case "navigate":
        return this.navigate(request.url ?? "");
      case "snapshot":
        return this.snapshot();
      case "batch":
        return this.batch(request.steps ?? [], request.condition, signal);
      case "wait":
      case "verify": {
        if (!request.condition) throw new Error("Browser condition is required");
        const driver = await this.current();
        const match = await this.waitFor(driver, request.condition, DEFAULT_OBSERVATION_MS, signal);
        const prefix = request.action === "verify" ? "Verification" : "Wait";
        return this.workflowSnapshot(driver, match ? `${prefix} matched.` : `${prefix} timed out: expected page state was not observed.`, !match, match?.evidence);
      }
      case "click":
        return this.click(request.index ?? -1);
      case "download":
        return this.download(request.index ?? -1, signal);
      case "type":
        return this.type(request.index ?? -1, request.text ?? "", request.submit === true);
      case "select":
        return this.select(request.index ?? -1, request.value ?? "");
      case "scroll":
        return this.scroll(request.dy ?? 0, request.index ?? -1);
      case "back":
        return this.back();
      case "key":
        return this.key(request.keys ?? "");
      case "extract":
        return this.extract();
      case "screenshot":
        return this.screenshot();
      case "tabs":
        return this.tabs();
      case "use_tab":
        return this.useTab(request.tabId ?? -1);
      default:
        throw new Error(tr("不认识的浏览器操作：{action}", { action: String(request.action) }));
    }
  }

  /** Close owned pages and release user tabs when the turn ends. */
  async close(): Promise<void> {
    this.window.close();
    await this.tab.release();
  }

  /** 必须已经有页面才允许的操作。 */
  private async current(): Promise<PageDriver> {
    const driver = this.driver();
    if (!(await driver.hasPage())) {
      throw new Error(tr("浏览器里还没有打开任何页面，先用 browser_navigate 打开一个网址。"));
    }
    return driver;
  }

  private async navigate(raw: string): Promise<BrowserResult> {
    const url = raw.trim();
    if (!/^(https?:\/\/|data:text\/html)/i.test(url)) {
      throw new Error(tr("只能打开 http/https 网址，给的是：{url}", { url: url.slice(0, 80) }));
    }
    if (this.backend() === "extension" && /^data:/i.test(url)) {
      throw new Error(tr("在你的浏览器里只能打开 http/https 网址。"));
    }
    const driver = this.driver();
    await driver.load(url);
    return this.snapshotFrom(driver, tr("已打开。"));
  }

  private async snapshot(note = ""): Promise<BrowserResult> {
    const driver = await this.current();
    return this.snapshotFrom(driver, note);
  }

  private async snapshotFrom(driver: PageDriver, note = "", includeText = false, evidence?: string): Promise<BrowserResult> {
    const returned = this.returnedDuringWait.delete(driver);
    if (await driver.recoverPopup() || returned) {
      this.snapshots.delete(driver);
      note = note ? `${note} ${POPUP_RETURN}` : POPUP_RETURN;
      includeText = true;
    }
    const raw = await driver.evaluate<RawSnapshot>(`${INDEX_SCRIPT}(${includeText})`);
    if (raw.snapshotId) this.snapshots.set(driver, raw.snapshotId);
    return { text: formatSnapshot(raw, note, evidence) };
  }

  private async click(index: number): Promise<BrowserResult> {
    const driver = await this.current();
    const popup = driver.hasPopup();
    const note = await this.clickElement(driver, index, this.snapshots.get(driver));
    await driver.settle(popup ? POPUP_RETURN_GRACE_MS : undefined);
    return this.snapshotFrom(driver, note, true);
  }

  private async download(index: number, turnSignal?: AbortSignal): Promise<BrowserResult> {
    const timeout = AbortSignal.timeout(DOWNLOAD_TIMEOUT_MS);
    const signal = turnSignal ? AbortSignal.any([turnSignal, timeout]) : timeout;
    const deadline = performance.now() + DOWNLOAD_TIMEOUT_MS;
    const remaining = () => Math.max(1, Math.ceil(deadline - performance.now()));
    let watch: DownloadWatch | undefined;
    try {
      const driver = await untilAbort(this.current(), signal);
      const scope = this.snapshots.get(driver);
      if (!scope) throw new Error("Take a browser snapshot before downloading");
      const url = await untilAbort(driver.evaluate<string>(`(() => {
        ${elementLookup(index, scope)}
        if (!(${ELEMENT_READY})(el) || !(${ELEMENT_ENABLED})(el)) return "stale";
        return el.closest("a[href]")?.href ?? "";
      })()`), signal);
      if (url === "stale") throw new Error("The page or original download link changed");
      if (!/^https?:\/\//i.test(url)) {
        return { failed: true, text: "A verified download receipt requires a direct HTTP(S) link from the current snapshot. No download was started." };
      }
      signal.throwIfAborted();
      watch = driver.startDownload(url, remaining());
      while (true) {
        signal.throwIfAborted();
        const status = await untilAbort(watch.status(), signal);
        if (status.state === "complete") {
          return { text: [
            "Browser confirmed the download completed. The saved filename and path follow as data.",
            UNTRUSTED_OPEN, JSON.stringify({ filename: basename(status.path), path: status.path }), UNTRUSTED_CLOSE,
          ].join("\n") };
        }
        if (status.state !== "pending") {
          return { failed: true, text: `Download receipt unavailable (${status.state}). Check the browser's downloads before retrying.` };
        }
        await untilAbort(sleep(150), signal);
      }
    } catch (error) {
      turnSignal?.throwIfAborted();
      if (timeout.aborted) return { failed: true, text: "Timed out waiting for a completed download. Check the browser's downloads before retrying." };
      if (!watch) throw error;
      return { failed: true, text: `Download receipt unavailable. ${error instanceof Error ? error.message : ""} Check the browser's downloads before retrying.` };
    } finally {
      watch?.close(remaining());
    }
  }

  private async clickElement(driver: PageDriver, index: number, scope?: string, last = true): Promise<string> {
    const outcome = await driver.evaluate<string>(
      `(() => {
        ${elementLookup(index, scope)}
        if (!el) return "missing";
        if (${Boolean(scope)} && (!(${ELEMENT_READY})(el) || !(${ELEMENT_ENABLED})(el))) return "stale";
        if (!${last} && (el.closest("a[href]") || (el.form && el.type === "submit"))) return "navigation";

        el.scrollIntoView({ block: "center", inline: "nearest" });
        const rect = el.getBoundingClientRect();
        if (rect.width === 0 || rect.height === 0) return "hidden";
        el.focus && el.focus();
        if (${Boolean(scope)} && (!el.isConnected || globalThis.__aiclawSnapshot?.url !== location.href)) return "stale";
        el.click();
        return "ok";
      })()`,
    );
    if (outcome === "stale") throw new Error("The page or original target changed");
    if (outcome === "navigation") throw new Error("Put a link or form submission click last in the batch");
    if (outcome === "missing") {
      throw new Error(tr("没有 {index} 号元素：编号来自上一次快照，页面可能已经变了，先 browser_snapshot。", { index }));
    }
    if (outcome === "hidden") throw new Error(tr("{index} 号元素现在不可见，先滚动或展开它所在的区域。", { index }));
    return tr("已点击 {index} 号。", { index });
  }

  private async type(index: number, text: string, submit: boolean): Promise<BrowserResult> {
    const driver = await this.current();
    const popupSubmit = submit && driver.hasPopup();
    const note = await this.typeElement(driver, index, text, submit);
    await driver.settle(popupSubmit ? POPUP_RETURN_GRACE_MS : undefined);
    return this.snapshotFrom(driver, note);
  }

  private async typeElement(driver: PageDriver, index: number, text: string, submit: boolean, scope?: string): Promise<string> {
    const outcome = await driver.evaluate<string>(
      `(() => {
        ${elementLookup(index, scope)}
        if (!el) return "missing";
        if (${Boolean(scope)}) {
          if (!(${ELEMENT_READY})(el) || !(${ELEMENT_ENABLED})(el)) return "stale";
          if (el.matches("[readonly]") || (!el.isContentEditable && !el.matches("textarea, input:not([type]), input[type=text], input[type=search], input[type=email], input[type=url], input[type=tel], input[type=password], input[type=number]"))) return "not-input";
        }
        el.scrollIntoView({ block: "center", inline: "nearest" });
        el.focus();
        if (${Boolean(scope)} && (!el.isConnected || globalThis.__aiclawSnapshot?.url !== location.href)) return "stale";
        if (el.isContentEditable) {
          document.execCommand("selectAll", false, null);
          document.execCommand("insertText", false, ${JSON.stringify(text)});
          return "ok";
        }
        if (!("value" in el)) return "not-input";
        // 用 execCommand 走的是真正的输入路径：React / Vue 的受控输入靠 input 事件
        // 更新状态，直接赋 value 它们看不见。
        el.select && el.select();
        const inserted = document.execCommand("insertText", false, ${JSON.stringify(text)});
        if (!inserted || el.value !== ${JSON.stringify(text)}) {
          el.value = ${JSON.stringify(text)};
          el.dispatchEvent(new Event("input", { bubbles: true }));
          el.dispatchEvent(new Event("change", { bubbles: true }));
        }
        return "ok";
      })()`,
    );
    if (outcome === "stale") throw new Error("The page or original target changed");
    if (outcome === "missing") throw new Error(tr("没有 {index} 号元素：先 browser_snapshot 拿最新编号。", { index }));
    if (outcome === "not-input") throw new Error(tr("{index} 号不是输入框。", { index }));
    if (submit) await driver.pressKey("Enter");
    return submit ? tr("已填入并提交 {index} 号。", { index }) : tr("已填入 {index} 号。", { index });
  }

  private async select(index: number, value: string): Promise<BrowserResult> {
    const driver = await this.current();
    const mayNavigate = await this.selectElement(driver, index, value);
    await driver.settle(mayNavigate ? FORM_NAVIGATION_GRACE_MS : undefined);
    return this.snapshotFrom(driver, tr("已在 {index} 号里选了「{value}」。", { index, value }));
  }

  private async selectElement(driver: PageDriver, index: number, value: string, scope?: string): Promise<boolean> {
    const outcome = await driver.evaluate<string>(
      `(() => {
        ${elementLookup(index, scope)}
        if (!el) return "missing";
        if (${Boolean(scope)}) {
          if (!(${ELEMENT_READY})(el) || !(${ELEMENT_ENABLED})(el)) return "stale";
        }
        if (el.tagName.toLowerCase() !== "select") return "not-select";
        const want = ${JSON.stringify(value)}.trim().toLowerCase();
        const option = Array.from(el.options).find((o) =>
          o.value.toLowerCase() === want || (o.textContent || "").trim().toLowerCase() === want)
          || (!${Boolean(scope)} && Array.from(el.options).find((o) => (o.textContent || "").toLowerCase().includes(want)));
        if (!option || (${Boolean(scope)} && (option.disabled || option.parentElement?.matches("optgroup:disabled")))) return "no-option:" + Array.from(el.options).map((o) => (o.textContent || "").trim()).slice(0, 20).join(" | ");
        const mayNavigate = Boolean(el.form && (el.hasAttribute("onchange") || el.hasAttribute("oninput")));
        el.value = option.value;
        el.dispatchEvent(new Event("input", { bubbles: true }));
        el.dispatchEvent(new Event("change", { bubbles: true }));
        return mayNavigate ? "form-update" : "ok";
      })()`,
    );
    if (outcome === "stale") throw new Error("The page or original target changed");
    if (outcome === "missing") throw new Error(tr("没有 {index} 号元素：先 browser_snapshot 拿最新编号。", { index }));
    if (outcome === "not-select") throw new Error(tr("{index} 号不是下拉框。", { index }));
    if (outcome.startsWith("no-option:")) {
      throw new Error(tr("下拉框里没有「{value}」，可选：{options}", { value, options: outcome.slice(10) }));
    }
    return outcome === "form-update";
  }

  private async workflowSnapshot(driver: PageDriver, note: string, failed = false, evidence?: string): Promise<BrowserResult> {
    try {
      return { ...await this.snapshotFrom(driver, note, true, evidence), failed };
    } catch {
      this.snapshots.delete(driver);
      return { text: `${note} Browser snapshot unavailable; observe again before acting.`, failed: true };
    }
  }

  private async batch(steps: BrowserStep[], expect: BrowserCondition | undefined, signal?: AbortSignal): Promise<BrowserResult> {
    validateBatch(steps);
    const driver = await this.current();
    if (expect) {
      conditionExpression(expect);
      if (expect.selector && !await driver.evaluate<boolean>(`(() => {
        try { document.querySelector(${JSON.stringify(expect.selector)}); return true; }
        catch { return false; }
      })()`)) throw new Error("Invalid CSS selector");
    }
    const scope = this.snapshots.get(driver);
    if (!scope) throw new Error("Take a browser snapshot before running a batch");
    let completed = 0;
    try {
      for (const [offset, step] of steps.entries()) {
        signal?.throwIfAborted();
        if (offset > 0) await driver.settle();
        const ready = await this.poll(driver, `(() => {
          ${elementLookup(step.index, scope)}
          return (${ELEMENT_READY})(el) && (${ELEMENT_ENABLED})(el);
        })()`, 1200, signal);
        if (!ready) throw new Error("The original target did not become ready");
        signal?.throwIfAborted();
        switch (step.action) {
          case "type":
            await this.typeElement(driver, step.index, step.text!, false, scope);
            break;
          case "select":
            if (await this.selectElement(driver, step.index, step.value!, scope)) {
              await driver.settle(FORM_NAVIGATION_GRACE_MS);
            }
            break;
          case "click":
            await this.clickElement(driver, step.index, scope, offset === steps.length - 1);
            break;
        }
        completed++;
      }
      const match = expect && await this.waitFor(driver, expect, DEFAULT_CONDITION_MS, signal);
      if (expect && !match) {
        return this.workflowSnapshot(driver, `Completed ${completed}/${steps.length} actions; verification failed. Do not replay the batch.`, true);
      }
      if (!expect) await driver.settle();
      signal?.throwIfAborted();
      const note = `Completed ${completed}/${steps.length} actions.${match ? " Verification matched. Use this result directly if it answers the task." : ""}`;
      return this.workflowSnapshot(driver, note, false, match?.evidence);
    } catch (error) {
      signal?.throwIfAborted();
      const reason = error instanceof Error ? error.message : "Browser operation failed";
      return this.workflowSnapshot(driver, `Batch stopped after ${completed}/${steps.length} completed actions. Do not replay earlier actions. ${reason}`, true);
    }
  }

  private async waitFor(driver: PageDriver, condition: BrowserCondition, fallback: number, signal?: AbortSignal): Promise<ConditionMatch | undefined> {
    return this.poll<ConditionMatch>(driver, conditionExpression(condition), condition.timeout_ms ?? fallback, signal, true);
  }

  private async poll<T extends true | ConditionMatch = true>(
    driver: PageDriver, expression: string, timeout: number, signal?: AbortSignal, observeOpener = false,
  ): Promise<T | undefined> {
    const deadline = performance.now() + timeout;
    do {
      signal?.throwIfAborted();
      try {
        const result = await withTimeout(driver.evaluate<T | false | "stale" | "invalid-selector">(expression),
          Math.max(1, deadline - performance.now()), "Browser condition timed out");
        signal?.throwIfAborted();
        if (result === "invalid-selector") throw new SyntaxError("Invalid CSS selector");
        if (result === "stale") throw new ReferenceError("The page or original target changed");
        if (result) return result;
      } catch (error) {
        signal?.throwIfAborted();
        if (error instanceof SyntaxError || error instanceof ReferenceError) throw error;
        if (observeOpener && await driver.recoverPopup()) this.returnedDuringWait.add(driver);
        // A navigation can temporarily destroy its JS context; check the condition again.
      }
      const remaining = deadline - performance.now();
      if (remaining <= 0) return undefined;
      await sleep(Math.min(CONDITION_POLL_MS, remaining));
    } while (performance.now() < deadline);
    return undefined;
  }

  private async scroll(dy: number, index: number): Promise<BrowserResult> {
    const driver = await this.current();
    if (index >= 0) {
      const found = await driver.evaluate<boolean>(
        `(() => { const el = document.querySelector('[data-aiclaw-i="${index}"]'); if (!el) return false; el.scrollIntoView({ block: "center" }); return true; })()`,
      );
      if (!found) throw new Error(tr("没有 {index} 号元素。", { index }));
    } else {
      await driver.evaluate(`window.scrollBy(0, ${Math.trunc(dy)})`);
    }
    await driver.settle();
    return this.snapshot(tr("已滚动。"));
  }

  private async back(): Promise<BrowserResult> {
    const driver = await this.current();
    if (!(await driver.back())) throw new Error(tr("没有可以后退的页面。"));
    await driver.settle();
    return this.snapshotFrom(driver, tr("已后退。"));
  }

  private async key(name: string): Promise<BrowserResult> {
    const driver = await this.current();
    const popup = driver.hasPopup();
    await driver.pressKey(name.trim());
    await driver.settle(popup ? POPUP_RETURN_GRACE_MS : undefined);
    return this.snapshot(tr("已按 {key}。", { key: name }));
  }

  private async extract(): Promise<BrowserResult> {
    const driver = await this.current();
    const text = await driver.evaluate<string>(EXTRACT_SCRIPT);
    return { text: formatExtract(await driver.url(), text ?? "") };
  }

  private async screenshot(): Promise<BrowserResult> {
    const driver = await this.current();
    const { base64, width, height } = await driver.screenshot();
    return {
      // 前半句是结果，跟界面语言；后半句教模型怎么用工具，固定英文。
      text:
        tr("已截图（{width}×{height}）。", { width, height }) +
        " Screenshots are only for seeing the layout; still act by the numbers from browser_snapshot.",
      imageBase64: base64,
      width,
      height,
    };
  }

  private async tabs(): Promise<BrowserResult> {
    if (this.backend() !== "extension") {
      const url = this.window.hasOpenPage() ? await this.window.url() : "";
      return {
        text: url
          ? tr(
              "现在用的是 AIClaw 自带的浏览器窗口，只有一个页面：{url}。要操作你自己浏览器里的标签页，在设置 → 浏览器里改成「用我的浏览器」。",
              { url },
            )
          : tr("现在用的是 AIClaw 自带的浏览器窗口，还没有打开页面。"),
      };
    }
    return { text: formatTabs(await this.tab.list(), this.tab.currentTab()) };
  }

  private async useTab(tabId: number): Promise<BrowserResult> {
    if (this.backend() !== "extension") {
      throw new Error(tr("只有在「用我的浏览器」模式下才能接管标签页（设置 → 浏览器）。"));
    }
    await this.tab.use(tabId);
    return this.snapshot(
      tr("已切到标签页 {tabId}。", { tabId }) +
        " It is a page the user opened themselves; before acting, consider whether the user wants you to change it.",
    );
  }
}

type BrowserPage = { window: BrowserWindow; opener?: BrowserPage };

/** AIClaw 自己的浏览器窗口：独立分区、可见。 */
class WindowDriver implements PageDriver {
  private readonly pages = new Set<BrowserPage>();
  private page: BrowserPage | undefined;
  private returned = false;

  close(): void {
    for (const { window } of [...this.pages].reverse()) {
      if (!window.isDestroyed()) window.destroy();
    }
    this.returned = false;
  }

  hasOpenPage(): boolean {
    const url = this.page?.window.webContents.getURL();
    return Boolean(url) && url !== "about:blank";
  }

  async hasPage(): Promise<boolean> {
    return this.hasOpenPage();
  }

  hasPopup(): boolean {
    return Boolean(this.page?.opener);
  }

  async recoverPopup(): Promise<boolean> {
    const returned = this.returned;
    this.returned = false;
    return returned;
  }

  async url(): Promise<string> {
    return this.active().webContents.getURL();
  }

  private watchWindow(window: BrowserWindow, opener?: BrowserPage): void {
    const page = { window, opener };
    this.pages.add(page);
    if (!opener || this.page === opener || this.page?.opener === opener) this.page = page;
    window.webContents.setWindowOpenHandler(({ url }) => {
      if (url !== "about:blank" && !/^https?:\/\//i.test(url)) return { action: "deny" };
      return {
        action: "allow",
        overrideBrowserWindowOptions: {
          webPreferences: { partition: BROWSER_PARTITION, contextIsolation: true, nodeIntegration: false, sandbox: true },
        },
      };
    });
    window.webContents.on("will-navigate", (event, url) => {
      if (!/^https?:\/\//i.test(url) && url !== "about:blank") event.preventDefault();
    });
    window.webContents.on("will-redirect", (event, url) => {
      if (!/^https?:\/\//i.test(url)) event.preventDefault();
    });
    window.webContents.on("did-create-window", child => this.watchWindow(child, page));
    window.on("closed", () => {
      this.pages.delete(page);
      if (this.page !== page) return;
      let target = page.opener;
      while (target && !this.pages.has(target)) target = target.opener;
      this.page = target;
      this.returned = Boolean(target);
    });
  }

  private ensure(): BrowserWindow {
    if (this.page) return this.page.window;
    const window = new BrowserWindow({
      width: 1200,
      height: 860,
      title: tr("AIClaw 浏览器"),
      show: true,
      webPreferences: { partition: BROWSER_PARTITION, contextIsolation: true, nodeIntegration: false, sandbox: true },
    });
    this.watchWindow(window);
    return window;
  }

  private active(): BrowserWindow {
    if (this.returned) throw new Error(POPUP_RETURN);
    return this.ensure();
  }

  startDownload(url: string): DownloadWatch {
    this.active();
    // Only this request can initiate a download from the dedicated contents.
    const { webContents: contents } = new WebContentsView({
      webPreferences: { partition: BROWSER_PARTITION, contextIsolation: true, nodeIntegration: false, sandbox: true },
    });
    const session = contents.session;
    let status: DownloadState = { state: "pending" };
    let item: DownloadItem | undefined;
    const done = (_event: Electron.Event, state: "completed" | "cancelled" | "interrupted") => {
      const path = state === "completed" ? item?.getSavePath() : undefined;
      status = path ? { state: "complete", path } : { state: state === "cancelled" ? state : "interrupted" };
    };
    const started = (_event: Electron.Event, download: DownloadItem, source: WebContents) => {
      if (source !== contents) return;
      session.off("will-download", started);
      item = download;
      item.once("done", done);
    };
    const close = () => {
      session.off("will-download", started);
      item?.off("done", done);
      if (!contents.isDestroyed()) contents.close();
    };
    session.on("will-download", started);
    try {
      contents.downloadURL(url);
    } catch (error) {
      close();
      throw error;
    }
    return { status: async () => status, close };
  }

  async load(url: string): Promise<void> {
    const window = this.ensure();
    await withTimeout(window.loadURL(url), LOAD_TIMEOUT_MS, tr("页面加载超时（30 秒）")).catch((error: unknown) => {
      // loadURL 在某些跳转 / 中止时会抛 ERR_ABORTED，页面其实已经在了；
      // 真失败的话下面取快照时 URL 还是空的，会在那里报。
      const message = String(error instanceof Error ? error.message : error);
      if (!message.includes("ERR_ABORTED")) throw error;
    });
  }

  async evaluate<T>(expression: string): Promise<T> {
    return (await this.active().webContents.executeJavaScript(expression, true)) as T;
  }

  /** 合成一次按键：keyDown + char + keyUp。 */
  async pressKey(name: string): Promise<void> {
    const window = this.active();
    const keyCode = KEY_NAMES[name.toLowerCase()] ?? name;
    window.webContents.sendInputEvent({ type: "keyDown", keyCode });
    if (keyCode.length === 1) window.webContents.sendInputEvent({ type: "char", keyCode });
    window.webContents.sendInputEvent({ type: "keyUp", keyCode });
    await sleep(50);
  }

  async back(): Promise<boolean> {
    const window = this.active();
    if (!window.webContents.navigationHistory.canGoBack()) return false;
    const loaded = onceLoaded(window);
    window.webContents.navigationHistory.goBack();
    await withTimeout(loaded, LOAD_TIMEOUT_MS, tr("后退后页面加载超时"));
    return true;
  }

  /** 导航时等待浏览器加载，站内异步更新由条件等待处理。 */
  async settle(graceMs = 0): Promise<void> {
    const window = this.ensure();
    if (graceMs && !window.webContents.isLoadingMainFrame()) {
      // An inline form handler can submit before Chromium reports the navigation to the host.
      await new Promise<void>(resolve => {
        const finish = () => {
          clearTimeout(timer);
          if (!window.isDestroyed()) window.webContents.off("did-start-loading", finish);
          window.off("closed", finish);
          resolve();
        };
        const timer = setTimeout(finish, graceMs);
        window.webContents.once("did-start-loading", finish);
        window.once("closed", finish);
      });
    }
    if (!window.isDestroyed() && window.webContents.isLoadingMainFrame()) {
      await withTimeout(onceLoaded(window), LOAD_TIMEOUT_MS, tr("页面加载超时（30 秒）")).catch(() => undefined);
    }
  }

  async screenshot(): Promise<{ base64: string; width: number; height: number }> {
    // 页面刚加载完时合成器可能还没出第一帧，capturePage 拿到的是空图（CI 的虚拟显示上
    // 常见，实际使用中也会碰到）。空的就等一下再截，最多三次。
    let image = await this.active().webContents.capturePage();
    for (let attempt = 0; attempt < 3 && image.isEmpty(); attempt++) {
      await sleep(300);
      image = await this.active().webContents.capturePage();
    }
    const { width, height } = image.getSize();
    return { base64: image.toPNG().toString("base64"), width, height };
  }
}

/**
 * 用户自己浏览器里的一个标签页，经「AIClaw 浏览器助手」扩展驱动（见 browser-bridge.ts）。
 *
 * 默认只操作 AIClaw 自己开的后台标签页：第一次 navigate 时在用户最近用的窗口里开一个
 * **不切过去**的标签页，之后都在它上面。用户说「就在我这个页面上」时，模型先
 * browser_tabs 再 browser_use_tab 接管那一个。
 */
class ExtensionDriver implements PageDriver {
  private tabId: number | null = null;
  private readonly openers = new Map<number, number>();
  private readonly usedTabs = new Set<number>();
  private readonly owner = randomUUID();
  private created = false;
  private readonly bridge: ExtensionBridge | undefined;

  constructor(bridge?: ExtensionBridge) {
    this.bridge = bridge;
  }

  private connection(): ExtensionBridge {
    if (!this.bridge) throw new Error(notConnected());
    return this.bridge;
  }

  currentTab(): number | null {
    return this.tabId;
  }

  /** Only close pages created by this driver; selected user tabs are detached, never closed. */
  async release(): Promise<void> {
    this.tabId = null;
    const bridge = this.bridge;
    if (!bridge) return;
    try {
      await Promise.all([...this.usedTabs].map(tabId => bridge.request("detach", { tabId })));
    } finally {
      this.usedTabs.clear();
      this.openers.clear();
      if (this.created) await bridge.request("tabs.cleanup", { owner: this.owner });
    }
  }

  async list(): Promise<TabInfo[]> {
    return this.connection().request<TabInfo[]>("tabs.list");
  }

  async use(tabId: number): Promise<void> {
    const tabs = await this.list();
    const tab = tabs.find(tab => tab.tabId === tabId);
    if (!tab) {
      throw new Error(tr("没有编号为 {tabId} 的网页标签页，先 browser_tabs 看一眼。", { tabId }));
    }
    if (!this.usedTabs.has(tabId) && this.usedTabs.size > 0) {
      const opener = tab.openerTabId ?? await this.connection().request<number | null>("tabs.opener", { tabId }).catch(() => null);
      if (opener !== null && this.usedTabs.has(opener)) this.openers.set(tabId, opener);
    }
    this.tabId = tabId;
    this.usedTabs.add(tabId);
  }

  hasPopup(): boolean {
    return this.tabId !== null && this.openers.has(this.tabId);
  }

  async recoverPopup(): Promise<boolean> {
    if (this.tabId === null) return false;
    const opener = this.openers.get(this.tabId);
    if (opener === undefined) return false;
    const bridge = this.connection();
    try {
      await bridge.request("tabs.get", { tabId: this.tabId });
      return false;
    } catch (error) {
      if (!String(error).includes("No tab")) throw error;
    }
    this.openers.delete(this.tabId);
    this.tabId = null;
    try {
      const tab = await bridge.request<TabInfo>("tabs.get", { tabId: opener });
      if (!/^https?:\/\//i.test(tab.url)) return false;
    } catch (error) {
      if (!String(error).includes("No tab")) throw error;
      return false;
    }
    this.tabId = opener;
    return true;
  }

  startDownload(url: string, timeoutMs: number): DownloadWatch {
    const bridge = this.connection();
    const watchId = randomUUID();
    const deadline = performance.now() + timeoutMs;
    let closed = false;
    const started = bridge.request("downloads.start", { watchId, tabId: this.tabId, url }, timeoutMs).catch((error: unknown) => {
      if (String(error).includes("扩展不认识")) throw new Error("Update and reload the AIClaw browser extension to use download receipts.");
      throw error;
    });
    return {
      status: async () => {
        await started;
        if (closed) throw new Error("Download observation ended");
        return bridge.request<DownloadState>("downloads.status", { watchId }, Math.max(1, Math.ceil(deadline - performance.now())));
      },
      close: remaining => {
        closed = true;
        void bridge.request("downloads.release", { watchId }, remaining).catch(() => {});
      },
    };
  }

  async hasPage(): Promise<boolean> {
    if (this.tabId === null) return false;
    try {
      await this.connection().request("tabs.get", { tabId: this.tabId });
      return true;
    } catch (error) {
      if (String(error).includes("No tab")) {
        // 用户把那个标签页关了：下次 navigate 重新开一个。
        if (!this.openers.has(this.tabId)) this.tabId = null;
        return false;
      }
      throw error;
    }
  }

  async url(): Promise<string> {
    return this.evaluate<string>("location.href");
  }

  async load(url: string): Promise<void> {
    const bridge = this.connection();
    if (this.tabId !== null) {
      try {
        await bridge.request("tabs.navigate", { tabId: this.tabId, url });
        return;
      } catch (error) {
        if (!String(error).includes("No tab")) throw error;
        this.openers.delete(this.tabId);
        this.tabId = null;
      }
    }
    this.created = true;
    const tab = await bridge.request<TabInfo>("tabs.create", { url, owner: this.owner });
    this.tabId = tab.tabId;
    this.usedTabs.add(tab.tabId);
  }

  private async cdp<T>(method: string, params: Record<string, unknown> = {}, timeoutMs?: number): Promise<T> {
    if (this.tabId === null) throw new Error(tr("浏览器里还没有打开任何页面，先用 browser_navigate 打开一个网址。"));
    return this.connection().request<T>("cdp", { tabId: this.tabId, method, params }, timeoutMs);
  }

  async evaluate<T>(expression: string): Promise<T> {
    const response = await this.cdp<{
      result?: { value?: unknown };
      exceptionDetails?: { text?: string; exception?: { description?: string } };
    }>("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true, userGesture: true });
    if (response.exceptionDetails) {
      const detail = response.exceptionDetails.exception?.description ?? response.exceptionDetails.text ?? tr("脚本出错");
      throw new Error(tr("页面脚本出错：{detail}", { detail: detail.split("\n")[0] ?? "" }));
    }
    return response.result?.value as T;
  }

  async pressKey(name: string): Promise<void> {
    const key = cdpKey(name);
    if (!key) throw new Error(tr("不认识的按键：{key}", { key: name }));
    const base = { key: key.key, code: key.code, windowsVirtualKeyCode: key.windowsVirtualKeyCode };
    await this.cdp("Input.dispatchKeyEvent", { type: key.text ? "keyDown" : "rawKeyDown", ...base, text: key.text });
    await this.cdp("Input.dispatchKeyEvent", { type: "keyUp", ...base });
    await sleep(50);
  }

  async back(): Promise<boolean> {
    const canGoBack = await this.evaluate<boolean>("history.length > 1");
    if (!canGoBack) return false;
    await this.connection().request("tabs.back", { tabId: this.tabId });
    return true;
  }

  async settle(graceMs = 0): Promise<void> {
    const deadline = Date.now() + LOAD_TIMEOUT_MS;
    const graceDeadline = Date.now() + graceMs;
    while (Date.now() < deadline) {
      const tab = await this.connection().request<{ status?: string }>("tabs.get", { tabId: this.tabId }).catch(error => {
        if (this.hasPopup() && String(error).includes("No tab")) return null;
        throw error;
      });
      if (!tab) return;
      if (tab.status === "loading") {
        await sleep(200);
        continue;
      }
      const remaining = graceDeadline - Date.now();
      if (remaining <= 0) break;
      await sleep(Math.min(remaining, 50));
    }
  }

  async screenshot(): Promise<{ base64: string; width: number; height: number }> {
    // 后台标签页可能截不出来（浏览器不给不可见的页面合成画面）：限时，并把话说明白。
    const response = await this.cdp<{ data?: string }>("Page.captureScreenshot", { format: "png" }, 15_000).catch(
      (error: unknown) => {
        throw new Error(
          tr("截图失败：{error}。后台标签页有时截不了图，操作仍可按 browser_snapshot 的编号进行。", {
            error: error instanceof Error ? error.message : String(error),
          }),
        );
      },
    );
    const base64 = response.data ?? "";
    const { width, height } = pngSize(Buffer.from(base64, "base64"));
    return { base64, width, height };
  }
}

/** 常见按键名到 Electron keyCode 的映射；其余原样传。 */
const KEY_NAMES: Record<string, string> = {
  enter: "Return",
  return: "Return",
  esc: "Escape",
  escape: "Escape",
  tab: "Tab",
  space: "Space",
  backspace: "Backspace",
  delete: "Delete",
  up: "Up",
  arrowup: "Up",
  down: "Down",
  arrowdown: "Down",
  left: "Left",
  arrowleft: "Left",
  right: "Right",
  arrowright: "Right",
  pageup: "PageUp",
  pagedown: "PageDown",
  home: "Home",
  end: "End",
};

function onceLoaded(window: BrowserWindow): Promise<void> {
  return new Promise((resolve) => {
    const done = (): void => {
      if (!window.isDestroyed()) {
        window.webContents.off("did-finish-load", done);
        window.webContents.off("did-fail-load", done);
      }
      window.off("closed", done);
      resolve();
    };
    window.webContents.once("did-finish-load", done);
    window.webContents.once("did-fail-load", done);
    window.once("closed", done);
  });
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function withTimeout<T>(promise: Promise<T>, ms: number, message: string): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(message)), ms);
    promise.then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (error) => {
        clearTimeout(timer);
        reject(error);
      },
    );
  });
}

function untilAbort<T>(promise: Promise<T>, signal: AbortSignal): Promise<T> {
  return new Promise((resolve, reject) => {
    const abort = () => reject(signal.reason);
    if (signal.aborted) abort();
    else signal.addEventListener("abort", abort, { once: true });
    promise.then(
      value => { signal.removeEventListener("abort", abort); resolve(value); },
      error => { signal.removeEventListener("abort", abort); reject(error); },
    );
  });
}
