# Elevated owner boundary and native evidence

## Sub-features

Track #785 separately from file-backed scheduler behavior. Cover protected credentials and settings, directory hardening, installer identity, foreign grants, exact ACL readback, denied process inspection and task elevation.

## How to get to it (user POV)

An installing user needs startup and protected settings access. A different account or an unverified process must not gain authority. A successful ordinary-user launch leaves elevated ownership and logon unproved.

## Driving it with Windows fixtures and herupdate

`node $helper drive --state $state --feature elevated-acl-785` returns `not-run`. With separate authorization use the existing isolated elevated runner in [Windows native proofs](../../../../docs/agents/windows-native-proofs.md). For `--bin her` select `guarded_fs::native_tests::verification_and_read_refuse_protected_foreign_sid_and_permissive_dir`. Check the foreign grant refusal, protected read failure, directory hardening and successful reread. Repeat under an ordinary token in its own fixture. Compare installing SID, actual file owner, protected DACL, permitted principals and read/write results on synthetic settings and credential files under each token. Record any missing elevated-owner comparison as an open #785 gap.

For a separately authorized scheduler round trip select `scheduled_task::native_tests::native_scheduler_round_trip`. Check elevation and unique triggerless test name before accepting the result. For interactive elevated lifecycle work use `python scripts/lifecycle/test-release-proof.py CANDIDATE SUPPORT EVIDENCE --highest`. Verify `execution-context.json` and `artifacts/task-principal.json` for caller elevation, Interactive logon, Highest run level and principal read before trigger. Observe process image, creation time, session and actual token. Include a denied-inspection fake and verify refusal without termination. Confirm every private task and child was retired.

## Gotchas

A non-elevated scheduler test can skip with success. The highest lifecycle proof rejects a non-elevated caller with exit 2. Neither file XML nor hidden-window sampling proves actual logon, interactive focus or elevated-owner equivalence. Keep raw identity and ACL records in authorized private storage. Never create accounts or alter shared task definitions for this guide.
