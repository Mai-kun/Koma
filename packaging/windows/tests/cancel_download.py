"""Use the helper compiled with UPDATE_TEST, Offline.cs and an ephemeral verification key."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile


helper, feed, current, channel, version = sys.argv[1:]
cmd = [str(Path(helper).resolve(strict=True)), "download", current, channel, version]
with tempfile.TemporaryDirectory(prefix="Koma interrupted ") as scratch:
    env = dict(os.environ, KOMA_HOME=scratch, KOMA_TEST_FEED=str(Path(feed).resolve(strict=True)))
    root = Path(scratch)
    env["KOMA_TEST_CANCEL"] = "1"
    result = subprocess.run(cmd, env=env, capture_output=True, timeout=30)
    assert result.returncode == 1 and b"error Synthetic interrupted download." in result.stdout, result.stdout
    assert b"progress " in result.stdout and b"ready " not in result.stdout
    assert not list(root.rglob("setup.*"))
    print("Interrupted fetch rejected, no staged payload.")
    env["KOMA_TEST_CANCEL"] = "wait"
    with subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE) as proc:
        try:
            data, _ = proc.communicate(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            data, _ = proc.communicate(timeout=10)
        else:
            raise RuntimeError("Transport did not pause after first write")
    assert b"progress " in data and b"ready " not in data and proc.returncode != 0, data
    assert not list(root.rglob("*.exe"))
    print("Forced stop produced no executable or ready ticket. Partial files retained:",
          sum(1 for _ in root.rglob("*.part")))
