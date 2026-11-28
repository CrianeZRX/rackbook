import hashlib
import importlib.util
import io
import os
from pathlib import Path
import stat
import tempfile
import unittest
from unittest.mock import patch
import zipfile


spec = importlib.util.spec_from_file_location(
    "vpn_session", Path(__file__).resolve().parents[1] / "src-tauri/src/vpn_session.py"
)
session = importlib.util.module_from_spec(spec)
spec.loader.exec_module(session)


class VpnSessionTests(unittest.TestCase):
    def test_only_verified_expected_executable_is_installed(self):
        archive = io.BytesIO()
        with zipfile.ZipFile(archive, "w") as package:
            package.writestr("tun2proxy-bin", b"fixture")
            package.writestr("../../unexpected", b"must be ignored")
        data = archive.getvalue()
        sha = hashlib.sha256(data).hexdigest()
        with tempfile.TemporaryDirectory() as temp:
            home = Path(temp)
            with patch.object(session, "BASE", home), patch.object(session.platform, "machine", return_value="x86_64"):
                with patch.object(session, "download", return_value=data):
                    with self.assertRaisesRegex(session.SessionError, "SHA-256"):
                        session.helper()
                    self.assertEqual(list(home.iterdir()), [])
                    with patch.dict(session.ARCHIVES, {"x86_64": ("fixture", sha)}):
                        executable = session.helper()
                        self.assertEqual(executable.read_bytes(), b"fixture")
                        self.assertEqual(stat.S_IMODE(executable.stat().st_mode), 0o700)
                        self.assertEqual(list(home.iterdir()), [executable])

    def test_ordinary_proxy_listener_port_can_be_mirrored_without_exposing_its_token(self):
        with tempfile.TemporaryDirectory() as temp:
            profile = Path(temp) / "profile"
            with patch.object(session, "PROFILE", profile):
                profile.write_text("7897 7\nhttp://rackbook:secret@127.0.0.1:45101\n")
                self.assertEqual(session.tool_port(), 45101)
                profile.write_text("7897 0\n\n")
                self.assertIsNone(session.tool_port())
                profile.write_text("7897 7\nhttp://outside.test:45321\n")
                self.assertIsNone(session.tool_port())

    def test_auto_join_keeps_login_file_precedence_and_preserves_user_content(self):
        with tempfile.TemporaryDirectory() as temp:
            home = Path(temp)
            login = home / ".bash_login"
            profile = home / ".profile"
            shell_config = b"#!/bin/bash\n# custom profile\nPATH=/opt/bin:$PATH\n"
            login.write_bytes(shell_config)
            login.chmod(0o640)
            profile.write_bytes(b"# lower priority\n")
            base = home / ".config/rackbook/vpn-session"
            with patch.object(session.Path, "home", return_value=home), patch.object(session, "BASE", base):
                session.auto_join(True)
                session.auto_join(True)
                self.assertEqual(login.read_bytes(), b"#!/bin/bash\n" + session.AUTO_HOOK + shell_config.split(b"\n", 1)[1])
                self.assertEqual(stat.S_IMODE(login.stat().st_mode), 0o640)
                self.assertEqual(profile.read_bytes(), b"# lower priority\n")
                self.assertTrue((base / "auto-join").is_file())
                session.auto_join(False)
                self.assertFalse((base / "auto-join").exists())
                self.assertEqual(login.read_bytes(), shell_config)
                self.assertEqual((home / ".bashrc").read_bytes(), b"")
                self.assertEqual((home / ".zshrc").read_bytes(), b"")

    def test_auto_join_never_falls_back_to_direct_without_a_choice(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            (base / "auto-join").touch()
            with patch.object(session, "BASE", base), patch.object(session, "ready", return_value=42), \
                    patch.object(session, "socket_ready", return_value=False), patch.object(session.sys, "stderr", io.StringIO()), \
                    patch.object(session.os, "execvp", side_effect=SystemExit), patch.dict(os.environ) as environ, \
                    patch.object(session.sys, "stdin", io.StringIO("\n")):
                session.shell("bash", "interactive", auto=True)
                session.os.execvp.assert_not_called()
                with patch.object(session.sys, "stdin", io.StringIO("direct\n")), self.assertRaises(SystemExit):
                    session.shell("bash", "interactive", auto=True)
                session.os.execvp.assert_called_once_with("bash", ["bash", "-i"])
                self.assertEqual(environ["RACKBOOK_VPN_BYPASS"], "1")


if __name__ == "__main__":
    unittest.main()
