"""In-process Freefall command sink. The host owns model routing and all OS input."""
import asyncio
import base64
import ctypes
import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parent
if not Path(sys.prefix).resolve().is_relative_to(ROOT):
    raise RuntimeError("Expected bundled Python")
sys.path.insert(0, str(ROOT))

from freefall.act.events import HeldState
from freefall.act.executor import ExecResult
from freefall.brain import Brain, BrainConfig
from freefall.capture.ring import FrameRing
from freefall.clock import SessionClock
from freefall.elements import ElementStore
from freefall.decide.local import LocalDecider
from freefall.providers.base import StreamTiming
from freefall.safety.gate import SafetyGate
from freefall.safety.killswitch import KillSwitch
from freefall.types import DisplayGeometry, Frame

_exchange = ctypes.CFUNCTYPE(ctypes.c_ssize_t, ctypes.c_char_p, ctypes.c_size_t,
                             ctypes.c_void_p, ctypes.c_size_t)(int(sys.argv[1]))


class Closed(BaseException):
    """Host revoked the task. Never retry it in the planner."""


def request(op=None, **fields):
    data = json.dumps(dict(op=op, **fields), ensure_ascii=False).encode() if op else b""
    buf = ctypes.create_string_buffer(8 << 20 if op == "observe" else 65536)
    n = _exchange(data, len(data), buf, len(buf))
    if n < 0:
        raise Closed()
    return json.loads(buf[:n])


class Host:
    name = "aiclaw"
    model = "current"
    supports_images = True
    supports_audio_in = False

    def __init__(self):
        self.held = HeldState()
        self.killswitch = KillSwitch()
        self.clock = SessionClock()
        self.ring = FrameRing(size=2)
        self.elements = ElementStore()
        self.timing = StreamTiming()

    def observe(self):
        data = request("observe")
        w, h = data["width"], data["height"]
        frame = self.ring.push(Frame(base64.b64decode(data["jpeg"], validate=True), w, h,
                             self.clock.now(), display=DisplayGeometry(1, 0, 0, w, h, 1)))

        if data.get("elements"):
            self.elements.receive(dict(table=data["frame_id"], frame_seq=frame.seq,
                                       frame=[w, h], elements=data["elements"],
                                       truncated=len(data["elements"]) >= 80))
        else:
            self.elements.clear()

    async def stream(self, messages, *, images=(), tools=(), max_tokens=800):
        self.timing = StreamTiming()
        # AIClaw supplies the system policy and single-action grammar. The
        # upstream system prompt advertises unsupported batching and tools.
        # Preserve the official task, AX anchor, deltas, history and feedback.
        prompt = "\n".join(f"{m.role}: {m.content}" for m in messages if m.role != "system")
        # Rust submits the approved original JPEG and waits for a complete
        # single line. A truncated stream must never dispatch a partial action.
        answer = request("plan", prompt=prompt)
        self.timing.mark_headers()
        self.timing.mark_token()
        yield answer["line"] + "\n"

    async def execute(self, cmd, frame):
        result = ExecResult(cmd, posted_t=self.clock.now())
        if cmd.verb not in ("done", "say", "wait"):
            if frame is None or frame.seq != self.ring.newest().seq:
                raise Closed()
            request("act", line=cmd.raw)
            result.injected = True
            await asyncio.sleep(0.25)
            self.observe()
        return result

    def release_all(self):
        return []


async def run(task):
    if task.get("probe"):
        import io
        import os
        from PIL import Image
        data = io.BytesIO()
        Image.new("RGB", (436, 388)).save(data, "JPEG")
        request("probe", pid=os.getpid(), jpeg=base64.b64encode(data.getvalue()).decode("ascii"))
    host = Host()
    host.observe()
    decider = LocalDecider()
    brain = Brain(provider=host, elements=host.elements if host.elements.latest else None, decider=decider, ring=host.ring, executor=host,
                  gate=SafetyGate(decider), clock=host.clock, killswitch=host.killswitch,
                  config=BrainConfig(dry_run=False, background=True, early_done_threshold=None,
                                     max_turns=12, max_seconds=600, coordinate_space="pixels"),
                  printer=lambda _: None)
    result = await brain.run(task["goal"])
    # LocalDecider cannot inspect pixels. Distinguish a missing verifier from
    # negative evidence. Unknown upstream messages keep the visual check.
    unseen = result.status == "unverified" and (result.error or "").startswith(
        "model said done, and the offline 'local' checker cannot see the screen to confirm it")
    request("finish", status=result.status, summary=result.summary[:1024], noVisualChecker=unseen)


while True:
    try:
        asyncio.run(run(request()))
    except Closed:
        continue
    except Exception:
        # No prompt, credentials or captured content in logs.
        try:
            request("finish", status="failed", summary="Freefall Brain failed")
        except Closed:
            pass
