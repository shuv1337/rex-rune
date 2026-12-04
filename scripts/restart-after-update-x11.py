#!/usr/bin/env python3
"""Run after `cargo build --locked --example restart_after_update`.

Requires xvfb-run, xauth and Mesa software rendering. It uses a private X11 display (never
the person's) and private settings, seeds an already completed update, then clicks Restart to
finish in Rune's native loop: the fast exit must hand the installed binary to the restart,
replace the process with a stand-in program, and report a restart that cannot start with
status 1 (scripts/restart_after_update.py). Nothing installs or runs a real client.
REX_BIN can override the path to the native test entry point.
"""

import subprocess
import tempfile
from pathlib import Path

from restart_after_update import base_env, binary, check_all


def main():
    with tempfile.TemporaryDirectory(prefix="rex-update-restart-") as scratch:
        private = Path(scratch)

        def run(args, extra):
            return subprocess.run(
                ["xvfb-run", "-a", "timeout", "--kill-after=5s", "30s", str(binary()), *args],
                cwd=private,
                env=dict(base_env(private), **extra),
                capture_output=True,
                text=True,
            )

        check_all(run, private, "x11")


if __name__ == "__main__":
    main()
