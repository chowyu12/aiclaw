import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { closeSync, existsSync, openSync } from "node:fs";
import { copyFile, mkdtemp, open, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { app, shell } from "electron";

import { tr } from "../shared/i18n.js";
import type { UpdatePhase } from "../shared/types.js";
import { isNewer, normalizeVersion } from "./version.js";

/**
 * 检查更新。
 *
 * macOS 的 Squirrel.Mac 自动更新要求 Developer ID 签名；当前包未签名，
 * 因此 macOS 做的是「发现新版本并帮你装」：
 * 提示 → 用户点一下 → 下载 zip → 一段脱离父进程的脚本替换 .app 并重开。
 * Windows 下载并校验 Setup.exe，启动交互安装器后退出，由用户确认安装；Linux 下载 ZIP。
 *
 * 检查官网清单和 GitHub 稳定版，同版本优先使用官网安装包。包名与
 * .github/workflows/release.yml 与 package-win-installer.mjs 的产物命名一致。
 */

const REPO = "chowyu12/aiclaw";
const LATEST_RELEASE = `https://api.github.com/repos/${REPO}/releases/latest`;
const RELEASES_PAGE = `https://github.com/${REPO}/releases`;
const MIRROR = "https://zhouyimo.cn/downloads";
const OSS = "https://goaiclaw.oss-cn-shanghai.aliyuncs.com/releases";
type Release = {tag_name?: string; draft?: boolean; prerelease?: boolean; assets?: {name?: string; browser_download_url?: string; oss_download_url?: string; digest?: string}[]};

async function releaseMetadata(url: string): Promise<Release> {
  const response = await fetch(url, {signal: AbortSignal.timeout(8000), headers: { Accept:"application/json", "Cache-Control":"no-cache" }});
  if (!response.ok) throw Error("HTTP " + response.status);
  return await response.json() as Release;
}

type Progress = (received: number, total: number, phase?: UpdatePhase) => void;

export interface UpdateStatus {
  current: string;
  latest: string;
  hasUpdate: boolean;
  /** 查不到时的原因，给界面显示用。空串表示这次查成功了。 */
  error: string;
  /**
   * 这个平台点一下能不能把新版本弄下来。
   *
   * macOS 替换 .app 并重开；Windows 启动安装器（旧 Release 退回 ZIP）；Linux 下载 ZIP。
   */
  canInstall: boolean;
  /** 界面上那个按钮该写什么。 */
  installLabel: string;
}

/** 这台机器该下哪个包。与 release.yml 的 zip 命名一致。 */
function assetName(tag: string): string {
  const arch = process.arch === "arm64" ? "arm64" : "x64";
  switch (process.platform) {
    case "darwin":
      return `AIClaw-${tag}-mac-${arch}.zip`;
    case "win32":
      return `AIClaw-${tag}-win-x64.zip`;
    default:
      return `AIClaw-${tag}-linux-x64.zip`;
  }
}

export class Updater {
  /**
   * 已经下好、等着装的那一份。
   *
   * 记着 tag 是为了在版本又更新时作废它：拿一个旧包去「重启更新」，
   * 用户会发现重启完版本号没变，而这种错没人会怀疑到缓存上。
   */
  private prepared = { tag: "", path: "" };
  /** 最近一次查到的各资源下载地址，按文件名。 */
  private assets = new Map<string, {url: string; digest?: string}>();
  private mirrorAssets = new Map<string, {fallback:string; digest:string}>();
  private downloads = new Map<string, { promise: Promise<string>; listeners: Set<Progress>; received: number; total: number }>();
  private installing: Promise<{ started: boolean; detail: string }> | undefined;

  private readonly log: (line: string) => void;

  constructor(log: (line: string) => void = () => undefined) { this.log = log; }

  async check(): Promise<UpdateStatus> {
    const current = app.getVersion();
    const canInstall = true;
    let installLabel = process.platform === "darwin" ? tr("升级并重启") : tr("下载新版本");
    try {
      const [site, github] = await Promise.allSettled([
        releaseMetadata(MIRROR + "/latest.json"), releaseMetadata(LATEST_RELEASE),
      ]);
      let release: Release | undefined;
      const mirrored = new Map<string, {fallback:string; digest:string}>();
      try {
        if (site.status === "rejected") throw site.reason;
        release = site.value;
        if (!/^v\d+\.\d+\.\d+$/.test(release.tag_name ?? "") || !release.assets?.length) throw Error("Invalid release manifest");
        for (const asset of release.assets) {
          if (!asset.name || !/^[a-zA-Z0-9._-]+$/.test(asset.name) ||
              asset.browser_download_url !== MIRROR + "/" + release.tag_name + "/" + asset.name ||
              !/^sha256:[a-f0-9]{64}$/.test(asset.digest || "")) throw Error("Invalid mirror asset");
          if (asset.oss_download_url !== undefined) {
            if (asset.oss_download_url !== OSS + "/" + release.tag_name + "/" + asset.name) throw Error("Invalid OSS asset");
            asset.browser_download_url = asset.oss_download_url;
          }
          mirrored.set(asset.name, {fallback: RELEASES_PAGE + "/download/" + release.tag_name + "/" + asset.name, digest: asset.digest!.slice(7)});
        }
      } catch {
        mirrored.clear();
        release = undefined;
      }
      const published = github.status === "fulfilled" ? github.value : undefined;
      const tag = published?.tag_name;
      if (published && tag && !published.draft && !published.prerelease && /^v\d+\.\d+\.\d+$/.test(tag) &&
          published.assets?.some(asset => asset.browser_download_url && (asset.name === assetName(tag) ||
            (process.platform === "win32" && asset.name === this.windowsInstallerName(normalizeVersion(tag))))) &&
          (!release || isNewer(tag, release.tag_name!))) {
        release = published;
        mirrored.clear();
      }
      if (!release) {
        throw github.status === "rejected" ? github.reason : Error("Invalid release metadata");
      }
      const latest = normalizeVersion(release.tag_name ?? "");
      this.mirrorAssets = mirrored;
      this.assets = new Map();
      for (const asset of release.assets ?? []) {
        if (asset.name && asset.browser_download_url) {
          const digest = asset.digest?.match(/^sha256:([a-f0-9]{64})$/)?.[1];
          this.assets.set(asset.name, {url: asset.browser_download_url, digest});
        }
      }
      if (process.platform === "win32" && this.assets.has(this.windowsInstallerName(latest))) {
        installLabel = tr("下载安装更新");
      }
      return { current, latest, hasUpdate: isNewer(latest, current), canInstall, installLabel, error: "" };
    } catch (error) {
      // 查不到不是错误状态，只是这次没查到。网络不通时不该在界面上报红。
      return {
        current, latest: "", hasUpdate: false, canInstall, installLabel,
        error: error instanceof Error ? error.message : String(error),
      };
    }
  }

  /**
   * 后台把新版本下好，等用户点「重启更新」。
   *
   * 发现新版本就先下好，点下去只剩替换与重开——两三秒的事；否则那几十秒
   * 卡在用户按下按钮之后，他只能盯着一个不动的界面等。
   *
   * 只在 macOS 上做；Windows 安装包等用户主动点击后再下载。
   */
  async prepare(
    onProgress?: Progress,
  ): Promise<{ ready: boolean; version: string; detail: string }> {
    if (process.platform !== "darwin") {
      return { ready: false, version: "", detail: tr("这个平台不支持自动下载") };
    }
    const status = await this.check();
    if (!status.hasUpdate || !status.latest) {
      return { ready: false, version: "", detail: status.error };
    }
    const tag = `v${status.latest}`;
    if (this.prepared.tag === tag && existsSync(this.prepared.path)) {
      return { ready: true, version: status.latest, detail: this.prepared.path };
    }
    try {
      const path = await this.download(assetName(tag), onProgress);
      this.prepared = { tag, path };
      return { ready: true, version: status.latest, detail: path };
    } catch (error) {
      // 下不下来不报到界面上：用户没点过任何东西，弹一条他看不懂的错误只是打扰。
      // 点「升级」时还会再试一次，那时候失败才该说。
      return { ready: false, version: status.latest, detail: error instanceof Error ? error.message : String(error) };
    }
  }

  /**
   * 下载安装包，边下边报进度。
   *
   * 分片读而不是 arrayBuffer()：后者要等下完才有第一个字节，也就没有进度可报——
   * 用户点完「升级」看到的会是一个不动的按钮，几十秒后应用突然退出。
   */
  private download(
    file: string,
    onProgress?: Progress,
    directory?: string,
  ): Promise<string> {
    const key = `${directory ?? ""}/${file}`;
    const active = this.downloads.get(key);
    if (active) {
      if (onProgress) active.listeners.add(onProgress);
      onProgress?.(active.received, active.total, "downloading");
      return active.promise;
    }
    const task = { promise: Promise.resolve(""), listeners: new Set(onProgress ? [onProgress] : []), received: 0, total: 0 };
    task.promise = this.downloadFile(file, (received, total) => {
      task.received = received; task.total = total;
      for (const listener of task.listeners) listener(received, total, "downloading");
    }, directory).finally(() => this.downloads.delete(key));
    this.downloads.set(key, task);
    return task.promise;
  }

  private async downloadFile(file: string, onProgress: Progress, directory?: string): Promise<string> {
    const asset = this.assets.get(file);
    if (!asset) throw new Error(tr("最新版本里没有 {file}", { file }));
    const mirror = this.mirrorAssets.get(file);
    try { return await this.downloadFrom(file, asset.url, onProgress, directory, asset.digest); }
    catch (error) {
      if (!mirror) throw error;
      this.log("Retrying download from GitHub: " + file);
      return this.downloadFrom(file, mirror.fallback, onProgress, directory, mirror.digest);
    }
  }

  private async downloadFrom(file:string, url:string, onProgress:Progress, directory?:string, digest?:string):Promise<string> {
    const hash = digest ? createHash("sha256") : undefined;
    const folder = directory ?? await mkdtemp(join(tmpdir(), "aiclaw-download-"));
    const target = join(folder, file);
    const controller = new AbortController();
    const stall = () => controller.abort(new Error(tr("下载连续 30 秒没有收到数据，请重试或从发布页下载。")));
    let idle = setTimeout(stall, 30_000);
    const deadline = setTimeout(() => controller.abort(new Error(tr("下载超过 10 分钟，请重试或从发布页下载。"))), 600_000);
    let received = 0;
    this.log(`Downloading ${file}`);
    try {
      onProgress(0, 0, "downloading");
      const response = await fetch(url, { signal: controller.signal });
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      const total = Number(response.headers.get("content-length") ?? 0);
      const reader = response.body?.getReader();
      if (!reader) throw new Error(tr("这个平台的 fetch 不支持流式读取"));
      const output = await open(target, "wx");
      try {
        clearTimeout(idle); idle = setTimeout(stall, 30_000);
        onProgress(0, total, "downloading");
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          clearTimeout(idle); idle = setTimeout(stall, 30_000);
          hash?.update(value);
          await output.writeFile(value);
          received += value.length;
          onProgress(received, total, "downloading");
        }
        if (hash && hash.digest("hex") !== digest) throw Error("SHA256 mismatch");
        if (!received || (total > 0 && received !== total)) throw new Error(tr("下载文件不完整，请重新下载。"));
      } finally { await output.close(); }
      this.log(`Downloaded ${file}: ${received} bytes`);
      return target;
    } catch (error) {
      const failure = controller.signal.aborted ? controller.signal.reason : error;
      this.log(`Download failed for ${file} after ${received} bytes: ${failure instanceof Error ? failure.message : String(failure)}`);
      await rm(directory ? target : folder, { recursive: !directory, force: true }).catch(() => undefined);
      throw failure;
    } finally {
      clearTimeout(idle); clearTimeout(deadline); controller.abort();
    }
  }

  /**
   * 下载并安装最新版。
   *
   * macOS：脱离父进程跑一段替换脚本。脚本第一件事是等我们退出——它要替换的
   * 就是**正在运行的我们自己**，所以这个子进程必须 detached + unref，
   * 不然它会跟着我们一起死，用户看到的是应用退了但没升级。
   *
   * Windows 交给交互安装器，不传静默安装参数；旧版本只有 ZIP 时保持下载行为。
   * Linux 仍只下载并在文件管理器里显示。
   */
  install(onProgress?: Progress): Promise<{ started: boolean; detail: string }> {
    if (!this.installing) this.installing = this.installOnce(onProgress).finally(() => { this.installing = undefined; });
    return this.installing;
  }

  private async installOnce(onProgress?: Progress): Promise<{ started: boolean; detail: string }> {
    onProgress?.(0, 0, "checking");
    if (process.platform === "win32") return this.installWindows(onProgress);
    if (process.platform !== "darwin") return this.downloadOnly(onProgress);
    if (!app.isPackaged) {
      return { started: false, detail: tr("开发模式下不替换自己；打好的包才能一键升级。") };
    }
    try {
      const status = await this.check();
      if (status.error) throw new Error(status.error);
      if (!status.hasUpdate) return { started: false, detail: tr("当前已是最新版本") };
      const tag = status.latest ? `v${status.latest}` : "";
      if (!tag) throw new Error(status.error || tr("查不到最新版本"));
      // 后台已经下好同一个版本就直接用，别再下一遍。
      const zip =
        this.prepared.tag === tag && existsSync(this.prepared.path)
          ? this.prepared.path
          : await this.download(assetName(tag), onProgress);
      onProgress?.(0, 0, "installing");
      this.log(`Starting macOS replacement for ${tag}`);
      this.replaceAndRelaunch(zip);
      app.quit();
      return { started: true, detail: tr("已下载完成，正在替换并重新打开。") };
    } catch (error) {
      await shell.openExternal(RELEASES_PAGE);
      return {
        started: false,
        detail: tr("自动升级失败（{error}），已打开发布页。", { error: error instanceof Error ? error.message : String(error) }),
      };
    }
  }

  private windowsInstallerName(version: string): string {
    return `AIClaw-v${version}-win-x64-setup.exe`;
  }

  private async installWindows(
    onProgress?: Progress,
  ): Promise<{ started: boolean; detail: string }> {
    if (!app.isPackaged) {
      return { started: false, detail: tr("开发模式下不替换自己；打好的包才能一键升级。") };
    }
    let directory = "";
    try {
      const status = await this.check();
      if (status.error) throw new Error(status.error);
      if (!status.hasUpdate) return { started: false, detail: tr("当前已是最新版本") };
      if (!/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(status.latest)) throw new Error(tr("查不到最新版本"));
      const name = this.windowsInstallerName(status.latest);
      if (!this.assets.has(name)) return this.downloadOnly(onProgress);
      directory = await mkdtemp(join(tmpdir(), "aiclaw-update-"));
      const installer = await this.download(name, onProgress, directory);
      onProgress?.(0, 0, "verifying");
      const sums = await this.download("SHA256SUMS.txt", undefined, directory);
      const entry = (await readFile(sums, "utf8")).split(/\r?\n/).map(line => /^([a-f0-9]{64})\s+\*?(?:\.\/)?(.+)$/i.exec(line)).find(match => match?.[2] === name);
      const actual = createHash("sha256").update(await readFile(installer)).digest("hex");
      if (!entry || entry[1]!.toLowerCase() !== actual) throw new Error(tr("安装包校验失败，请重新下载。"));
      onProgress?.(0, 0, "installing");
      const error = await shell.openPath(installer);
      if (error) throw new Error(error);
      app.quit();
      return { started: true, detail: tr("已启动安装器，请确认安装；完成后可重新打开 AIClaw。") };
    } catch (error) {
      if (directory) await rm(directory, { recursive: true, force: true }).catch(() => undefined);
      await shell.openExternal(RELEASES_PAGE);
      return { started: false, detail: tr("自动升级失败（{error}），已打开发布页。", { error: error instanceof Error ? error.message : String(error) }) };
    }
  }

  /**
   * macOS：等自己退出，解包，替换当前的 .app，去掉 quarantine，再打开。
   *
   * 替换的是**我们正在运行的那个 bundle**（从可执行文件路径往上找 .app），
   * 不假定装在 /Applications——用户可能放在别处。先解到临时目录、确认里面
   * 真有 .app 再动原位置：解一半失败的话，原来的应用还完好。
   */
  private replaceAndRelaunch(zip: string): void {
    const bundle = resolve(dirname(app.getPath("exe")), "..", "..");
    const quote = (value: string) => `'${value.replaceAll("'", "'\\''")}'`;
    const log = join(app.getPath("userData"), "update-install.log");
    const script = [
      "set -e",
      `BUNDLE=${quote(bundle)}`,
      `EXECUTABLE=${quote(basename(app.getPath("exe")))}`,
      'TMP=""; STAGE=""; BACKED_UP=0; INSTALLED=0',
      'cleanup() {',
      '  code=$?; trap - EXIT',
      '  if [ "$code" -ne 0 ]; then',
      '    echo "Update failed (exit $code); attempting recovery"',
      '    if [ "$BACKED_UP" = 1 ]; then',
      '      if [ "$INSTALLED" = 1 ]; then rm -rf "$BUNDLE"; fi',
      '      if mv "$STAGE/previous.app" "$BUNDLE"; then',
      '        echo "Previous application restored"',
      '      else',
      '        echo "Recovery could not finish; previous application preserved at $STAGE/previous.app"',
      '      fi',
      '    fi',
      '    if [ -d "$BUNDLE" ]; then open "$BUNDLE" || true; fi',
      '  fi',
      '  if [ -n "$TMP" ]; then rm -rf "$TMP"; fi',
      '  if [ -n "$STAGE" ] && { [ "$code" = 0 ] || [ ! -e "$STAGE/previous.app" ]; }; then rm -rf "$STAGE"; fi',
      '  exit "$code"',
      '}',
      'trap cleanup EXIT',
      'echo "Starting application replacement"',
      `while kill -0 ${process.pid} 2>/dev/null; do sleep 0.2; done`,
      `TMP=$(mktemp -d)`,
      `ditto -x -k ${quote(zip)} "$TMP"`,
      `NEW=$(find "$TMP" -maxdepth 2 -name '*.app' -print -quit)`,
      '[ -n "$NEW" ] && [ -f "$NEW/Contents/Info.plist" ] && [ -x "$NEW/Contents/MacOS/$EXECUTABLE" ] || { echo "Invalid application bundle"; exit 1; }',
      `STAGE=$(mktemp -d ${quote(join(dirname(bundle), ".aiclaw-update-XXXXXX"))})`,
      'ditto "$NEW" "$STAGE/new.app"',
      'mv "$BUNDLE" "$STAGE/previous.app"',
      'BACKED_UP=1',
      'echo "Previous application backup: $STAGE/previous.app"',
      'mv "$STAGE/new.app" "$BUNDLE"',
      'INSTALLED=1',
      'xattr -dr com.apple.quarantine "$BUNDLE" 2>/dev/null || true',
      'open "$BUNDLE"',
      'echo "Application replacement completed"',
    ].join("\n");
    const fd = openSync(log, "a", 0o600);
    try {
      const child = spawn("/bin/bash", ["-c", script], { detached: true, stdio: ["ignore", fd, fd] });
      child.unref();
      this.log(`Replacement and recovery log: ${log}`);
    } finally { closeSync(fd); }
  }

  /** Windows / Linux：把包下到「下载」目录并在文件管理器里选中它。 */
  private async downloadOnly(
    onProgress?: Progress,
  ): Promise<{ started: boolean; detail: string }> {
    try {
      const status = await this.check();
      const tag = status.latest ? `v${status.latest}` : "";
      if (!tag) throw new Error(status.error || tr("查不到最新版本"));
      const name = assetName(tag);
      const downloaded = await this.download(name, onProgress);
      const target = join(app.getPath("downloads"), name);
      try { await copyFile(downloaded, target); }
      finally { await rm(dirname(downloaded), { recursive: true, force: true }); }
      shell.showItemInFolder(target);
      return { started: false, detail: tr("已下载到 {path}。退出 AIClaw 后解压覆盖原目录即可。", { path: target }) };
    } catch (error) {
      await shell.openExternal(RELEASES_PAGE);
      return {
        started: false,
        detail: tr("自动下载失败（{error}），已打开发布页。", { error: error instanceof Error ? error.message : String(error) }),
      };
    }
  }
}
