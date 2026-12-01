import { strict as assert } from "node:assert";
import { execFileSync } from "node:child_process";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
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
    writeFileSync(join(repo, ".gitattributes"), "*.txt filter=fixture\n");
    writeFileSync(target, "base\n");
    writeFileSync(join(repo, "outside.txt"), "outside\n");
    writeFileSync(join(nested, "delete.txt"), "will delete\n");
    git("add", ".");
    git("commit", "-qm", "fixture");
    writeFileSync(target, "staged\n");
    git("add", "--", `nested/${odd}`);
    writeFileSync(target, "unstaged\n");
    rmSync(join(nested, "delete.txt"));
    writeFileSync(join(nested, "new.txt"), "untracked\n");
    writeFileSync(join(repo, "outside.txt"), "secret sibling\n");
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
    });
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
