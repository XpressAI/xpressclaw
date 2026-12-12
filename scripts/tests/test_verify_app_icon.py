#!/usr/bin/env python3
"""Unit and macOS codesign tests for scripts/verify-app-icon.py."""
import importlib.util
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / 'scripts/verify-app-icon.py'
ENTITLEMENTS = ROOT / 'crates/xpressclaw-tauri/Entitlements.plist'

SPEC = importlib.util.spec_from_file_location('verify_app_icon', SCRIPT)
assert SPEC is not None and SPEC.loader is not None
verify_app_icon = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(verify_app_icon)


class VerifyAppIconEntitlementsTest(unittest.TestCase):
    def test_parses_checked_in_entitlements_plist(self):
        parsed = verify_app_icon.parse_entitlements_plist(ENTITLEMENTS.read_bytes())
        self.assertIs(parsed.get('com.apple.security.device.audio-input'), True)

    def test_handles_empty_entitlements_output(self):
        self.assertEqual(verify_app_icon.parse_entitlements_plist(b''), {})
        self.assertEqual(verify_app_icon.parse_entitlements_plist(b'  \n\t '), {})

    def test_handles_legacy_blob_header_before_xml(self):
        xml = ENTITLEMENTS.read_bytes()
        header = b'\xfa\xde\x71\x71' + len(xml).to_bytes(4, 'big')
        parsed = verify_app_icon.parse_entitlements_plist(header + xml)
        self.assertIs(parsed.get('com.apple.security.device.audio-input'), True)

    @unittest.skipUnless(sys.platform == 'darwin', 'codesign is only available on macOS')
    def test_reads_audio_input_entitlement_from_signed_macos_binary(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            signed_bin = Path(tmpdir) / 'signed-with-entitlements'
            shutil.copyfile('/usr/bin/true', signed_bin)
            signed_bin.chmod(0o755)
            subprocess.run(
                [
                    'codesign',
                    '--force',
                    '--sign',
                    '-',
                    '--entitlements',
                    str(ENTITLEMENTS),
                    str(signed_bin),
                ],
                check=True,
                capture_output=True,
            )
            entitlements = verify_app_icon.read_signed_entitlements(signed_bin)
            self.assertIs(entitlements.get('com.apple.security.device.audio-input'), True)

            plain_bin = Path(tmpdir) / 'signed-without-entitlements'
            shutil.copyfile('/usr/bin/true', plain_bin)
            plain_bin.chmod(0o755)
            subprocess.run(
                ['codesign', '--force', '--sign', '-', str(plain_bin)],
                check=True,
                capture_output=True,
            )
            self.assertEqual(verify_app_icon.read_signed_entitlements(plain_bin), {})


if __name__ == '__main__':
    unittest.main()
