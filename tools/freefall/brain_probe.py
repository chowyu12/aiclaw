"""Offline contract test for the pinned Brain. Only the model outputs are scripted."""
import asyncio
import base64
import json
import os
from pathlib import Path
import socket
import sys

resources = Path(__file__).resolve().parent
sys.path.insert(0, str(resources))
if not Path(sys.prefix).resolve().is_relative_to(resources):
    raise RuntimeError("expected the bundled interpreter")

from freefall.act.events import HeldState
from freefall.act.executor import ExecResult
from freefall.brain import Brain, BrainConfig
from freefall.capture.ring import FrameRing
from freefall.clock import SessionClock
from freefall.decide.local import LocalDecider
from freefall.providers.fake import FakeProvider
from freefall.safety.gate import SafetyGate
from freefall.safety.killswitch import KillSwitch
from freefall.types import DisplayGeometry, Frame


class FixtureSink:
    def __init__(self, channel):
        self.channel = channel
        self.held = HeldState()
        self.killswitch = KillSwitch()
        self.clock = SessionClock()
        self.ring = FrameRing()
        self.rejected = False
        self.dispatched = 0
        self.refresh()

    def refresh(self):
        data = json.loads(self.channel.readline())
        w, h = data["width"], data["height"]
        self.frame_id = data["frame_id"]
        self.ring.push(Frame(base64.b64decode(data["jpeg"], validate=True), w, h,
                             self.clock.now(), display=DisplayGeometry(1, 0, 0, w, h, 1)))

        return data.get("rejected", False)

    async def execute(self, cmd, frame):
        result = ExecResult(cmd, posted_t=self.clock.now())
        if cmd.verb in ("done", "wait"):
            return result
        if frame is None or frame.seq != self.ring.newest().seq:
            raise RuntimeError("stale planner frame")
        request = {"frame_id": self.frame_id, "line": cmd.raw}
        self.channel.write((json.dumps(request) + "\n").encode())
        self.channel.flush()
        self.rejected = self.refresh()
        if self.rejected:
            result.error = "stale_target"
        else:
            self.dispatched += 1
            result.injected = True
        return result

    def release_all(self):
        return []


async def main():
    if os.getpid() != int(sys.argv[2]):
        raise RuntimeError("Brain must share the AIClaw host process")
    print(f"Embedded Brain pid={os.getpid()}", flush=True)
    with socket.socket(fileno=os.dup(int(sys.argv[1]))) as sock, sock.makefile("rwb") as channel:
        sink = FixtureSink(channel)
        class FixturePlanner(FakeProvider):
            async def stream(self, *args, **kwargs):
                # Only advance after an actual dispatch. A rejected frame must
                # make a round trip through Brain with fresh image input.
                self.scripts = [steps[sink.dispatched]]
                async for token in super().stream(*args, **kwargs):
                    yield token

        steps = [
            'click 184 105\n', 'type "AIClaw-Embedded"\n',
            'click 378 105\n', 'done "Search completed"\n',
        ]
        provider = FixturePlanner()
        decider = LocalDecider()
        # Base Brain stops on any rejected input. Only start a new run when
        # the host explicitly rejected a stale frame before native dispatch.
        for _ in range(4):
            sink.killswitch = KillSwitch()
            sink.rejected = False
            brain = Brain(
                provider=provider, decider=decider, ring=sink.ring, executor=sink,
                gate=SafetyGate(decider, platform="macos"), clock=sink.clock,
                killswitch=sink.killswitch,
                config=BrainConfig(dry_run=False, background=True, platform="macos",
                                   early_done_threshold=None, max_turns=7, max_seconds=20),
                printer=lambda line: print(line, flush=True),
            )
            result = await brain.run("Search FixtureApp for AIClaw-Embedded")
            if not (result.status == "stopped" and sink.rejected and result.summary.endswith("failed: stale_target")):
                break
            print("Replanning from fresh frame after pre-dispatch rejection", flush=True)
        # LocalDecider cannot check pixels. The fixture runner independently
        # verifies the actual search callback, including duplicate submissions.
        print("Brain status:", result.status, result.summary, "frames:", sink.ring.newest().seq)
        if result.status != "unverified" or sink.dispatched != 3 or not all(
            call["images"] for call in provider.calls
        ):
            raise RuntimeError("incomplete planner run")


asyncio.run(main())
