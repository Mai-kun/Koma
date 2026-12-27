"""Verify a prebuilt Koma setup in a new disposable directory. No live shell changes."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import time


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def sha(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def snapshot(folder):
    require(folder.is_dir(), 'Missing directory ' + folder.name)
    return {p.relative_to(folder).as_posix(): sha(p) if p.is_file() else '<directory>'
            for p in sorted(folder.rglob('*'))}


exe = Path(sys.argv[1]).resolve(strict=True)
root = Path(sys.argv[2]).resolve()
require(os.name == 'nt' and exe.is_file() and exe.suffix.lower() == '.exe', 'Windows setup expected')
root.mkdir(parents=True, exist_ok=False)
home = root / 'synthetic profile'
home.mkdir()
(home / 'preferences.json').write_text('{"version":1,"volume":0.44}', encoding='utf8')
(home / 'state.json').write_text('{"version":1,"recent":[]}', encoding='utf8')
(home / 'sample.flac').write_bytes(b'fLaC-synthetic-sentinel')
initial = snapshot(home)
base = root / 'Koma тест 07'
base.mkdir()
app, backup = base / 'Koma', base / 'Koma.previous'
env = {k:v for k,v in os.environ.items() if not k.startswith('KOMA_')}
env.update(KOMA_HOME=str(home), PATH=os.pathsep.join([os.environ['SystemRoot'] + r'\System32', os.environ['SystemRoot']]))


def run(name, *args, expected=0):
    start = time.monotonic()
    result = subprocess.run([exe, '--silent', '--test-root', base, *args],
                            cwd=root, env=env, timeout=180, creationflags=subprocess.CREATE_NO_WINDOW)
    row = dict(case=name, exit=result.returncode, expected=expected,
               elapsed_s=round(time.monotonic()-start, 3), preserved=snapshot(home)==initial,
               residual_stages=len(list(base.glob('Koma-stage-*'))))
    print(json.dumps(row), flush=True)
    require(row['exit']==expected and row['preserved'] and not row['residual_stages'], name)


print(json.dumps(dict(setup=exe.name, sha256=sha(exe), isolated=True)), flush=True)
run('prerequisites', '--test-prerequisites')
run('missing-runtime', '--simulate-missing-runtime', expected=1)
require(not list(base.iterdir()), 'Prerequisite checks changed installation')
# Windows PIDs are multiples of four. Simulate an already exited helper.
run('removed-before-update', '--wait-helper', '2147483647', expected=1)
require(not app.exists(), 'Update recreated removed installation')
run('interrupted-extract', '--simulate-extract-failure', expected=1)
run('install')
receipt = json.loads((app / '.koma-install.json').read_bytes())
info = json.loads((app / 'BUILD-INFO.json').read_bytes())
require(receipt['owner']=='org.koma.Koma' and receipt['sandbox'] is True
        and receipt['version']==info['version'] and not backup.exists(), 'Invalid installation')
original = snapshot(app)
manifest = dict(reversed(line.split('  ',1)) for line in (app/'MANIFEST.sha256').read_text('utf8').splitlines())
manifest.update({'MANIFEST.sha256':receipt['manifest'], 'Uninstall.exe':receipt['uninstaller'],
                 'licenses':'<directory>', '.koma-install.json':original['.koma-install.json']})
require(original==manifest and 'Koma.exe' in original, 'Payload integrity failed')
print(json.dumps(dict(version=info['version'], revision=info['revision'], entries=len(original))), flush=True)
first = app.stat().st_ino
run('duplicate-update', '--wait-helper', '2147483647', expected=1)
require(app.stat().st_ino==first and not backup.exists(), 'Duplicate update replaced the installation')
run('reinstall-same-version')
require(snapshot(app)==original==snapshot(backup) and backup.stat().st_ino==first, 'Reinstallation did not retain predecessor')
second = app.stat().st_ino
require(second!=first, 'No directory swap detected')
run('failed-restart', '--simulate-launch-failure', expected=1)
require(snapshot(app)==original and app.stat().st_ino==second and not backup.exists(),
        'Launch failure did not restore the working installation')
run('rollback-after-swap-with-transient-sharing-violation', '--simulate-failure', expected=1)
require(snapshot(app)==original and app.stat().st_ino==second and not backup.exists(), 'Rollback failed')
# Interrupt the two directory moves at their boundary. Setup must first restore
# the verified predecessor even if extraction of the new payload then fails.
app.rename(backup)
run('recover-between-moves', '--simulate-extract-failure', expected=1)
require(snapshot(app)==original and app.stat().st_ino==second and not backup.exists(),
        'Interrupted installation lost its predecessor')
extra = app / 'unrelated.txt'
extra.write_bytes(b'preserve me')
with_extra = snapshot(app)
for operation, args in [('refuse-upgrade', []), ('refuse-uninstall', ['--uninstall'])]:
    run(operation, *args, expected=1)
    require(snapshot(app)==with_extra, 'Unexpected file or installation changed')
extra.unlink()
run('reinstall-before-removal')
require(snapshot(app)==original==snapshot(backup), 'Reinstallation integrity failed')
run('uninstall', '--uninstall')
require(not list(base.iterdir()) and snapshot(home)==initial, 'Residual files or changed user data')
print(json.dumps(dict(result='PASS', profile_unchanged=True, shell_registration='NOT TESTED')))
