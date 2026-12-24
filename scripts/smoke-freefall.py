"""Exercise the installed Freefall 0.3.1 control server with a synthetic frame only."""
import asyncio
import io
import sys
from importlib.metadata import version
from pathlib import Path

from PIL import Image
from freefall.config import Config
from freefall.server import Hub, Session
from freefall.types import Frame


async def main():
    if version("freefall") != "0.3.1":
        raise RuntimeError("Install Freefall v0.3.1 in an isolated Python environment")
    config = Config(provider="fake", decider="fake")
    hub = Hub(config)
    session = Session(config)
    # A nonempty capture slot prevents Session.call from starting desktop capture.
    session.capture = True
    if session.mode != "dry-run":
        raise RuntimeError("Dry-run required")
    buf = io.BytesIO()
    Image.new("RGB", (32, 32)).save(buf, "JPEG")
    session.ring.push(Frame(buf.getvalue(), 32, 32, session.clock.now()))
    hub.sessions.add(session)
    server = await asyncio.start_unix_server(hub.control, Path(sys.argv[1]) / "control-8765.sock")
    async with server:
        print("ready", flush=True)
        await asyncio.to_thread(sys.stdin.readline)


if __name__ == "__main__":
    asyncio.run(main())
