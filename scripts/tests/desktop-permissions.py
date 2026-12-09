#!/usr/bin/env python3
"""Exercise the installed Linux WebView, native consent dialog and real recording pipeline.

Run under a private D-Bus session and Xvfb. Supply the desktop executable and
CLI/sidecar. All instance state, clipboard and sound devices are disposable.
"""
import argparse
import base64
from array import array
from contextlib import ExitStack
from email import policy
from email.parser import BytesParser
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request

import pyatspi
from gi.repository import GLib


def run(*args, **kwargs):
    return subprocess.run(args, check=True, capture_output=True, **kwargs).stdout


def walk(node):
    yield node
    for child in node:
        if child:
            yield from walk(child)


def wait_for(predicate, description, timeout=25):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            result = predicate()
        except GLib.Error:
            # GTK can destroy an accessibility object while a dialog closes.
            result = None
        if result:
            return result
        time.sleep(.15)
    names = [f'{n.getRoleName()} {n.name}' for n in walk(pyatspi.Registry.getDesktop(0)) if n.name]
    raise RuntimeError(f'Timed out waiting for {description}. Visible controls: {names[:100]}')


def bounds(name, frame=None):
    desktop = pyatspi.Registry.getDesktop(0)
    scope = next((item for app in desktop for item in app if item.name == frame), None) if frame else desktop
    if scope is None:
        return None
    names = name if isinstance(name, tuple) else (name,)
    for node in walk(scope):
        if node.name in names and node.getState().contains(pyatspi.STATE_SHOWING):
            rect = node.queryComponent().getExtents(pyatspi.DESKTOP_COORDS)
            if rect.width > 0 and rect.height > 0 and rect.x >= 0 and rect.y >= 0:
                return rect
    return None


def click(name, button=1, frame=None):
    rect = wait_for(lambda: bounds(name, frame), name)
    run('xdotool', 'mousemove', str(rect.x + rect.width // 2), str(rect.y + rect.height // 2),
        'click', str(button))


def start(stack, *args, env, log):
    proc = subprocess.Popen(args, env=env, stdout=log, stderr=log, start_new_session=True)

    def stop():
        try:
            os.killpg(proc.pid, signal.SIGTERM)
            proc.wait(timeout=8)
        except ProcessLookupError:
            pass
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait()
    stack.callback(stop)
    return proc


def provider(audio, speech):
    class Transcriber(BaseHTTPRequestHandler):
        def do_POST(self):
            if self.path == '/v1/audio/speech':
                payload = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                assert 'desktop playback' in payload['input']
                reply = speech.read_bytes()
                self.send_response(200)
                self.send_header('Content-Type', 'audio/mpeg')
                self.send_header('Content-Length', str(len(reply)))
                self.end_headers()
                self.wfile.write(reply)
                return
            if self.path != '/v1/audio/transcriptions':
                self.send_error(404)
                return
            body = self.rfile.read(int(self.headers['Content-Length']))
            parts = BytesParser(policy=policy.default).parsebytes(
                f'Content-Type: {self.headers["Content-Type"]}\r\n\r\n'.encode() + body)
            file = next(p for p in parts.iter_parts() if p.get_param('name', header='content-disposition') == 'file')
            audio.write_bytes(file.get_payload(decode=True))
            print(f"Transcription received {file.get_filename()} ({file.get_content_type()}, {audio.stat().st_size} bytes)", flush=True)
            reply = b'{"text":"Native microphone test transcript"}'
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(reply)))
            self.end_headers()
            self.wfile.write(reply)
    return ThreadingHTTPServer(('127.0.0.1', 0), Transcriber)


def free_port():
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        return listener.getsockname()[1]


def exercise(desktop, cli, root, stack, remote):
    runtime = root / 'runtime'
    runtime.mkdir(mode=0o700)
    env = dict(os.environ, HOME=str(root), XDG_CONFIG_HOME=str(root / 'config'),
               XDG_DATA_HOME=str(root / 'data'), XDG_CACHE_HOME=str(root / 'cache'),
               XDG_RUNTIME_DIR=str(runtime), GDK_BACKEND='x11', GTK_MODULES='gail:atk-bridge',
               WEBKIT_DISABLE_COMPOSITING_MODE='1', PULSE_SERVER=f'unix:{runtime}/pulse/native')
    # Test processes use their own Pulse server even on workstations with a live session.
    log = stack.enter_context((root / 'desktop.log').open('w'))
    start(stack, 'openbox', env=env, log=log)
    start(stack, 'pulseaudio', '-n', '--exit-idle-time=-1', '--daemonize=no',
          '-L', 'module-native-protocol-unix', '-L', 'module-null-sink sink_name=fixture',
          '-L', 'module-remap-source master=fixture.monitor source_name=dictation', env=env, log=log)
    wait_for(lambda: (runtime / 'pulse/native').exists(), 'virtual sound server')
    run('pactl', 'set-default-source', 'dictation', env=env)
    tone = start(stack, 'gst-launch-1.0', '-q', 'audiotestsrc', 'is-live=true', '!', 'pulsesink',
          'device=fixture', env=env, log=log)

    instance = root / ('remote-instance' if remote else '.xpressclaw')
    instance.mkdir()
    port = free_port()
    (instance / 'xpressclaw.yaml').write_text(json.dumps({
        'instance': {'port': port}, 'system': {'data_dir': str(instance), 'workspace_dir': str(root / 'workspaces')},
        'agents': [{'name': 'dictation', 'backend': 'codex'}],
    }))
    audio = root / 'recording'
    speech = root / 'speech.mp3'
    run('gst-launch-1.0', '-q', 'audiotestsrc', 'num-buffers=180', '!', 'audioconvert', '!',
        'lamemp3enc', '!', 'filesink', f'location={speech}')
    service = provider(audio, speech)
    threading.Thread(target=service.serve_forever, daemon=True).start()
    stack.callback(service.server_close)
    stack.callback(service.shutdown)
    (instance / 'speech-settings.json').write_text(json.dumps({
        'enabled': True, 'base_url': f'http://127.0.0.1:{service.server_port}/v1',
    }))
    local_bin = root / 'bin'
    local_bin.mkdir()
    shutil.copy2(desktop, local_bin / 'xpressclaw-desktop')
    os.symlink(cli.resolve(), local_bin / 'xpressclaw')
    browser_log = root / 'opened-url'
    browser = local_bin / 'fixture-browser'
    browser.write_text(f'#!/bin/sh\nprintf "%s\\n" "$1" > "{browser_log}"\n')
    browser.chmod(0o755)
    apps = Path(env['XDG_DATA_HOME']) / 'applications'
    apps.mkdir(parents=True)
    (apps / 'fixture-browser.desktop').write_text(f'[Desktop Entry]\nType=Application\nName=Fixture\nExec={browser} %u\nMimeType=x-scheme-handler/https;\n')
    config = Path(env['XDG_CONFIG_HOME'])
    config.mkdir(exist_ok=True)
    (config / 'mimeapps.list').write_text('[Default Applications]\nx-scheme-handler/https=fixture-browser.desktop\n')
    if remote:
        # Start a separate signed listener before Desktop resolves its saved profile.
        start(stack, str(cli.resolve()), 'up', '--instance', str(instance), env=env, log=log)
        origin = f'http://127.0.0.1:{port}'
        def remote_bootstrap():
            try:
                with urllib.request.urlopen(origin + '/api/auth/bootstrap', timeout=2) as response:
                    return json.load(response)
            except urllib.error.URLError:
                return None
        identity = wait_for(remote_bootstrap, 'remote instance identity')
        profiles = config / 'ai.xpress.xpressclaw'
        profiles.mkdir(parents=True)
        (profiles / 'instance-profiles.json').write_text(json.dumps({
            'version': 1, 'active_profile_id': 'fixture', 'profiles': [{
                'id': 'fixture', 'name': 'Remote fixture', 'url': origin, 'local': False,
                'instance_id': identity['instance_id'], 'identity_public_key': identity['identity_public_key'],
                'authentication': 'none', 'confirmed_unauthenticated_remote': True,
            }],
        }))
        local = root / '.xpressclaw'
        local.mkdir()
        (local / 'xpressclaw.yaml').write_text(json.dumps({'instance': {'port': free_port()}, 'agents': []}))
    start(stack, str(local_bin / 'xpressclaw-desktop'), env=env, log=log)
    wait_for(lambda: bounds('Dictate message'), 'Desktop composer', timeout=90)
    with urllib.request.urlopen(f'http://localhost:{port}/api/setup/check-docker', timeout=10) as response:
        runtime_available = json.load(response)['available']
    if not runtime_available:
        click('Dismiss', frame='xpressclaw')
    placeholder = 'Describe the outcome you want…'
    if not remote:
        click('Canvas', frame='xpressclaw')
        click('C session Auto · No folder yet', frame='xpressclaw')
        placeholder = 'Send work or ask a question…'
    check_recording(root, audio, placeholder)
    if not remote:
        click('Tabs', frame='xpressclaw')
        click('+ New work', frame='xpressclaw')
    tone.terminate()
    tone.wait(timeout=5)
    check_file_selection_and_clipboard(root, stack, env, log, remote)
    check_conversation_actions(port, root, env, browser_log)
    check_secondary_window(runtime_available)


def check_recording(root, audio, placeholder):
    def microphone_in_composer():
        entry = next((n for n in walk(pyatspi.Registry.getDesktop(0)) if n.name == placeholder
                      and n.getState().contains(pyatspi.STATE_SHOWING)), None)
        parent = entry.parent if entry else None
        while parent:
            for node in walk(parent):
                if node.name == 'Dictate message' and node.getState().contains(pyatspi.STATE_SHOWING):
                    return node.queryComponent().getExtents(pyatspi.DESKTOP_COORDS)
            parent = parent.parent
        return None
    rect = wait_for(microphone_in_composer, f'microphone for {placeholder}')
    run('xdotool', 'mousemove', str(rect.x + rect.width // 2), str(rect.y + rect.height // 2), 'click', '1')
    click('Allow microphone')
    wait_for(lambda: bounds('Finish dictation'), 'live recording')
    time.sleep(1.5)
    click('Finish dictation')
    wait_for(lambda: audio.is_file() and audio.stat().st_size, 'transcription upload')
    decoded = root / 'samples'
    run('gst-launch-1.0', '-q', 'filesrc', f'location={audio}', '!', 'decodebin', '!',
        'audioconvert', '!', 'audio/x-raw,format=S16LE,channels=1', '!', 'filesink', f'location={decoded}', timeout=20)
    assert max(map(abs, array('h', decoded.read_bytes())), default=0) > 100, 'Recording contained no test tone'
    def draft_contains_transcript():
        for node in walk(pyatspi.Registry.getDesktop(0)):
            if node.name == placeholder and node.getState().contains(pyatspi.STATE_EDITABLE):
                text = node.queryText()
                if 'Native microphone test transcript' in text.getText(0, text.characterCount):
                    return True
        return False
    wait_for(draft_contains_transcript, 'transcript in editable draft')
    print('Native microphone permission, audible capture, transcription upload and editable draft passed.', flush=True)


def check_file_selection_and_clipboard(root, stack, env, log, remote):
    png = root / 'fixture.png'
    png.write_bytes(base64.b64decode('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8X1HwAFMgITNj/QsAAAAABJRU5ErkJggg=='))
    click('Attach images')
    chooser = wait_for(lambda: next((n for n in walk(pyatspi.Registry.getDesktop(0))
                                      if n.getRole() == pyatspi.ROLE_FILE_CHOOSER and n.getState().contains(pyatspi.STATE_ACTIVE)), None),
                       'focused file chooser')
    run('xdotool', 'key', 'ctrl+l')
    entry = wait_for(lambda: next((n for n in walk(chooser) if n.getState().contains(pyatspi.STATE_FOCUSED)
                                   and n.getState().contains(pyatspi.STATE_EDITABLE)), None), 'filename entry')
    entry.queryEditableText().setTextContents(str(png))
    # GTK asynchronously validates the location before Enter can accept it.
    time.sleep(.8)
    run('xdotool', 'key', 'Return')
    click('Remove fixture.png')

    start(stack, 'xclip', '-selection', 'clipboard', '-t', 'image/png', '-quiet', str(png), env=env, log=log)
    wait_for(lambda: b'image/png' in subprocess.run(['xclip', '-selection', 'clipboard', '-o', '-t', 'TARGETS'],
                                                    capture_output=True, timeout=3, env=env).stdout, 'PNG clipboard owner')
    click('Describe the outcome you want…')
    run('xdotool', 'key', 'ctrl+v')
    pasted = ('Remove image.png', 'Remove pasted-image.png')
    if remote:
        wait_for(lambda: bounds(pasted) or bounds('Paste image'), 'clipboard image or native consent')
        if bounds('Paste image'):
            click('Paste image')
    click(pasted)
    click('D dictation')
    click('Copy project ID')
    def text_copied():
        return subprocess.run(['xclip', '-selection', 'clipboard', '-o'], env=env,
                              capture_output=True, timeout=3).stdout == b'dictation'
    if remote:
        wait_for(lambda: text_copied() or bounds('Copy text'), 'clipboard write or native consent')
        if bounds('Copy text'):
            click('Copy text')
    wait_for(text_copied, 'copied project ID')
    print('Native file selection, image paste and clipboard text copy passed.', flush=True)


def check_conversation_actions(port, root, env, browser_log):
    base = f'http://localhost:{port}/api'
    def post(path, body):
        req = urllib.request.Request(base + path, data=json.dumps(body).encode(), headers={'Content-Type': 'application/json'})
        with urllib.request.urlopen(req, timeout=10) as response:
            return json.load(response)
    chat = post('/conversations', {'project_id': 'dictation', 'participant_ids': ['dictation'], 'title': 'Media check'})
    target = f"/conversations/{chat['id']}"
    url = 'https://example.org/desktop-check'
    post(target + '/agent-messages', {
        'agent_id': 'dictation', 'content': f'Test desktop playback. [Browser check]({url})',
        'attachments': [{'name': 'sample.txt', 'mime_type': 'text/plain', 'data': 'aGVsbG8='}],
    })
    click(('# Media check', 'Media check'))
    click('Read aloud')
    wait_for(lambda: any(not stream['corked'] for stream in json.loads(run('pactl', '-f', 'json', 'list', 'sink-inputs', env=env))),
             'Web Audio playback on the system output')
    click('Browser check')
    wait_for(lambda: browser_log.exists() and browser_log.read_text().strip() == url, 'system browser handoff')
    click('sample.txt 5 B')
    wait_for(lambda: 'save' in run('xdotool', 'getactivewindow', 'getwindowname').decode().lower(), 'Save dialog')
    destination = root / 'downloaded.txt'
    run('xdotool', 'key', 'ctrl+a')
    run('xdotool', 'type', str(destination))
    run('xdotool', 'key', 'Return')
    wait_for(lambda: destination.exists() and destination.read_bytes() == b'hello', 'saved attachment bytes')
    click('Delete message')
    click('Cancel')
    with urllib.request.urlopen(base + target + '/messages', timeout=10) as response:
        assert any('desktop playback' in m['content'] for m in json.load(response)), 'Cancel deleted the message'
    click('Delete message')
    click(('OK', 'Ok'))
    def message_deleted():
        with urllib.request.urlopen(base + target + '/messages', timeout=10) as response:
            return not json.load(response)
    wait_for(message_deleted, 'explicitly confirmed deletion')
    print('Read-aloud output, system browser handoff, file download, and native cancel/confirm passed.', flush=True)


def check_secondary_window(runtime_available):
    click('+ New work')
    click(('New work', 'New work Close New work'), button=3)
    click('Open in New Window')
    secondary = 'New work — xpressclaw'
    wait_for(lambda: bounds('Dictate message', secondary), 'secondary workspace composer')
    if not runtime_available:
        click('Dismiss', frame=secondary)
    click('Dictate message', frame=secondary)
    click('Deny')
    wait_for(lambda: bounds('Dismiss dictation error', secondary), 'denied microphone notice')
    click('Dismiss dictation error', frame=secondary)
    click('Close window', frame=secondary)
    wait_for(lambda: not bounds('Close window', secondary) and bounds('Close window', 'xpressclaw'), 'secondary window close')
    print('Secondary window microphone denial and close passed.', flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--remote', action='store_true', help='Select a separate pinned instance')
    parser.add_argument('desktop', type=Path)
    parser.add_argument('cli', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory, ExitStack() as processes:
        root = Path(directory)
        try:
            exercise(args.desktop, args.cli, root, processes, args.remote)
        except Exception:
            if (root / 'desktop.log').exists():
                print((root / 'desktop.log').read_text(errors='replace')[-5000:])
            raise
