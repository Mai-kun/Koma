"""Observe a packaged x64 GUI launch and its window events on a Windows desktop.

Use --baseline for a known console build. Pass only disposable fixtures to
--media. The detached observer gives Koma no parent console to inherit, like
Explorer. Koma itself is launched with no console or visibility flags.
"""
import argparse
import ctypes as c
from ctypes import wintypes as w
import hashlib
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import time

from bench_startup import Desktop
from runtime_pe import imports


class ProcessEntry(c.Structure):
    _fields_ = [('size', w.DWORD), ('usage', w.DWORD), ('pid', w.DWORD),
                ('heap', c.c_size_t), ('module', w.DWORD), ('threads', w.DWORD),
                ('parent', w.DWORD), ('priority', w.LONG), ('flags', w.DWORD),
                ('exe', w.WCHAR * 260)]


def belongs_to(kernel, pid, root):
    if pid == root:
        return True
    # Console windows are often owned by a separate descendant (conhost).
    kernel.CreateToolhelp32Snapshot.restype = w.HANDLE
    snapshot = kernel.CreateToolhelp32Snapshot(2, 0)  # TH32CS_SNAPPROCESS
    if snapshot == w.HANDLE(-1).value:
        raise c.WinError(c.get_last_error())
    parents = {}
    try:
        entry = ProcessEntry(size=c.sizeof(ProcessEntry))
        ok = kernel.Process32FirstW(w.HANDLE(snapshot), c.byref(entry))
        while ok:
            parents[entry.pid] = entry.parent
            ok = kernel.Process32NextW(w.HANDLE(snapshot), c.byref(entry))
        if c.get_last_error() != 18:  # ERROR_NO_MORE_FILES
            raise c.WinError(c.get_last_error())
    finally:
        kernel.CloseHandle(w.HANDLE(snapshot))
    while pid in parents:
        pid = parents.pop(pid)
        if pid == root:
            return True
    return False


def monitor(exe, args):
    image = exe.read_bytes()
    imports(image)  # validate PE32+ and x64
    pe, = struct.unpack_from('<I', image, 0x3c)
    subsystem, = struct.unpack_from('<H', image, pe + 24 + 68)
    desk = Desktop()
    u = desk.user
    event_callback = c.WINFUNCTYPE(None, w.HANDLE, w.DWORD, w.HWND, w.LONG,
                                   w.LONG, w.DWORD, w.DWORD)
    u.SetWinEventHook.argtypes = [w.DWORD, w.DWORD, w.HANDLE, event_callback,
                                  w.DWORD, w.DWORD, w.DWORD]
    u.SetWinEventHook.restype = w.HANDLE
    u.UnhookWinEvent.argtypes = [w.HANDLE]
    u.GetClassNameW.argtypes = [w.HWND, w.LPWSTR, c.c_int]
    create, show = 0x8000, 0x8002
    events, external, errors = [], [], []
    process = None

    @event_callback
    def observe(_, event, hwnd, obj, child, thread, tick):
        try:
            if not process or not hwnd or obj or child:
                return
            pid = desk.owner(hwnd)
            name = c.create_unicode_buffer(128)
            u.GetClassNameW(hwnd, name, len(name))
            console = name.value in ('ConsoleWindowClass', 'PseudoConsoleWindow',
                                     'CASCADIA_HOSTING_WINDOW_CLASS', 'AsterWindow')
            if not console and (event != show or pid != process.pid):
                return
            if pid and belongs_to(desk.kernel, pid, process.pid):
                events.append(dict(event='show' if event == show else 'create',
                                   root=pid == process.pid, window=name.value,
                                   console=console, tick_ms=tick))
            elif console and event == show:
                # A delegated terminal can live outside the process tree.
                # Retain no PID, title, screen contents or unrelated window class.
                external.append(tick)
        except Exception as error:
            errors.append(str(error))

    def pump():
        msg = w.MSG()
        while u.PeekMessageW(c.byref(msg), None, 0, 0, 1):
            u.TranslateMessage(c.byref(msg))
            u.DispatchMessageW(c.byref(msg))
        if errors:
            raise RuntimeError(errors)
        u.MsgWaitForMultipleObjects(0, None, False, 25, 0x04ff)

    hooks = []
    with tempfile.TemporaryDirectory(prefix='koma-launch-') as home:
        env = {k: v for k, v in os.environ.items()
               if not k.startswith(('KOMA_', 'GH_', 'GITHUB_', 'RUST_', 'CARGO_'))}
        env.update(KOMA_HOME=str(Path(home).resolve()), KOMA_NO_CLIPBOARD='1',
                   PATH=os.environ['SystemRoot'] + r'\System32;' + os.environ['SystemRoot'])
        if args.settings:
            env['KOMA_PANEL'] = 'settings'
        command = [exe]
        if args.media:
            command.append(args.media.resolve(strict=True))
        try:
            for event in (show, create):
                hook = u.SetWinEventHook(event, event, None, observe, 0, 0, 2)
                if not hook:
                    raise c.WinError(c.get_last_error())
                hooks.append(hook)
            process = subprocess.Popen(command, cwd=home, env=env)
            deadline = time.monotonic() + 30
            hwnd = None
            while not hwnd and time.monotonic() < deadline and process.poll() is None:
                pump()
                hwnd = desk.window(process.pid)
            if not hwnd:
                raise RuntimeError('No application window')
            # A terminal delegated to an independent host may have only
            # a hidden PseudoConsoleWindow associated with the Koma PID.
            attached = bool(desk.kernel.AttachConsole(process.pid))
            if attached:
                if not desk.kernel.FreeConsole():
                    raise c.WinError(c.get_last_error())
            elif c.get_last_error() != 6:  # ERROR_INVALID_HANDLE = no console
                raise c.WinError(c.get_last_error())
            end = time.monotonic() + args.seconds
            while time.monotonic() < end and process.poll() is None:
                pump()
            if process.poll() is not None or desk.owner(hwnd) != process.pid:
                raise RuntimeError('Application closed unexpectedly')
            if not u.PostMessageW(hwnd, 0x0010, 0, 0):  # WM_CLOSE
                raise c.WinError(c.get_last_error())
            deadline = time.monotonic() + 20
            while process.poll() is None and time.monotonic() < deadline:
                pump()
            pump()
            if process.poll() != 0:
                raise RuntimeError(f'Normal shutdown failed: {process.returncode}')
        finally:
            for hook in hooks:
                u.UnhookWinEvent(hook)
            if process is not None and process.poll() is None:
                process.kill()  # only this disposable test child, on harness failure
                process.wait(timeout=10)

    shown = [e for e in events if e['event'] == 'show']
    if not any(e['root'] and not e['console'] for e in shown):
        raise RuntimeError('Missing application SHOW event, cannot verify desktop')
    consoles = [e for e in events if e['console']]
    correlated = any(abs(e['tick_ms'] - tick) <= 500 for e in consoles for tick in external)
    if args.baseline:
        ok = subsystem == 3 and attached and bool(consoles)
    else:
        ok = subsystem == 2 and not attached and not consoles
    print(json.dumps(dict(expected_console=args.baseline, subsystem=subsystem,
                          sha256=hashlib.sha256(image).hexdigest(),
                          settings=args.settings, media=bool(args.media),
                          console_attached=attached, external_show_within_500ms=correlated,
                          events=events, result='PASS' if ok else 'FAIL')))
    return 0 if ok else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('exe', type=Path)
    parser.add_argument('--baseline', action='store_true')
    parser.add_argument('--settings', action='store_true')
    parser.add_argument('--media', type=Path)
    parser.add_argument('--seconds', default=2, type=float)
    parser.add_argument('--observer', action='store_true', help=argparse.SUPPRESS)
    args = parser.parse_args()
    if sys.platform != 'win32' or not 0.1 <= args.seconds <= 120:
        parser.error('Requires Windows and 0.1 to 120 observation seconds')
    if not args.observer:
        child = subprocess.run([sys.executable, '-B', *sys.argv, '--observer'],
                               creationflags=0x8, capture_output=True)  # DETACHED_PROCESS
        sys.stdout.buffer.write(child.stdout)
        sys.stderr.buffer.write(child.stderr)
        return child.returncode
    if c.windll.kernel32.GetConsoleWindow():
        raise RuntimeError('Observer must not have a parent console')
    return monitor(args.exe.resolve(strict=True), args)


if __name__ == '__main__':
    sys.exit(main())
