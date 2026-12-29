"""Check the installed association helper against a private --test-root only."""
import json
import os
from pathlib import Path
import subprocess
import sys


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


setup = Path(sys.argv[1]).resolve(strict=True)
root = Path(sys.argv[2]).resolve()
root.mkdir(parents=True, exist_ok=False)
base = root / 'Koma тест 14'
base.mkdir()
app = base / 'Koma'
env = {k: v for k, v in os.environ.items() if not k.startswith('KOMA_')}
env.update(KOMA_HOME=str(root / 'isolated profile'))


def run(exe, *args, expected=0):
    result = subprocess.run([exe, '--silent', *args, '--test-root', base],
                            capture_output=True, timeout=180, env=env, cwd=root,
                            creationflags=subprocess.CREATE_NO_WINDOW)
    require(result.returncode == expected, f'{args} returned {result.returncode}')
    return result.stdout.decode('ascii').splitlines()


def check(name, wanted, *, apply=True):
    args = ['--apply=' + ','.join(sorted(wanted))] if apply else []
    rows = run(app / 'Uninstall.exe', '--associations', *args)
    expected = {f'{ext}\t{int(ext in wanted)}\t{int(ext in wanted)}\tunknown' for ext in inventory}
    require(len(rows) == len(expected) and set(rows) == expected, name)
    print(json.dumps(dict(case=name, selected=sorted(wanted), count=len(inventory),
                          effective='unknown (synthetic registry)', result='PASS')), flush=True)


run(setup)
require(json.loads((app / '.koma-install.json').read_bytes())['sandbox'] is True, 'Sandbox required')
inventory = {}
for line in (app / 'extensions.txt').read_text('utf8').splitlines():
    group, ext = line.split(':')
    require(ext not in inventory, 'Repeated extension')
    inventory[ext] = group
require(inventory.get('mp4') == 'video', 'MP4 missing')
try:
    check('initial', set(), apply=False)
    check('select all', set(inventory))
    for kind in ['image', 'audio', 'video']:
        check(kind, {ext for ext, group in inventory.items() if group == kind})
    check('individual', {'mp4', 'png'})
    for invalid in ['mp4,png,exe', 'mp4,mp4', 'mp4,', r'..\file']:
        run(app / 'Uninstall.exe', '--associations', '--apply=' + invalid, expected=1)
    check('invalid choices refused', {'mp4', 'png'}, apply=False)
    run(setup)
    check('reinstall', {'mp4', 'png'}, apply=False)
    check('deselect all', set())
    check('persistent empty', set(), apply=False)
finally:
    run(setup, '--uninstall')
require(not list(base.iterdir()), 'Residual installation files')
