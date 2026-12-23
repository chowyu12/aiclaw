"""Check the foreground Android UI after the kernel restores the smoke fixture."""

import re
import subprocess
import sys
import time
import xml.etree.ElementTree as ET

WINDOW = "/sdcard/aiclaw-window.xml"


def launcher_wait(root):
    title = root.find(".//node[@package='android'][@resource-id='android:id/alertTitle']")
    if title is None or title.get("text") != "Pixel Launcher isn't responding":
        return None
    button = root.find(".//node[@package='android'][@resource-id='android:id/aerr_wait']"
                       "[@enabled='true'][@clickable='true']")
    if button is None:
        return None
    bounds = re.fullmatch(r"\[(\d+),(\d+)\]\[(\d+),(\d+)\]", button.get("bounds", ""))
    if bounds:
        left, top, right, bottom = map(int, bounds.groups())
        if right > left and bottom > top:
            return (left + right) // 2, (top + bottom) // 2
    return None


def adb(*args):
    return subprocess.check_output(["adb", *args], timeout=12)


def wait_for_message():
    # On busy runners Android can put a launcher ANR over a healthy WebView.
    # Never dismiss an app ANR or count a dialog as a successful restoration.
    for _ in range(11):
        try:
            # A failed dump can exit zero. Do not reuse the prior XML or tap stale bounds.
            adb("shell", "rm", "-f", WINDOW)
            adb("shell", "uiautomator", "dump", WINDOW)
            root = ET.fromstring(adb("exec-out", "cat", WINDOW))
            wait = launcher_wait(root)
            if wait:
                print("Pixel Launcher ANR obscured the app. Selecting Wait.", flush=True)
                adb("shell", "input", "tap", *map(str, wait))
            elif any("Restore this message" in node.get(attr, "")
                     for node in root.iter("node") if node.get("package") == "com.aiclaw.mobile"
                     for attr in ("text", "content-desc")):
                return True
        except (subprocess.SubprocessError, ET.ParseError) as error:
            print(f"Android UI snapshot unavailable: {error}", file=sys.stderr)
        time.sleep(1)
    return False


if __name__ == "__main__":
    sys.exit(0 if wait_for_message() else 1)
