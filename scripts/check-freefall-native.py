"""Exercise the installed native ABI on one disposable CI window, never the user's apps."""
import ctypes
import os
from pathlib import Path
import queue
import subprocess
import threading
import sys
import time


def gtk_fixture():
    import gi
    from gi.repository import GLib
    GLib.set_prgname("freefall-fixture")
    gi.require_version("Gtk", "3.0")
    from gi.repository import Gtk
    window = Gtk.Window(title="Freefall Fixture")
    window.set_decorated(False)
    window.set_default_size(440, 200)
    window.move(120, 120)
    button = Gtk.Button(label="Press me")
    button.connect("clicked", lambda _: print("pressed name=", flush=True))
    window.add(button)
    window.show_all()
    print(f"ready pid={os.getpid()}", flush=True)
    Gtk.main()


def verify(library, fixture):
    call = ctypes.CDLL(str(library.resolve())).aiclaw_freefall_v1
    call.argtypes = (ctypes.c_int32, ctypes.c_char_p, ctypes.c_void_p, ctypes.c_int32)
    call.restype = ctypes.c_int32
    buffer = ctypes.create_string_buffer(16 << 20)

    def invoke(op, arg=b""):
        return call(op, arg, buffer, len(buffer))

    with subprocess.Popen(fixture, stdout=subprocess.PIPE, text=True) as child:
        lines = queue.Queue()

        def read_lines():
            for line in child.stdout:
                lines.put(line.strip())

        threading.Thread(target=read_lines, daemon=True).start()
        try:
            if lines.get(timeout=15) != f"ready pid={child.pid}":
                raise RuntimeError("Fixture failed to start")
            time.sleep(1)
            if invoke(0) != 3:
                raise RuntimeError("Native bridge unavailable")
            size = invoke(1, b"freefall-fixture")
            if size <= 24 or buffer[24:26] != b"\xff\xd8" or int.from_bytes(buffer[:8], "little") != child.pid:
                raise RuntimeError(f"Expected a private JPEG bound to the fixture PID, got {size}")
            # The pinned Win32 fixture has a button at (100,110,140,34)
            # with an 8px capture border. The GTK button fills its window.
            result = invoke(2, b"click 178 135")
            if result != 0:
                raise RuntimeError(f"Background click rejected: {result}")
            if lines.get(timeout=10) != "pressed name=":
                raise RuntimeError("Fixture did not receive click")
            if invoke(2, b"click 178 135") >= 0:
                raise RuntimeError("Reused a consumed capture")
            print("Verified private JPEG, native button callback and one-use frame:", library)
        finally:
            invoke(3)
            child.terminate()


if __name__ == "__main__":
    if os.environ.get("GITHUB_ACTIONS") != "true":
        sys.exit("Run only on an isolated CI runner")
    if sys.argv[1] == "--gtk-fixture":
        gtk_fixture()
    elif sys.platform == "win32":
        verify(Path(sys.argv[1]), [sys.argv[2]])
    else:
        verify(Path(sys.argv[1]), [sys.executable, __file__, "--gtk-fixture"])
