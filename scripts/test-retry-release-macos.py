import runpy
import unittest
from pathlib import Path
from unittest.mock import patch

retry = runpy.run_path(str(Path(__file__).with_name("retry-release-macos.py")))["retry"]


def job(number, label="macos-15", **attrs):
    return dict({"id": number, "check_run_url": f"https://api.github.com/check-runs/{number}",
                 "labels": [label], "runner_id": 0, "runner_name": "", "steps": [],
                 "status": "completed", "conclusion": "cancelled"}, **attrs)


class RetryTests(unittest.TestCase):
    def setUp(self):
        self.run = dict(head_branch="v3.18.7", head_sha="abc", status="completed",
                        conclusion="failure", run_attempt=1, event="push",
                        path=".github/workflows/release.yml")
        self.messages = [
            "The job was not acquired by Runner of type hosted even after multiple attempts",
            "Due to capacity constraints, jobs targeting macOS arm64 runners may experience longer queue times.",
        ]
        self.jobs = [job(1), job(2, "macos-latest"), job(3, conclusion="success"),
                     job(4, conclusion="skipped")]
        self.posts = []

    def api(self, path, post=False):
        if post:
            self.posts.append(path)
        elif path == "actions/runs/42":
            return self.run
        elif path == "commits/refs/tags/v3.18.7":
            return {"sha": "abc"}
        elif path.startswith("check-runs/"):
            return [{"message": m} for m in self.messages]
        elif path.startswith("actions/runs/42/jobs?"):
            return {"jobs": self.jobs, "total_count": len(self.jobs)}
        else:
            self.fail(path)

    def check(self, expected=None, attempt=1):
        self.posts.clear()
        with patch.dict(retry.__globals__, api=self.api):
            retry(42, attempt)
        self.assertEqual(self.posts, [expected] if expected else [])

    def test_two_capacity_failures(self):
        self.check("actions/runs/42/rerun-failed-jobs")

    def test_mixed_failures_target_only_unassigned_mac(self):
        self.jobs[1] = job(2, conclusion="failure", runner_id=10, steps=[{"name": "test"}])
        self.check("actions/jobs/1/rerun")

    def test_not_capacity(self):
        for attrs in (dict(steps=[{}]), dict(runner_id=3), dict(runner_name="assigned"),
                      dict(conclusion="timed_out"), dict(label="ubuntu-latest")):
            self.jobs = [job(1, **attrs)]
            self.check()

    def test_cancellation_without_both_diagnostics(self):
        for msg in self.messages:
            self.messages = [msg]
            self.check()

    def test_stale_and_cancelled_runs(self):
        for attrs in (dict(head_sha="old"), dict(head_branch="master"), dict(event="pull_request"),
                      dict(run_attempt=2), dict(conclusion="cancelled"), dict(status="queued")):
            with patch.dict(self.run, attrs):
                self.check()

    def test_retry_budget(self):
        self.run["run_attempt"] = 4
        self.check(attempt=4)


if __name__ == "__main__":
    unittest.main()
