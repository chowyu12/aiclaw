import { execFile } from "node:child_process";
import { realpath } from "node:fs/promises";
import { homedir } from "node:os";
import { isAbsolute, relative, resolve, sep } from "node:path";
import { promisify } from "node:util";
import { classifyOpen, protectedLocations } from "./open-file-rules.js";
import { tr } from "../shared/i18n.js";
import type { WorkspaceGitInput, WorkspaceGitView } from "../shared/types.js";

const run = promisify(execFile);
const MAX_ROWS = 300;

function inside(root: string, path: string): boolean {
  const part = relative(root, path);
  return part !== ".." && !part.startsWith(`..${sep}`) && !isAbsolute(part);
}

const safeOptions = [
  "--no-pager", "--no-optional-locks", "--literal-pathspecs",
  "-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false",
];

async function git(cwd: string, args: string[], overrides: string[] = []): Promise<string> {
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !/^GIT_/i.test(key)));
  const { stdout } = await run("git", [...safeOptions, ...overrides, ...args], {
    cwd, env: { ...env, LC_ALL: "C", GIT_TERMINAL_PROMPT: "0" },
    windowsHide: true, timeout: 8000, maxBuffer: 2 * 1024 * 1024, encoding: "utf8",
  });
  return stdout;
}

async function filterOverrides(root: string): Promise<string[]> {
  let names: string;
  try {
    names = await git(root, ["config", "--null", "--name-only", "--get-regexp", "^filter\\..*\\.(clean|process|required)$"]);
  } catch (error) {
    if ((error as { code?: unknown }).code === 1) return [];
    throw error;
  }
  // Git can invoke a clean/process filter while comparing a worktree file.
  const drivers = new Set(names.split("\0").filter(Boolean).map(key => key.slice(0, key.lastIndexOf("."))));
  if ([...drivers].some(driver => !/^filter\.[^=\r\n]+$/.test(driver))) {
    throw new Error(tr("Git 工作区不可读取。"));
  }
  return [...drivers].flatMap(driver => ["-c", `${driver}.process=`, "-c", `${driver}.clean=`, "-c", `${driver}.required=false`]);
}

export async function workspaceGit(base: string, input: WorkspaceGitInput, protectedPaths: string[]): Promise<WorkspaceGitView> {
  if (!base.trim()) return { kind: "no-repo" };
  const workspace = await realpath(resolve(base));
  const protectedRoots = (await Promise.all(protectedLocations(homedir(), protectedPaths).map(async path => {
    return [resolve(path), await realpath(path).catch(() => resolve(path))];
  }))).flat();
  const allowed = (path: string) =>
    classifyOpen(path, { home: homedir(), protectedPaths: protectedRoots, executable: false }).action !== "refuse";
  if (!allowed(resolve(base)) || !allowed(workspace)) throw new Error(tr("Git 工作区不可读取。"));

  let root: string;
  try {
    root = await realpath((await git(workspace, ["rev-parse", "--show-toplevel"])).replace(/\r?\n$/, ""));
  } catch (error) {
    if (String((error as { stderr?: unknown }).stderr).includes("not a git repository")) return { kind: "no-repo" };
    throw error;
  }
  if (!inside(root, workspace) || !allowed(root)) throw new Error(tr("Git 工作区不可读取。"));
  const overrides = await filterOverrides(root);
  if (input.kind === "diff") {
    const { path, group } = input;
    if (typeof path !== "string" || !path || path.includes("\0") || isAbsolute(path) ||
        path.split("/").some(part => !part || part === "." || part === ".." || part.toLowerCase() === ".git") ||
        (group !== "staged" && group !== "unstaged")) {
      throw new Error(tr("Git 文件路径无效。"));
    }
    const candidate = resolve(root, path);
    if (!inside(workspace, candidate) || !allowed(candidate)) throw new Error(tr("Git 文件路径无效。"));
    // Git compares symlinks as link text. Resolve ancestor directories to reject escapes, including deleted files.
    let parent = resolve(candidate, "..");
    while (inside(workspace, parent)) {
      try {
        const canonical = await realpath(parent);
        if (!inside(workspace, canonical) || !allowed(canonical)) throw new Error(tr("Git 文件路径无效。"));
        break;
      } catch (error) {
        if ((error as { code?: unknown }).code !== "ENOENT") throw error;
        if (parent === workspace) throw error;
        parent = resolve(parent, "..");
      }
    }
    const patch = await git(root, [
      "diff", ...(group === "staged" ? ["--cached"] : []), "--no-color", "--no-ext-diff", "--no-textconv",
      "--ignore-submodules=dirty", "--", path,
    ], overrides);
    return { kind: "diff", patch: patch.slice(0, 60_000), truncated: patch.length > 60_000 };
  }
  if (input.kind !== "status") throw new Error(tr("Git 工作区不可读取。"));
  const raw = await git(workspace, [
    "status", "--porcelain=v1", "-z", "--untracked-files=all", "--no-renames", "--ignore-submodules=dirty", "--", ".",
  ], overrides);
  const entries = raw.split("\0").filter(row => row.length > 3).map(row => ({
    index: row.charAt(0), worktree: row.charAt(1), path: row.slice(3),
  })).filter(({ path }) => !path.includes("\uFFFD") && inside(workspace, resolve(root, path)) && allowed(resolve(root, path)));
  return { kind: "status", entries: entries.slice(0, MAX_ROWS), truncated: entries.length > MAX_ROWS };
}
