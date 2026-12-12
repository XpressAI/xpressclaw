#!/usr/bin/env python3
"""Verify XpressClaw's compiled icon catalog or a macOS app bundle."""
import argparse
import hashlib
import json
from pathlib import Path
import plistlib
import subprocess

ROOT = Path(__file__).resolve().parents[1]
COMPILED = ROOT / 'crates/xpressclaw-tauri/icons/macos/compiled'

# Every appearance the adaptive icon needs a stack for. Clear and Tinted are both
# derived from the tintable stack, so three keys cover all six system appearances.
REQUIRED_APPEARANCES = {'NSAppearanceNameAqua', 'NSAppearanceNameDarkAqua', 'ISAppearanceTintable'}


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def catalog_appearances(car):
    """Appearances that the compiled catalog actually carries an icon stack for."""
    dump = subprocess.run(['/usr/bin/assetutil', '--info', str(car)],
                          capture_output=True, text=True, check=True).stdout
    return {entry['Appearance'] for entry in json.loads(dump)
            if entry.get('AssetType') == 'IconImageStack' and 'Appearance' in entry}


def verify_catalog(car):
    appearances = catalog_appearances(car)
    missing = REQUIRED_APPEARANCES - appearances
    if missing:
        raise RuntimeError(f'Asset catalog inspection did not report appearance variants: {sorted(missing)}. '
                           'Use macOS 26 or later to inspect adaptive icon stacks.')
    return appearances


def parse_entitlements_plist(raw):
    """Parse XML plist bytes emitted by `codesign -d --entitlements - --xml`."""
    data = raw.strip()
    if not data:
        return {}
    if data.startswith(b'\xfa\xde\x71\x71'):
        xml_start = data.find(b'<?xml')
        if xml_start != -1:
            data = data[xml_start:]
    return plistlib.loads(data)


def read_signed_entitlements(executable):
    signed = subprocess.run(
        ['codesign', '-d', '--entitlements', '-', '--xml', str(executable)],
        capture_output=True,
        check=True,
    ).stdout
    return parse_entitlements_plist(signed)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    target = parser.add_mutually_exclusive_group(required=True)
    target.add_argument('--app', type=Path)
    target.add_argument('--catalog-only', action='store_true',
                        help='Verify the committed catalog with Apple tools, without building an app')
    parser.add_argument('--skip-signature', action='store_true')
    args = parser.parse_args()
    subprocess.run(['python3', str(ROOT / 'scripts/build-app-icon.py'), '--check'], check=True)
    if args.catalog_only:
        appearances = verify_catalog(COMPILED / 'Assets.car')
        print(f"CATALOG    OK   appearance stacks present: {', '.join(sorted(appearances))}")
        return
    contents = args.app.resolve() / 'Contents'
    info = plistlib.loads((contents / 'Info.plist').read_bytes())
    if not info.get('NSMicrophoneUsageDescription', '').strip():
        raise RuntimeError('The app bundle is missing its microphone usage description')
    if info.get('CFBundleIconName') != 'XpressClaw':
        raise RuntimeError(f"Unexpected CFBundleIconName: {info.get('CFBundleIconName')!r}")
    if info.get('CFBundleIconFile') not in {'XpressClaw', 'XpressClaw.icns'}:
        raise RuntimeError(f"Unexpected CFBundleIconFile: {info.get('CFBundleIconFile')!r}")
    for name in ['Assets.car', 'XpressClaw.icns']:
        bundled = contents / 'Resources' / name
        if digest(bundled) != digest(COMPILED / name):
            raise RuntimeError(f'Bundled {name} does not match the committed compiled asset')
    appearances = verify_catalog(contents / 'Resources' / 'Assets.car')
    executable = contents / 'MacOS' / info['CFBundleExecutable']
    if not executable.is_file():
        raise RuntimeError(f'Missing bundle executable: {executable}')
    architectures = subprocess.run(['lipo', '-archs', str(executable)],
                                   capture_output=True, text=True, check=True).stdout.split()
    signature = 'skipped'
    if not args.skip_signature:
        subprocess.run(['codesign', '--verify', '--deep', '--strict', str(args.app.resolve())], check=True)
        entitlements = read_signed_entitlements(executable)
        if entitlements.get('com.apple.security.device.audio-input') is not True:
            raise RuntimeError('The signed desktop executable is missing the audio-input entitlement')
        signature = 'valid'
    print(f"RESOURCES  OK   source hashes, CFBundleIconName, CFBundleIconFile, "
          f"Assets.car, XpressClaw.icns, executable ({' '.join(architectures)}), signature {signature}")
    print(f"CATALOG    OK   appearance stacks present: {', '.join(sorted(appearances))}")
    print("APPEARANCE NOT CHECKED   Finder, Dock, and app-switcher appearance switching "
          "is a manual observation. This check does not make it.")

if __name__ == '__main__':
    main()
