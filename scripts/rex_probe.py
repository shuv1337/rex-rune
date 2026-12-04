"""The rex-probe a script runs: one built from this checkout now, never a stale leftover.

Shared by connection-only-smoke.py and keymap-fixture.py. An explicit path (an argument or
REX_PROBE, as the Nix check passes its own release build) is used as given. Otherwise Cargo
builds the protocol-only probe first, which does nothing when it is already current, and the
script runs the binary Cargo reports, wherever the target directory is. Either way the probe
must answer --version, which a build older than that flag cannot, and the version it reports
is printed so a run records which probe it used.
"""

import json
import os
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def build():
    """Build rex-probe from this checkout and return the executable Cargo produced."""
    result = subprocess.run(
        ["cargo", "build", "--locked", "--no-default-features", "--bin", "rex-probe",
         "--message-format=json-render-diagnostics"],
        cwd=ROOT, stdout=subprocess.PIPE, text=True, check=True)
    for line in result.stdout.splitlines():
        message = json.loads(line)
        if (message.get("reason") == "compiler-artifact"
                and message.get("target", {}).get("name") == "rex-probe"
                and message.get("executable")):
            return Path(message["executable"])
    raise SystemExit("cargo built no rex-probe executable")


def resolve(explicit=None):
    """The probe to run: `explicit`, else $REX_PROBE, else a fresh build. Checked with --version."""
    given = explicit or os.environ.get("REX_PROBE")
    probe = Path(given).resolve() if given else build()
    if not probe.is_file():
        raise SystemExit(f"rex-probe not found: {probe}")
    try:
        result = subprocess.run([str(probe), "--version"], capture_output=True, text=True,
                                timeout=15)
    except subprocess.TimeoutExpired:
        result = None
    if result is None or result.returncode != 0 or not result.stdout.startswith("rex-probe "):
        raise SystemExit(f"{probe} does not answer --version; it predates this checkout, so rebuild it")
    print(f"Using {result.stdout.strip()} at {probe}")
    return probe
