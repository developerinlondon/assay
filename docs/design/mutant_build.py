"""Shared build handling for the mutation runners: one throwaway cargo target
dir per run, removed however the run ends, and a result that tells a failed
test from a failed build."""
import contextlib
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
import time

CARGO = shlex.split(os.environ.get("CARGO", "cargo"))
WRAPPER = shlex.split(os.environ.get("CARGO_WRAPPER", ""))
TMP_ROOT = "/var/build/cargo/tmp"
TEST_FAILED = re.compile(r"^test result: FAILED", re.M)
BUILD_FAILED = re.compile(r"^error\[E|could not compile", re.M)


def classify(returncode, out):
    """KILLED only when the tests compiled and one failed."""
    if returncode == 0:
        return "PASS"
    if TEST_FAILED.search(out):
        return "KILLED"
    if BUILD_FAILED.search(out):
        return "BUILD_ERROR"
    return "ERROR"


@contextlib.contextmanager
def target_dir(name):
    """Yield the cargo variables for this run; delete the dir on exit, on SIGINT and on SIGTERM."""
    path = f"{TMP_ROOT}/mut-{name}-{os.getpid()}"
    env = {"CARGO_TARGET_DIR": path, "CARGO_INCREMENTAL": "0"}
    old = {s: signal.signal(s, lambda *_: sys.exit(130)) for s in (signal.SIGINT, signal.SIGTERM)}
    try:
        yield env
    finally:
        # An interrupted bounded run can outlive its killed wrapper for a moment and
        # keep writing, so retry until the dir is really gone.
        for _ in range(60):
            shutil.rmtree(path, ignore_errors=True)
            if not os.path.exists(path):
                break
            time.sleep(0.5)
        for s, h in old.items():
            signal.signal(s, h)


def run_tests(env, pkg, args):
    # A wrapper such as `agentkit-run --profile compile --` scrubs the environment, so the
    # variables travel as `env` arguments inside it.
    cmd = WRAPPER + ["env"] + [f"{k}={v}" for k, v in env.items()] + CARGO + ["test", "-p", pkg] + args
    for _ in range(240):
        proc = subprocess.run(cmd, capture_output=True, text=True)
        out = proc.stdout + proc.stderr
        # bounded-run exits 75 when every slot is held by another agent's job; that says
        # nothing about the mutant, so wait for a slot instead of recording a result.
        if proc.returncode == 75 and "bounded-run slots are busy" in out:
            time.sleep(15)
            continue
        break
    result = classify(proc.returncode, out)
    if result in ("BUILD_ERROR", "ERROR"):
        print("\n".join(out.splitlines()[-30:]), file=sys.stderr)
    return result
