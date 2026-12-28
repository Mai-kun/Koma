"""Exercise the prebuilt WPF setup under --test-root. Requires an interactive desktop."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

def require(ok, message):
    if not ok:
        raise RuntimeError(message)

runner, setup, output = (Path(a).resolve() for a in sys.argv[1:4])
output.mkdir(parents=True, exist_ok=False)
root = output / 'Programs'
app = root / 'Koma'
profile = output / 'home'
profile.mkdir()
prefs = profile / 'preferences.json'
original = b'{"version":1,"update_policy":0,"volume":0.44}'
prefs.write_bytes(original)
env = dict(os.environ, KOMA_HOME=str(profile))

def sha(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()

def run(case):
    subprocess.run([runner, setup, output, case], check=True, timeout=160, env=env)
    require(prefs.read_bytes() == original and not list(root.glob('Koma-stage-*')), case)

print('Setup', sha(setup), flush=True)
for test in ('main', 'missing', 'cancel'):
    run(test)
    require(not list(root.iterdir()), 'Unexpected changes before commit')
run('install')
receipt = json.loads((app / '.koma-install.json').read_bytes())
require(receipt['sandbox'] and receipt['images'] and not receipt['audio'] and receipt['video'], 'UIA selection')
first = sha(app / 'Koma.exe')
with (app / 'Koma.exe').open('rb') as lock:
    run('busy')
run('rollback')
require(sha(app / 'Koma.exe') == first, 'Rollback')
run('reinstall')
run('uninstall')
require(not list(root.iterdir()), 'Uninstall left files')
if len(sys.argv) > 4:
    baseline = Path(sys.argv[4]).resolve(strict=True)
    require(sha(baseline) == '983e7be0701a4ef18bbfa144125d18cca75fe68ce9cad6b1f4c64ba1b378fa5e',
            'Original 0.1.1 public setup required')
    subprocess.run([baseline, '--silent', '--test-root', root], check=True, env=env, timeout=120)
    run('upgrade')
    require(sha(app / 'Koma.exe') == first and (root / 'Koma.previous/Koma.exe').exists(), 'Upgrade')
    subprocess.run([setup, '--silent', '--test-root', root, '--uninstall'], check=True, env=env, timeout=120)
    require(not list(root.iterdir()) and prefs.read_bytes() == original, 'Profile preservation')
print('Presentation suite PASS')
