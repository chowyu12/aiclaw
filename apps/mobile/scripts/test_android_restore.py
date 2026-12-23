import unittest
from unittest.mock import patch

import android_restore as restore


DIALOG = b"""<hierarchy>
  <node package="android" resource-id="android:id/alertTitle" text="Pixel Launcher isn't responding"/>
  <node package="android" resource-id="android:id/aerr_close" bounds="[16,307][304,355]"/>
  <node package="android" resource-id="android:id/aerr_wait" enabled="true" clickable="true" bounds="[16,355][304,403]"/>
</hierarchy>"""
CHAT = b'<hierarchy><node package="com.aiclaw.mobile" text="Restore this message"/></hierarchy>'


@patch("android_restore.time.sleep", return_value=None)
@patch("android_restore.adb")
class AndroidRestoreTest(unittest.TestCase):
    def test_launcher_dialog_requires_fresh_chat_snapshot(self, adb, sleep):
        adb.side_effect = [b"", b"", DIALOG, b"", b"", b"", CHAT]
        self.assertTrue(restore.wait_for_message())
        adb.assert_any_call("shell", "input", "tap", "160", "379")
        self.assertEqual(adb.call_count, 7)

    def test_never_dismiss_app_anr_or_accept_unrelated_window(self, adb, sleep):
        for window in (DIALOG.replace(b"Pixel Launcher", b"AIClaw"),
                       CHAT.replace(b"com.aiclaw.mobile", b"android"),
                       b"<hierarchy/>"):
            adb.reset_mock()
            adb.return_value = window
            self.assertFalse(restore.wait_for_message())
            self.assertFalse(any("tap" in call.args for call in adb.call_args_list))

    def test_dialog_alone_is_not_success(self, adb, sleep):
        adb.return_value = DIALOG
        self.assertFalse(restore.wait_for_message())


if __name__ == "__main__":
    unittest.main()
