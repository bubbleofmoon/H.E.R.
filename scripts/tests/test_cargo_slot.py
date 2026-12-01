#!/usr/bin/env python3
"""Windows-focused tests for scripts/cargo-slot.ps1 ticket validation and orphan target pruning.

Run: python -I scripts/tests/test_cargo_slot.py
"""
from __future__ import annotations

from datetime import datetime, timezone
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent.parent
CARGO_SLOT = ROOT / "scripts" / "cargo-slot.ps1"
POWERSHELL = shutil.which("powershell") or shutil.which("powershell.exe")


def _run_cargo_slot(
    ticket: str,
    worktree: Path,
    evidence_dir: Path,
    run_name: str,
    *,
    env: dict[str, str],
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [
            POWERSHELL,
            "-NoProfile",
            "-File",
            str(CARGO_SLOT),
            "-Ticket",
            ticket,
            "-WorkTree",
            str(worktree),
            "-EvidenceDir",
            str(evidence_dir),
            "-RunName",
            run_name,
            "-Cargo",
            "fmt -- --check",
        ],
        cwd=ROOT,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env,
        check=False,
    )


@unittest.skipUnless(os.name == "nt" and POWERSHELL, "requires Windows PowerShell")
class CargoSlotTests(unittest.TestCase):
    def test_rejects_unsafe_ticket_names(self):
        tmp = Path(tempfile.mkdtemp(prefix="cargo-slot-ticket-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        env = dict(os.environ)
        env["HER_TARGET_ROOT"] = str(tmp / "targets")
        env["HER_WORKTREE_ROOT"] = str(tmp / "wt")

        for bad_ticket in ("bad/ticket", "bad\\ticket", "..", "a:b", "with space"):
            with self.subTest(ticket=bad_ticket):
                done = _run_cargo_slot(bad_ticket, ROOT, tmp / "ev", "bad", env=env)
                self.assertNotEqual(done.returncode, 0)
                self.assertIn("invalid -Ticket", done.stderr + done.stdout)

    def test_orphan_and_marker_pruning_protects_active_exempt_and_locked_targets(self):
        tmp = Path(tempfile.mkdtemp(prefix="cargo-slot-prune-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)

        targets = tmp / "targets"
        worktrees = tmp / "wt"
        evidence = tmp / "ev"
        locks = tmp / "locks"
        locks.mkdir(parents=True)

        # 1) Legacy orphan (no marker, no matching worktree dir) -> pruned.
        (targets / "orphan-t").mkdir(parents=True)
        (targets / "orphan-t" / "dummy.bin").write_bytes(b"abc")

        # 2) Marker orphan (recorded worktree deleted) -> pruned.
        (targets / "marker-orphan").mkdir(parents=True)
        (targets / "marker-orphan" / ".her-worktree.txt").write_text(str(tmp / "deleted-wt"), encoding="utf-8")

        # 3) Active custom worktree via .her-worktree.txt -> preserved.
        custom_wt = tmp / "custom-wt"
        custom_wt.mkdir()
        (targets / "custom-ticket").mkdir(parents=True)
        (targets / "custom-ticket" / ".her-worktree.txt").write_text(str(custom_wt), encoding="utf-8")

        # 4) Active worktree matching leaf under HER_WORKTREE_ROOT -> preserved.
        (worktrees / "active-t").mkdir(parents=True)
        (targets / "active-t").mkdir(parents=True)
        (targets / "active-t" / "dummy.bin").write_bytes(b"abc")

        # 5) Exempt target names ('main', 'her') -> preserved even without matching HER_WORKTREE_ROOT entry.
        for exempt in ("main", "her"):
            (targets / exempt).mkdir(parents=True)
            (targets / exempt / "keep.bin").write_bytes(b"keep")

        # 6) Locked orphan (active lease owned by current live PID) -> skipped and preserved.
        (targets / "locked-orphan").mkdir(parents=True)
        (targets / "locked-orphan" / "keep.bin").write_bytes(b"busy")
        active_lock = locks / "build-slot-99.lock"
        active_lock.mkdir()
        now_iso = datetime.now(timezone.utc).isoformat()
        (active_lock / "owner.txt").write_text(
            f"locked-orphan run {now_iso} pid={os.getpid()}\n",
            encoding="ascii",
        )

        env = dict(os.environ)
        for key in ("QQBOT_BUILD_SLOTS", "QQBOT_TEST_SLOTS", "QQBOT_BUILD_CPUS", "QQBOT_TEST_CPUS", "QQBOT_TEST2_CPUS"):
            env.pop(key, None)
        env["HER_TARGET_ROOT"] = str(targets)
        env["HER_WORKTREE_ROOT"] = str(worktrees)
        env["QQBOT_BUILD_SLOT"] = str(locks / "build-slot.lock")
        env["QQBOT_TEST_SLOT"] = str(locks / "test-slot.lock")
        env["QQBOT_MIN_FREE_GB"] = "999999"
        env["QQBOT_TARGET_MAX_AGE_DAYS"] = "2"

        done = _run_cargo_slot("smoke-curr", ROOT, evidence, "orphan-smoke", env=env)
        self.assertEqual(done.returncode, 123, done.stdout + done.stderr)
        self.assertTrue((evidence / "orphan-smoke.disk.txt").is_file())

        prune_log = (evidence / "orphan-smoke.prune.txt").read_text(encoding="utf-8")
        self.assertRegex(prune_log, r"removed .*orphan-t.*reason=orphan")
        self.assertRegex(prune_log, r"removed .*marker-orphan.*reason=orphan")
        self.assertRegex(prune_log, r"skipped locked .*locked-orphan")

        self.assertFalse((targets / "orphan-t").exists())
        self.assertFalse((targets / "marker-orphan").exists())
        for kept in ("custom-ticket", "active-t", "main", "her", "locked-orphan"):
            self.assertTrue((targets / kept).exists(), f"expected {kept} to be preserved")


if __name__ == "__main__":
    unittest.main()
