# Offline installer contract

## Sub-features

Inspect `scripts/voice/install-voice-helper.ps1` for installation parameters, digest checks, download branches, staging, promotion and temporary directory cleanup.

## How to get to it (user POV)

Run `node $tool drive --state $state --feature installer-offline-contract`. Windows runs a missing-archive case inside the owned install directory. Other hosts record static findings and a blocked execution.

## Driving it with HTTP and raw TCP

This drive uses local files and PowerShell only. It checks the normalized installer digest before execution. Pass explicit `-InstallRoot`, safe `-Version`, mandatory `-BinaryPath`, missing local `-ModelArchivePath`, local `-LicensePath` and `-SkipVad`. Expect `ModelArchivePath not found` and an empty `deps/voice` directory after the installer cleans staging and work directories.

The script can also copy DLLs from `-SherpaLibDir` and use `-VadModelPath` instead of skipping VAD. A complete offline installation needs the pinned archive, explicit matching license and either a matching VAD file or the skip switch.

## Gotchas

There is no dry-run or offline switch. The default root comes from `HER_INSTALL_ROOT` or the protected production location. Missing path arguments can trigger curl downloads for the archive, license or VAD. An archive license can bypass the license download. Never rely on defaults. This negative check does not install or replace a version.
