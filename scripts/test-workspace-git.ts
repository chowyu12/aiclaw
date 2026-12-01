import { strict as assert } from "node:assert";
import { execFileSync } from "node:child_process";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, symlinkSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { workspaceGit } from "../apps/desktop/src/main/workspace-git.ts";

test("Workspace review scopes Git status and patches without changing the index or running filters", async () => {
  const root = mkdtempSync(join(tmpdir(), "aiclaw-workspace-git-"));
  const repo = join(root, "repo");
  const nested = join(repo, "nested");
  const odd = process.platform === "win32" ? "words with spaces [test].txt" : "words with spaces\nand a newline.txt";
  const target = join(nested, odd);
  const git = (...args: string[]) => execFileSync("git", args, { cwd: repo, stdio: ["ignore", "pipe", "pipe"] });
  try {
    mkdirSync(nested, { recursive: true });
    git("init", "-q");
    git("config", "user.name", "AIClaw Test");
    git("config", "user.email", "test@example.invalid");
    git("config", "core.hooksPath", join(root, "empty-hooks"));
    git("config", "core.autocrlf", "false");
    writeFileSync(join(repo, ".gitattributes"), "filtered.dat filter=fixture\n");
    writeFileSync(target, "base\n");
    writeFileSync(join(repo, "outside.txt"), "outside\n");
    writeFileSync(join(nested, "delete.txt"), "will delete\n");
    const filtered = join(nested, "filtered.dat");
    git("config", "filter.fixture.clean", "printf 'canonical fixture\\n'");
    writeFileSync(filtered, "expanded working content A\n");
    git("add", ".");
    git("commit", "-qm", "fixture");
    writeFileSync(target, "staged\n");
    git("add", "--", `nested/${odd}`);
    writeFileSync(target, "unstaged\n");
    rmSync(join(nested, "delete.txt"));
    writeFileSync(join(nested, "new.txt"), "untracked\n");
    writeFileSync(join(repo, "outside.txt"), "secret sibling\n");
    writeFileSync(filtered, "expanded working content B\n");
    const modified = new Date(Date.now() + 2000);
    utimesSync(filtered, modified, modified);
    assert.equal(git("--no-optional-locks", "status", "--porcelain", "--", "nested/filtered.dat").toString(), "");
    assert.equal(git("--no-optional-locks", "diff", "--", "nested/filtered.dat").toString(), "");
    const marker = join(repo, "filter-ran");
    git("config", "filter.fixture.clean", "touch filter-ran; cat");
    git("config", "filter.fixture.required", "true");
    const index = readFileSync(join(repo, ".git", "index"));
    const status = await workspaceGit(nested, { kind: "status" }, []);
    assert.equal(status.kind, "status");
    assert.deepEqual(Object.fromEntries(status.entries.map(file => [file.path, file.index + file.worktree])), {
      [`nested/${odd}`]: "MM",
      "nested/delete.txt": " D",
      "nested/new.txt": "??",
      "nested/filtered.dat": " M",
    });
    assert.deepEqual(status.entries.filter(file => file.worktreeUnverified).map(file => file.path), ["nested/filtered.dat"]);
    assert.deepEqual(await workspaceGit(nested, { kind: "diff", group: "unstaged", path: "nested/filtered.dat" }, []), { kind: "unverifiable" });
    assert.deepEqual((await workspaceGit(root, { kind: "status" }, [])).kind, "no-repo");
    assert.deepEqual((await workspaceGit("", { kind: "status" }, [])).kind, "no-repo");
    for (const [group, lines] of [["staged", /-base\n\+staged/], ["unstaged", /-staged\n\+unstaged/]] as const) {
      const result = await workspaceGit(nested, { kind: "diff", group, path: `nested/${odd}` }, []);
      assert.equal(result.kind, "diff");
      assert.match(result.patch, lines);
    }
    const removed = await workspaceGit(nested, { kind: "diff", group: "unstaged", path: "nested/delete.txt" }, []);
    assert.equal(removed.kind, "diff");
    assert.match(removed.patch, /-will delete/);
    for (const path of ["outside.txt", "nested/../outside.txt", target, ".git/config"]) {
      await assert.rejects(workspaceGit(nested, { kind: "diff", group: "unstaged", path }, []));
    }
    if (process.platform !== "win32") {
      symlinkSync(repo, join(nested, "link"), "dir");
      await assert.rejects(workspaceGit(nested, { kind: "diff", group: "unstaged", path: "nested/link/outside.txt" }, []));
    }
    assert.deepEqual(readFileSync(join(repo, ".git", "index")), index);
    assert.equal(readFileSync(target, "utf8"), "unstaged\n");
    assert.throws(() => readFileSync(marker), { code: "ENOENT" });
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("Git review truncates large diffs without corrupting Unicode and shows conflict previews", async () => {
  const root = mkdtempSync(join(tmpdir(), "aiclaw-git-conflicts-"));
  const git = (...args: string[]) => execFileSync("git", args, { cwd: root, stdio: ["ignore", "pipe", "pipe"] });
  try {
    git("init", "-qb", "main");
    git("config", "user.name", "AIClaw Test");
    git("config", "user.email", "test@example.invalid");
    git("config", "core.hooksPath", join(root, "empty-hooks"));
    git("config", "core.autocrlf", "false");
    git("config", "commit.gpgsign", "false");
    const conflictPath = join(root, "conflict.txt");
    writeFileSync(conflictPath, "original\n");
    writeFileSync(join(root, "large.txt"), "base\n");
    git("add", ".");
    git("commit", "-qm", "fixture");
    git("checkout", "-qb", "other");
    writeFileSync(conflictPath, "their change\n");
    git("commit", "-qam", "theirs");
    git("checkout", "-q", "main");
    writeFileSync(conflictPath, "our change\n");
    git("commit", "-qam", "ours");
    assert.throws(() => git("merge", "other"));
    writeFileSync(join(root, "large.txt"), "界".repeat(820_000) + "\n");
    const index = readFileSync(join(root, ".git", "index"));
    const state = await workspaceGit(root, { kind: "status" }, []);
    assert.equal(state.kind, "status");
    assert.deepEqual(state.entries.filter(file => file.conflict).map(({ path, index, worktree }) => ({ path, index, worktree })), [
      { path: "conflict.txt", index: "U", worktree: "U" },
    ]);
    const conflict = await workspaceGit(root, { kind: "diff", group: "conflict", path: "conflict.txt" }, []);
    assert.equal(conflict.kind, "diff");
    assert.match(conflict.patch, /diff --cc conflict.txt/);
    assert.match(conflict.patch, /our change/);
    assert.match(conflict.patch, /their change/);
    const large = await workspaceGit(root, { kind: "diff", group: "unstaged", path: "large.txt" }, []);
    assert.equal(large.kind, "diff");
    assert.equal(large.truncated, true);
    assert.ok(Buffer.byteLength(large.patch) <= 60_000);
    assert.match(large.patch, /-base\n\+界/);
    assert.doesNotMatch(large.patch, /\ufffd/);
    assert.deepEqual(readFileSync(join(root, ".git", "index")), index);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});
