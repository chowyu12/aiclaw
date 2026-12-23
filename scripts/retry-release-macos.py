"""Retry only confirmed GitHub-hosted macOS capacity failures on release tags."""
import json
import os
import re
import subprocess
import sys


def api(path, post=False):
    command = ["gh", "api", "repos/" + os.environ["GITHUB_REPOSITORY"] + "/" + path]
    if post:
        subprocess.run(command + ["--method", "POST"], check=True)
    else:
        return json.loads(subprocess.check_output(command))


def unavailable(job):
    if (job["conclusion"] not in ("cancelled", "failure")
            or job["runner_id"] or job["runner_name"] or job["steps"] != []
            or not any(label.startswith("macos-") for label in job["labels"])):
        return False
    check = int(job["check_run_url"].rsplit("/", 1)[1])
    messages = [item["message"] for item in api(f"check-runs/{check}/annotations")]
    return (any("The job was not acquired by Runner of type hosted" in m for m in messages)
            and any("Due to capacity constraints" in m and "macOS" in m for m in messages))


def retry(run_id, attempt):
    path = f"actions/runs/{run_id}"
    run = api(path)
    tag = run["head_branch"]
    if (not 1 <= attempt <= 3 or run["run_attempt"] != attempt
            or run["status"] != "completed" or run["conclusion"] != "failure"
            or run["event"] != "push" or run["path"] != ".github/workflows/release.yml"
            or not re.fullmatch(r"v\d+\.\d+\.\d+", tag or "")
            or api("commits/refs/tags/" + tag)["sha"] != run["head_sha"]):
        print("Not a current, retryable release attempt.")
        return
    result = api(path + "/jobs?filter=latest&per_page=100")
    jobs = result["jobs"]
    if len(jobs) != result["total_count"] or any(j["status"] != "completed" for j in jobs):
        raise RuntimeError("Incomplete job list, refusing to retry")
    failed = [j for j in jobs if j["conclusion"] not in ("success", "skipped")]
    targets = [j for j in failed if unavailable(j)]
    if not targets:
        print("No confirmed macOS capacity failures.")
        return
    # GitHub accepts only one rerun request at a time. Batch only when every
    # unsuccessful job qualifies. Never include a real build or test failure.
    if len(targets) == len(failed) > 1:
        endpoint = path + "/rerun-failed-jobs"
    else:
        targets = targets[:1]
        endpoint = f"actions/jobs/{targets[0]['id']}/rerun"
    print("Retrying macOS scheduling failures:", [j["id"] for j in targets])
    api(endpoint, post=True)


if __name__ == "__main__":
    retry(int(sys.argv[1]), int(sys.argv[2]))
