#!/usr/bin/env python3
"""Windows-focused tests for scripts/cargo-slot.ps1 ticket validation and orphan target pruning.

Run: python -I scripts/tests/test_cargo_slot.py
"""
from __future__ import annotations

import ctypes
from datetime import datetime, timezone
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time
import unittest

ROOT = Path(__file__).resolve().parent.parent.parent
CARGO_SLOT = ROOT / "scripts" / "cargo-slot.ps1"
POWERSHELL = shutil.which("powershell") or shutil.which("powershell.exe")
CSC_EXE = Path(r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe")


def _compile_fake_toolchain(base: Path) -> tuple[Path, Path, Path]:
    """Compile minimal fake vswhere.exe and cargo.exe for isolated cargo-slot tests."""
    pf86 = base / "pf86"
    vswhere_dir = pf86 / "Microsoft Visual Studio" / "Installer"
    vswhere_dir.mkdir(parents=True)
    vs_dir = base / "vs"
    vcvars = vs_dir / "VC" / "Auxiliary" / "Build" / "vcvars64.bat"
    vcvars.parent.mkdir(parents=True)
    vcvars.write_text("@echo off\r\n", encoding="ascii")

    vswhere_cs = base / "vswhere.cs"
    vswhere_cs.write_text(
        "using System;\n"
        "class Program {\n"
        "  static int Main() {\n"
        "    Console.WriteLine(Environment.GetEnvironmentVariable(\"FAKE_VS_PATH\"));\n"
        "    return 0;\n"
        "  }\n"
        "}\n",
        encoding="utf-8",
    )
    vswhere_exe = vswhere_dir / "vswhere.exe"
    subprocess.run(
        [str(CSC_EXE), "/nologo", f"/out:{vswhere_exe}", str(vswhere_cs)],
        check=True,
        capture_output=True,
        text=True,
    )

    home = base / "home"
    cargo_bin = home / ".cargo" / "bin"
    cargo_bin.mkdir(parents=True)
    cargo_cs = base / "cargo.cs"
    cargo_cs.write_text(
        "using System;\n"
        "using System.IO;\n"
        "class Program {\n"
        "  static int Main(string[] args) {\n"
        "    var cwdLog = Environment.GetEnvironmentVariable(\"FAKE_CARGO_CWD_LOG\");\n"
        "    if (!string.IsNullOrEmpty(cwdLog)) File.AppendAllText(cwdLog, Environment.CurrentDirectory + Environment.NewLine);\n"
        "    var waitFile = Environment.GetEnvironmentVariable(\"FAKE_CARGO_WAIT_FILE\");\n"
        "    if (!string.IsNullOrEmpty(waitFile)) {\n"
        "      var deadline = DateTime.UtcNow.AddSeconds(15);\n"
        "      while (!File.Exists(waitFile) && DateTime.UtcNow < deadline) System.Threading.Thread.Sleep(20);\n"
        "    }\n"
        "    bool noRun = Array.IndexOf(args, \"--no-run\") >= 0;\n"
        "    if (noRun) {\n"
        "      var buildExit = Environment.GetEnvironmentVariable(\"FAKE_BUILD_EXIT\");\n"
        "      return string.IsNullOrEmpty(buildExit) ? 0 : int.Parse(buildExit);\n"
        "    }\n"
        "    var outFile = Environment.GetEnvironmentVariable(\"FAKE_CARGO_STDOUT_FILE\");\n"
        "    if (!string.IsNullOrEmpty(outFile) && File.Exists(outFile)) Console.Out.Write(File.ReadAllText(outFile));\n"
        "    var errFile = Environment.GetEnvironmentVariable(\"FAKE_CARGO_STDERR_FILE\");\n"
        "    if (!string.IsNullOrEmpty(errFile) && File.Exists(errFile)) Console.Error.Write(File.ReadAllText(errFile));\n"
        "    var code = Environment.GetEnvironmentVariable(\"FAKE_CARGO_EXIT\");\n"
        "    return string.IsNullOrEmpty(code) ? 0 : int.Parse(code);\n"
        "  }\n"
        "}\n",
        encoding="utf-8",
    )
    cargo_exe = cargo_bin / "cargo.exe"
    subprocess.run(
        [str(CSC_EXE), "/nologo", f"/out:{cargo_exe}", str(cargo_cs)],
        check=True,
        capture_output=True,
        text=True,
    )
    return pf86, vs_dir, home


def _run_cargo_slot(
    ticket: str,
    worktree: Path,
    evidence_dir: Path,
    run_name: str,
    *,
    env: dict[str, str],
    cargo: str = "fmt -- --check",
    expect_fail: bool = False,
    crate: str | None = None,
) -> subprocess.CompletedProcess[str]:
    cmd = [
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
        cargo,
    ]
    if expect_fail:
        cmd.append("-ExpectFail")
    if crate is not None:
        cmd.extend(["-Crate", crate])
    return subprocess.run(
        cmd,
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

    @unittest.skipUnless(CSC_EXE.is_file(), "requires .NET Framework csc.exe")
    def test_crate_her_voice_start_banner_and_compact_tail(self):
        tmp = Path(tempfile.mkdtemp(prefix="cargo-slot-voice-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        pf86, vs_dir, home = _compile_fake_toolchain(tmp)
        wt = tmp / "wt"
        (wt / "her-voice").mkdir(parents=True)
        ev = tmp / "ev"
        locks = tmp / "locks"
        locks.mkdir()

        fake_out = tmp / "fake_stdout.txt"
        fake_err = tmp / "fake_stderr.txt"
        cwd_log = tmp / "cwd.log"
        fake_out.write_text(
            "\n".join([f"out-{i}" for i in range(1, 20)] + ["test result: ok. 1 passed; 0 failed"]),
            encoding="utf-8",
        )
        fake_err.write_text("\n".join(f"err-{i}" for i in range(1, 21)), encoding="utf-8")

        env = dict(os.environ)
        for key in ("QQBOT_BUILD_SLOTS", "QQBOT_TEST_SLOTS", "QQBOT_BUILD_CPUS", "QQBOT_TEST_CPUS", "QQBOT_TEST2_CPUS"):
            env.pop(key, None)
        env.update(
            {
                "ProgramFiles(x86)": str(pf86),
                "FAKE_VS_PATH": str(vs_dir),
                "USERPROFILE": str(home),
                "HER_TARGET_ROOT": str(tmp / "targets"),
                "QQBOT_BUILD_SLOT": str(locks / "build-slot.lock"),
                "QQBOT_TEST_SLOT": str(locks / "test-slot.lock"),
                "QQBOT_MIN_FREE_GB": "0",
                "FAKE_CARGO_CWD_LOG": str(cwd_log),
                "FAKE_CARGO_STDOUT_FILE": str(fake_out),
                "FAKE_CARGO_STDERR_FILE": str(fake_err),
                "FAKE_CARGO_EXIT": "0",
            }
        )

        done = _run_cargo_slot(
            "voice-slot",
            wt,
            ev,
            "voice-unit",
            env=env,
            cargo="test --all-targets",
            crate="her-voice",
        )
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        cwds = [Path(line.strip()).resolve() for line in cwd_log.read_text(encoding="utf-8").splitlines() if line.strip()]
        self.assertTrue(cwds)
        self.assertTrue(all(p == (wt / "her-voice").resolve() for p in cwds), cwds)

        lines = [ln for ln in done.stdout.splitlines() if ln.strip()]
        expected_stderr = ev / "voice-unit.stderr.log"
        self.assertEqual(lines[0], f"cargo-slot: started test in her-voice -> {expected_stderr}")
        tail_lines = lines[1:]
        self.assertLessEqual(len(tail_lines), 15)
        self.assertIn("test result: ok. 1 passed; 0 failed", tail_lines)
        self.assertIn("err-20", tail_lines)
        self.assertIn("out-1", (ev / "voice-unit.stdout.log").read_text(encoding="utf-8"))
        self.assertIn("err-1", expected_stderr.read_text(encoding="utf-8"))

    @unittest.skipUnless(CSC_EXE.is_file(), "requires .NET Framework csc.exe")
    def test_expect_fail_emits_prioritized_compact_tail(self):
        tmp = Path(tempfile.mkdtemp(prefix="cargo-slot-fail-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        pf86, vs_dir, home = _compile_fake_toolchain(tmp)
        wt = tmp / "wt"
        (wt / "her").mkdir(parents=True)
        ev = tmp / "ev"
        locks = tmp / "locks"
        locks.mkdir()

        fake_out = tmp / "fake_stdout.txt"
        fake_err = tmp / "fake_stderr.txt"
        fake_out.write_text(
            "\n".join(
                [f"noise-{i}" for i in range(1, 20)]
                + ["test demo::red ... FAILED", "test result: FAILED. 0 passed; 1 failed"]
            ),
            encoding="utf-8",
        )
        fake_err.write_text("error[E0308]: mismatched types\ntrailing stderr line\n", encoding="utf-8")

        env = dict(os.environ)
        for key in ("QQBOT_BUILD_SLOTS", "QQBOT_TEST_SLOTS", "QQBOT_BUILD_CPUS", "QQBOT_TEST_CPUS", "QQBOT_TEST2_CPUS"):
            env.pop(key, None)
        env.update(
            {
                "ProgramFiles(x86)": str(pf86),
                "FAKE_VS_PATH": str(vs_dir),
                "USERPROFILE": str(home),
                "HER_TARGET_ROOT": str(tmp / "targets"),
                "QQBOT_BUILD_SLOT": str(locks / "build-slot.lock"),
                "QQBOT_TEST_SLOT": str(locks / "test-slot.lock"),
                "QQBOT_MIN_FREE_GB": "0",
                "FAKE_CARGO_STDOUT_FILE": str(fake_out),
                "FAKE_CARGO_STDERR_FILE": str(fake_err),
                "FAKE_CARGO_EXIT": "101",
            }
        )

        done = _run_cargo_slot(
            "red-slot",
            wt,
            ev,
            "red-case",
            env=env,
            cargo="test --bin her",
            expect_fail=True,
        )
        self.assertEqual(done.returncode, 101, done.stdout + done.stderr)
        lines = [ln for ln in done.stdout.splitlines() if ln.strip()]
        self.assertTrue(lines[0].startswith("cargo-slot: started test in her -> "))
        tail_lines = lines[1:]
        self.assertLessEqual(len(tail_lines), 15)
        self.assertIn("test result: FAILED. 0 passed; 1 failed", tail_lines)
        self.assertIn("test demo::red ... FAILED", tail_lines)
        self.assertIn("error[E0308]: mismatched types", tail_lines)
        self.assertIn("trailing stderr line", tail_lines)

    @unittest.skipUnless(CSC_EXE.is_file(), "requires .NET Framework csc.exe")
    def test_uncapped_pid_locks_sweep_dead_owners_and_keep_live_owners(self):
        tmp = Path(tempfile.mkdtemp(prefix="cargo-slot-pid-sweep-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        pf86, vs_dir, home = _compile_fake_toolchain(tmp)
        wt = tmp / "wt"
        (wt / "her").mkdir(parents=True)
        ev = tmp / "ev"
        locks = tmp / "locks"
        locks.mkdir()

        dead_build = locks / "build-slot-pid-999999.lock"
        dead_build.mkdir()
        (dead_build / "owner.txt").write_text(
            f"old run {datetime.now(timezone.utc).isoformat()} pid=999999\n",
            encoding="ascii",
        )
        live_test = locks / f"test-slot-pid-{os.getpid()}.lock"
        live_test.mkdir()
        (live_test / "owner.txt").write_text(
            f"live run {datetime.now(timezone.utc).isoformat()} pid={os.getpid()}\n",
            encoding="ascii",
        )

        env = dict(os.environ)
        for key in ("QQBOT_BUILD_SLOTS", "QQBOT_TEST_SLOTS", "QQBOT_BUILD_CPUS", "QQBOT_TEST_CPUS", "QQBOT_TEST2_CPUS"):
            env.pop(key, None)
        env.update(
            {
                "ProgramFiles(x86)": str(pf86),
                "FAKE_VS_PATH": str(vs_dir),
                "USERPROFILE": str(home),
                "HER_TARGET_ROOT": str(tmp / "targets"),
                "QQBOT_BUILD_SLOT": str(locks / "build-slot.lock"),
                "QQBOT_TEST_SLOT": str(locks / "test-slot.lock"),
                "QQBOT_MIN_FREE_GB": "0",
                "FAKE_CARGO_EXIT": "0",
            }
        )

        done = _run_cargo_slot(
            "sweep-slot",
            wt,
            ev,
            "sweep",
            env=env,
            cargo="fmt -- --check",
        )
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertFalse(dead_build.exists(), "dead-PID lock directory must be swept on slot entry")
        self.assertTrue(live_test.exists(), "live-PID lock directory must be preserved")

    @unittest.skipUnless(CSC_EXE.is_file(), "requires .NET Framework csc.exe")
    def test_exit_slot_serializes_under_maintenance_mutex_and_handles_vanishing_locks(self):
        tmp = Path(tempfile.mkdtemp(prefix="cargo-slot-exit-mutex-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        pf86, vs_dir, home = _compile_fake_toolchain(tmp)
        wt = tmp / "wt"
        (wt / "her").mkdir(parents=True)
        ev = tmp / "ev"
        locks = tmp / "locks"
        locks.mkdir()

        base_env = dict(os.environ)
        for key in ("QQBOT_BUILD_SLOTS", "QQBOT_TEST_SLOTS", "QQBOT_BUILD_CPUS", "QQBOT_TEST_CPUS", "QQBOT_TEST2_CPUS"):
            base_env.pop(key, None)
        base_env.update(
            {
                "ProgramFiles(x86)": str(pf86),
                "FAKE_VS_PATH": str(vs_dir),
                "USERPROFILE": str(home),
                "HER_TARGET_ROOT": str(tmp / "targets"),
                "QQBOT_BUILD_SLOT": str(locks / "build-slot.lock"),
                "QQBOT_TEST_SLOT": str(locks / "test-slot.lock"),
                "QQBOT_MIN_FREE_GB": "0",
                "FAKE_CARGO_EXIT": "0",
            }
        )

        # Part 1: Exit-Slot must acquire Global\HER.CargoSlot.TargetMaintenance before removing the lock.
        cwd_log = tmp / "cwd.log"
        wait_file = tmp / "release.flag"
        part1_env = dict(base_env)
        part1_env["FAKE_CARGO_CWD_LOG"] = str(cwd_log)
        part1_env["FAKE_CARGO_WAIT_FILE"] = str(wait_file)

        cmd = [
            POWERSHELL,
            "-NoProfile",
            "-File",
            str(CARGO_SLOT),
            "-Ticket",
            "mutex-slot",
            "-WorkTree",
            str(wt),
            "-EvidenceDir",
            str(ev),
            "-RunName",
            "mutex-hold",
            "-Cargo",
            "fmt -- --check",
        ]
        proc = subprocess.Popen(
            cmd,
            cwd=ROOT,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=part1_env,
        )
        try:
            deadline = time.monotonic() + 15.0
            held_locks: list[Path] = []
            while time.monotonic() < deadline:
                if cwd_log.is_file():
                    held_locks = list(locks.glob("build-slot-pid-*.lock"))
                    if held_locks:
                        break
                self.assertIsNone(proc.poll(), "cargo-slot exited unexpectedly before holding lock")
                time.sleep(0.02)
            self.assertEqual(len(held_locks), 1, f"expected one active build lock, found {held_locks}")
            held_lock = held_locks[0]

            kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
            kernel32.CreateMutexW.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_wchar_p]
            kernel32.CreateMutexW.restype = ctypes.c_void_p
            kernel32.WaitForSingleObject.argtypes = [ctypes.c_void_p, ctypes.c_uint32]
            kernel32.WaitForSingleObject.restype = ctypes.c_uint32
            kernel32.ReleaseMutex.argtypes = [ctypes.c_void_p]
            kernel32.ReleaseMutex.restype = ctypes.c_int
            kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
            kernel32.CloseHandle.restype = ctypes.c_int

            WAIT_OBJECT_0 = 0x0
            WAIT_ABANDONED = 0x80
            handle = kernel32.CreateMutexW(None, False, r"Global\HER.CargoSlot.TargetMaintenance")
            if not handle:
                raise ctypes.WinError(ctypes.get_last_error())
            acquired = False
            try:
                wait_res = kernel32.WaitForSingleObject(handle, 10000)
                self.assertIn(wait_res, (WAIT_OBJECT_0, WAIT_ABANDONED), f"WaitForSingleObject returned {wait_res:#x}")
                acquired = True
                wait_file.write_text("go\n", encoding="ascii")
                time.sleep(0.4)
                self.assertTrue(
                    held_lock.exists(),
                    "Exit-Slot must wait for Global\\HER.CargoSlot.TargetMaintenance before removing its lock",
                )
            finally:
                if acquired:
                    kernel32.ReleaseMutex(handle)
                kernel32.CloseHandle(handle)

            out, err = proc.communicate(timeout=30)
            self.assertEqual(proc.returncode, 0, out + err)
            self.assertFalse(held_lock.exists(), "Exit-Slot must remove its lock after mutex release")
        finally:
            if not wait_file.exists():
                wait_file.write_text("cleanup\n", encoding="ascii")
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)

        # Part 2: concurrent cargo-slot runs survive rapidly disappearing transient lock directories.
        stop_churn = threading.Event()

        def churn_transient_locks() -> None:
            idx = 0
            while not stop_churn.is_set():
                transient = locks / f"build-slot-pid-{888880 + (idx % 6)}.lock"
                try:
                    transient.mkdir(exist_ok=True)
                    mode = idx % 3
                    if mode == 0:
                        (transient / "owner.txt").write_text("", encoding="ascii")
                    elif mode == 2:
                        (transient / "owner.txt").write_text(
                            "old run 2020-01-01T00:00:00Z pid=999999\n",
                            encoding="ascii",
                        )
                    shutil.rmtree(transient, ignore_errors=True)
                except OSError:
                    pass
                idx += 1
                time.sleep(0.002)

        churner = threading.Thread(target=churn_transient_locks, daemon=True)
        churner.start()
        procs: list[subprocess.Popen[str]] = []
        try:
            for idx in range(3):
                p = subprocess.Popen(
                    [
                        POWERSHELL,
                        "-NoProfile",
                        "-File",
                        str(CARGO_SLOT),
                        "-Ticket",
                        f"race-slot-{idx}",
                        "-WorkTree",
                        str(wt),
                        "-EvidenceDir",
                        str(ev),
                        "-RunName",
                        f"race-{idx}",
                        "-Cargo",
                        "fmt -- --check",
                    ],
                    cwd=ROOT,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                    env=base_env,
                )
                procs.append(p)
            for idx, p in enumerate(procs):
                out, err = p.communicate(timeout=30)
                self.assertEqual(p.returncode, 0, f"concurrent proc {idx} failed:\n{out}{err}")
        finally:
            stop_churn.set()
            churner.join(timeout=5)
            for p in procs:
                if p.poll() is None:
                    p.kill()
                    p.wait(timeout=5)


if __name__ == "__main__":
    unittest.main()
