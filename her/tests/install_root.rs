//! Spec seam 1: install-root isolation through the real paired binaries.
#[path = "../src/install_root.rs"]
mod install_root;
#[path = "fixtures/media.rs"]
mod media_fixture;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-install-guard-{}-{nanos}-{seq}",
            std::process::id(),
        )));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
fn make_writable(path: &Path, is_dir: bool) {
    #[cfg(windows)]
    #[allow(clippy::permissions_set_readonly_false)]
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        let _ = is_dir;
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            let mode = meta.permissions().mode();
            let add = if is_dir { 0o700 } else { 0o200 };
            if mode & add != add {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | add));
            }
        }
    }
}
fn clear_readonly_recursive(root: &Path) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let is_dir = meta.is_dir();
        make_writable(&path, is_dir);
        if is_dir {
            if let Ok(entries) = std::fs::read_dir(&path) {
                for entry in entries.flatten() {
                    stack.push(entry.path());
                }
            }
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(err) = std::fs::symlink_metadata(&self.0) {
            if err.kind() == std::io::ErrorKind::NotFound {
                return;
            }
        }
        const MAX_ATTEMPTS: usize = 20;
        let mut last_err = None;
        for attempt in 0..MAX_ATTEMPTS {
            match std::fs::remove_dir_all(&self.0) {
                Ok(()) => return,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
                Err(err) => {
                    last_err = Some(err);
                    clear_readonly_recursive(&self.0);
                    if attempt + 1 < MAX_ATTEMPTS {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
            }
        }
        if let Some(err) = last_err {
            eprintln!(
                "warning: failed to remove install_root fixture {}: {err}",
                self.0.display()
            );
        }
    }
}
fn command(image: &Path) -> Command {
    let mut cmd = Command::new(image);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd.env_remove("HER_RUNTIME_ROOT")
        .env_remove("HER_INSTALL_ROOT");
    cmd
}
/// Interpreter for the Python helpers: `python` when it runs, else `python3`.
fn python_program() -> &'static str {
    static PYTHON: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    PYTHON.get_or_init(|| {
        let runs = command(Path::new("python"))
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success());
        if runs {
            "python"
        } else {
            "python3"
        }
    })
}
fn refused(output: Output, reason: &str) {
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(reason),
        "{output:?}"
    );
}

#[test]
fn supervisor_outside_releases_refuses_install_runtime_before_any_writes() {
    let fixture = Fixture::new();
    let install = fixture.0.join("production");
    let runtime = install.join("runtime");
    for image in [env!("CARGO_BIN_EXE_her"), env!("CARGO_BIN_EXE_her-cli")] {
        let output = command(Path::new(image))
            .env("HER_INSTALL_ROOT", &install)
            .args(["supervise", "--runtime-root"])
            .arg(&runtime)
            .output()
            .unwrap();
        refused(
            output,
            "supervisor executable must live under the install root's releases",
        );
        assert!(
            !install.exists(),
            "refusal must precede runtime reads/writes"
        );
    }
}

#[test]
fn development_commands_refuse_install_runtime_before_dispatch() {
    let fixture = Fixture::new();
    let install = fixture.0.join("production");
    let runtime = install.join("runtime/not-created");
    for args in [
        vec!["lifecycle", "set", "stopped", "--confirm"],
        vec!["tasks", "list"],
        vec!["--console-serve", "--console-port", "43151"],
        vec!["--mcp-serve", "--console-port", "43151"],
        vec![
            "--live",
            "--live-groups",
            "group:1",
            "--console-port",
            "43151",
        ],
        vec!["release", "check"],
        vec!["release", "install"],
        vec!["install-root", "check-development"],
    ] {
        let output = command(Path::new(env!("CARGO_BIN_EXE_her-cli")))
            .env("HER_INSTALL_ROOT", &install)
            .args(args)
            .arg("--runtime-root")
            .arg(&runtime)
            .output()
            .unwrap();
        refused(
            output,
            "development runtime root is under the production install root",
        );
        assert!(!install.exists());
    }
}

#[test]
fn development_installer_refuses_protected_destination_with_external_runtime() {
    let fixture = Fixture::new();
    let install = fixture.0.join("production");
    let runtime = fixture.0.join("external-runtime");
    for dir in ["config", "data", "resources"] {
        std::fs::create_dir_all(runtime.join(dir)).unwrap();
    }
    std::fs::write(
        runtime.join("config/config.json"),
        r#"{"consoleToken":"fixture-token","update":{"policy":"off"}}"#,
    )
    .unwrap();
    std::fs::write(runtime.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
    std::fs::write(runtime.join("data/social-v2.json"), "{}").unwrap();
    let config = std::fs::read(runtime.join("config/config.json")).unwrap();
    for selected in [&runtime, &fixture.0.join("missing-runtime")] {
        refused(
            command(Path::new(env!("CARGO_BIN_EXE_her-cli")))
                .env("HER_INSTALL_ROOT", &install)
                .args(["release", "install", "--runtime-root"])
                .arg(selected)
                .output()
                .unwrap(),
            "release installation requires an executable under the install root's releases",
        );
        assert!(
            !install.exists(),
            "destination refusal must precede creation"
        );
        assert!(!runtime.join("data/locks").exists());
        assert_eq!(
            std::fs::read(runtime.join("config/config.json")).unwrap(),
            config
        );
    }
}

#[test]
fn lifecycle_option_value_double_dash_cannot_bypass_runtime_guard() {
    let fixture = Fixture::new();
    let install = fixture.0.join("production");
    let output = command(Path::new(env!("CARGO_BIN_EXE_her-cli")))
        .env("HER_INSTALL_ROOT", &install)
        .args([
            "lifecycle",
            "set",
            "running",
            "--by",
            "--",
            "--runtime-root",
        ])
        .arg(install.join("runtime"))
        .output()
        .unwrap();
    refused(
        output,
        "development runtime root is under the production install root",
    );
    assert!(!install.exists());
}

#[test]
fn retired_memory_probe_options_are_rejected() {
    let fixture = Fixture::new();
    let install = fixture.0.join("unused-install");
    for mode in [
        "--memory-probe",
        "--memory-write-probe",
        "--hot-render",
        "--index-hint",
    ] {
        let output = command(Path::new(env!("CARGO_BIN_EXE_her-cli")))
            .env("HER_INSTALL_ROOT", &install)
            .args(["--console-serve", "--runtime-root"])
            .arg(install.join("runtime"))
            .arg(mode)
            .output()
            .unwrap();
        refused(output, "unknown option");
    }
    assert!(!install.exists());
}

#[test]
fn development_destinations_are_guarded_without_a_runtime_even_from_installed_cli() {
    let fixture = Fixture::new();
    let install = fixture.0.join("production");
    let release = install.join("releases/test");
    std::fs::create_dir_all(&release).unwrap();
    let cli = release.join(if cfg!(windows) {
        "her-cli.exe"
    } else {
        "her-cli"
    });
    std::fs::copy(env!("CARGO_BIN_EXE_her-cli"), &cli).unwrap();
    for image in [Path::new(env!("CARGO_BIN_EXE_her-cli")), cli.as_path()] {
        let runtime = install.join("runtime");
        let output = command(image)
            .env("HER_INSTALL_ROOT", &install)
            .args(["install-root", "check-development", "--runtime-root"])
            .arg(&runtime)
            .output()
            .unwrap();
        refused(
            output,
            "development runtime root is under the production install root",
        );
        assert!(!runtime.exists());
    }
}

#[test]
fn media_evidence_child() {
    if std::env::var_os("HER_04_MEDIA_CHILD").is_some() {
        media_fixture::evidence("must-not-write.bin", b"synthetic");
    }
}

#[test]
fn media_evidence_destination_refuses_before_first_write() {
    let fixture = Fixture::new();
    let install = fixture.0.join("production");
    let output = command(&std::env::current_exe().unwrap())
        .args(["--exact", "media_evidence_child", "--nocapture"])
        .env("HER_04_MEDIA_CHILD", "1")
        .env("HER_INSTALL_ROOT", &install)
        .env("TICKET19_MEDIA_EVIDENCE", install.join("evidence"))
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("development runtime root is under the production install root"),
        "{output:?}"
    );
    assert!(!install.exists());
}

#[test]
fn release_helpers_guard_evidence_and_redirected_temp_before_first_write() {
    let fixture = Fixture::new();
    let install = fixture.0.join("production");
    std::fs::create_dir(&install).unwrap();
    let alias = fixture.0.join("temp-alias");
    link_directory(&install, &alias);
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/lifecycle");
    let mut failures = Vec::new();
    for name in ["test-release-proof.py", "test-release-chains.py"] {
        for protected_evidence in [true, false] {
            let evidence = if protected_evidence {
                install.join(name)
            } else {
                fixture.0.join(name)
            };
            let mut cmd = command(Path::new(python_program()));
            cmd.arg(scripts.join(name));
            cmd.arg(env!("CARGO_BIN_EXE_her-cli")).arg(&fixture.0);
            let selected_temp = if protected_evidence {
                &fixture.0
            } else {
                &alias
            };
            let output = cmd
                .arg(&evidence)
                .env("HER_TEST_CLI", env!("CARGO_BIN_EXE_her-cli"))
                .env("HER_INSTALL_ROOT", &install)
                .env("TEMP", selected_temp)
                .env("TMP", selected_temp)
                .env("TMPDIR", selected_temp)
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .output()
                .unwrap();
            if output.status.success()
                || evidence.exists()
                || std::fs::read_dir(&install).unwrap().count() != 0
                || !String::from_utf8_lossy(&output.stderr)
                    .contains("development runtime root is under the production install root")
            {
                failures.push(format!("{name} protected_evidence={protected_evidence}: {output:?}, evidence_exists={}", evidence.exists()));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn link_directory(target: &Path, alias: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, alias).unwrap();
    #[cfg(windows)]
    {
        let output = command(Path::new("cmd.exe"))
            .args(["/d", "/c", "mklink", "/J"])
            .arg(alias)
            .arg(target)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

#[test]
fn redirected_ancestor_into_install_root_refuses_even_with_parent_suffix() {
    let fixture = Fixture::new();
    let install = fixture.0.join("production");
    std::fs::create_dir(&install).unwrap();
    let alias = fixture.0.join("alias");
    link_directory(&install, &alias);
    let output = command(Path::new(env!("CARGO_BIN_EXE_her-cli")))
        .env("HER_INSTALL_ROOT", &install)
        .args(["install-root", "check-development", "--runtime-root"])
        .arg(alias.join("../development/runtime"))
        .output()
        .unwrap();
    refused(
        output,
        "development runtime root is under the production install root",
    );
    assert_eq!(std::fs::read_dir(&install).unwrap().count(), 0);
}

#[cfg(windows)]
#[test]
fn preflight_validates_resident_image_even_when_cli_is_installed() {
    let fixture = Fixture::new();
    let install = fixture.0.join("production");
    let entry = install.join("releases/test");
    std::fs::create_dir_all(&entry).unwrap();
    let cli = entry.join("her-cli.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_her-cli"), &cli).unwrap();
    let runtime = install.join("runtime");
    for name in ["config", "data", "resources"] {
        std::fs::create_dir_all(runtime.join(name)).unwrap();
    }
    let output = command(&cli)
        .env("HER_INSTALL_ROOT", &install)
        .args(["install-root", "check-supervisor", "--runtime-root"])
        .arg(&runtime)
        .arg("--executable")
        .arg(env!("CARGO_BIN_EXE_her"))
        .output()
        .unwrap();
    refused(
        output,
        "supervisor executable must live under the install root's releases",
    );
    assert!(!runtime.join("data/logs").exists());
}

#[test]
fn configurable_install_layout_is_reported_without_creating_it() {
    let fixture = Fixture::new();
    let install = fixture.0.join("install 中文");
    let output = command(Path::new(env!("CARGO_BIN_EXE_her-cli")))
        .args(["install-root", "layout", "--install-root"])
        .arg(&install)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let layout: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    for (field, relative) in [
        ("installRoot", ""),
        ("updater", "herupdate.exe"),
        ("current", "current"),
        ("releases", "releases"),
        ("dependencies", "deps"),
        ("snowLuma", "deps/snowluma"),
        ("dsh", "deps/dsh"),
        ("relay", "deps/relay"),
        ("runtime", "runtime"),
        ("dshHome", "runtime/user/dsh"),
        ("dshWork", "runtime/dsh/work"),
        ("logs", "runtime/data/logs"),
        ("backups", "backups"),
    ] {
        assert_eq!(
            Path::new(layout[field].as_str().unwrap()),
            install.join(relative)
        );
    }
    let via_env = command(Path::new(env!("CARGO_BIN_EXE_her-cli")))
        .env("HER_INSTALL_ROOT", &install)
        .args(["install-root", "layout"])
        .output()
        .unwrap();
    assert!(via_env.status.success(), "{via_env:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&via_env.stdout).unwrap(),
        layout
    );
    assert!(!install.exists());
}

#[test]
fn resident_preflight_accepts_installed_image_without_accessing_runtime() {
    let fixture = Fixture::new();
    let install = fixture.0.join("production");
    let release = install.join("releases/test");
    std::fs::create_dir_all(&release).unwrap();
    let resident = release.join(if cfg!(windows) { "her.exe" } else { "her" });
    std::fs::copy(env!("CARGO_BIN_EXE_her"), &resident).unwrap();
    let runtime = install.join("runtime-not-created");
    let output = command(Path::new(env!("CARGO_BIN_EXE_her-cli")))
        .env("HER_INSTALL_ROOT", &install)
        .args(["install-root", "check-supervisor", "--runtime-root"])
        .arg(&runtime)
        .arg("--executable")
        .arg(&resident)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!runtime.exists());
}

#[test]
fn script_helpers_refuse_before_allocating_runtime_roots() {
    let fixture = Fixture::new();
    let install = fixture.0.join("production");
    std::fs::create_dir(&install).unwrap();
    std::fs::write(install.join("sentinel"), "untouched").unwrap();
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/lifecycle");
    let python = r#"import os, runpy, subprocess, sys
run = subprocess.run
def hidden(*args, **kwargs):
    if os.name == 'nt': kwargs.setdefault('creationflags', subprocess.CREATE_NO_WINDOW)
    return run(*args, **kwargs)
subprocess.run = hidden
sys.path.insert(0, os.path.dirname(sys.argv[1]))
fixture = runpy.run_path(sys.argv[1])
with fixture['TemporaryDirectory'](prefix='her-guard-fixture-'):
    pass
"#;
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut runners = vec![(
        python_program(),
        vec![
            "-c".to_string(),
            python.to_string(),
            scripts
                .join("fixture_paths.py")
                .to_string_lossy()
                .into_owned(),
        ],
    )];
    #[cfg(windows)]
    runners.push((
        "powershell.exe",
        vec![
            "-NoProfile".into(),
            "-File".into(),
            scripts
                .join("test-external-path.ps1")
                .to_string_lossy()
                .into_owned(),
        ],
    ));
    for (program, args) in runners {
        let output = command(Path::new(program))
            .args(args)
            .env("HER_TEST_CLI", env!("CARGO_BIN_EXE_her-cli"))
            .env("HER_INSTALL_ROOT", &install)
            .env("TEMP", &install)
            .env("TMP", &install)
            .env("TMPDIR", &install)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "helper allocated a production runtime: {output:?}"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("development runtime root is under the production install root"),
            "{output:?}"
        );
        assert_eq!(
            std::fs::read_to_string(install.join("sentinel")).unwrap(),
            "untouched"
        );
        assert_eq!(std::fs::read_dir(&install).unwrap().count(), 1);
    }
}

#[cfg(windows)]
#[test]
fn supervisor_checks_the_guard_before_creating_runtime_logs() {
    let fixture = Fixture::new();
    let install = fixture.0.join("production");
    let runtime = install.join("runtime");
    for dir in ["config", "data", "resources"] {
        std::fs::create_dir_all(runtime.join(dir)).unwrap();
    }
    let output = command(Path::new(env!("CARGO_BIN_EXE_her")))
        .args(["supervise", "--runtime-root"])
        .arg(&runtime)
        .env("HER_INSTALL_ROOT", &install)
        .output()
        .unwrap();
    refused(
        output,
        "supervisor executable must live under the install root's releases",
    );
    assert!(
        !runtime.join("data/logs").exists(),
        "supervisor wrote production logs before the guard"
    );
}

#[test]
fn development_guard_normalizes_paths_and_keeps_siblings_separate() {
    let fixture = Fixture::new();
    let install = fixture.0.join("Production");
    let check = |runtime: &Path| {
        command(Path::new(env!("CARGO_BIN_EXE_her-cli")))
            .env("HER_INSTALL_ROOT", &install)
            .args(["install-root", "check-development", "--runtime-root"])
            .arg(runtime)
            .output()
            .unwrap()
    };
    for path in [
        install.clone(),
        install.join("runtime/new"),
        install.join("unused/../runtime"),
    ] {
        refused(
            check(&path),
            "development runtime root is under the production install root",
        );
    }
    #[cfg(windows)]
    for path in [
        fixture.0.join("pRoDuCtIoN/runtime"),
        PathBuf::from(format!(r"\\?\{}\runtime", install.display())),
    ] {
        refused(
            check(&path),
            "development runtime root is under the production install root",
        );
    }
    for path in [
        fixture.0.join("Production-dev/runtime"),
        install.join("../development/runtime"),
    ] {
        let output = check(&path);
        assert!(output.status.success(), "{output:?}");
    }
    assert!(!install.exists());
    std::fs::create_dir(&install).unwrap();
    let alias = fixture.0.join("alias");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&install, &alias).unwrap();
    #[cfg(windows)]
    {
        let output = command(Path::new("cmd.exe"))
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&alias)
            .arg(&install)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    refused(
        check(&alias.join("runtime/new")),
        "development runtime root is under the production install root",
    );
    assert!(!install.join("runtime").exists());
}

#[test]
fn installed_and_development_supervisors_can_own_their_selected_runtime() {
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};
    struct Reap(Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let fixture = Fixture::new();
    let install = fixture.0.join("production");
    let release = install.join("releases/v-fixture");
    std::fs::create_dir_all(&release).unwrap();
    let installed_her = release.join(if cfg!(windows) { "her.exe" } else { "her" });
    let installed_cli = release.join(if cfg!(windows) {
        "her-cli.exe"
    } else {
        "her-cli"
    });
    std::fs::copy(env!("CARGO_BIN_EXE_her"), &installed_her).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_her-cli"), &installed_cli).unwrap();
    for (name, image, cli, runtime) in [
        (
            "installed",
            installed_her,
            installed_cli,
            install.join("runtime"),
        ),
        (
            "development",
            PathBuf::from(env!("CARGO_BIN_EXE_her")),
            PathBuf::from(env!("CARGO_BIN_EXE_her-cli")),
            fixture.0.join("development-runtime"),
        ),
    ] {
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(runtime.join(dir)).unwrap();
        }
        std::fs::write(runtime.join("config/config.json"), r#"{"consoleToken":"fixture-token","update":{"policy":"off"},"backends":{"mcpRustBridge":true},"rollout":{"rustGroups":[]},"consolePort":31999}"#).unwrap();
        std::fs::write(runtime.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(runtime.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
        let control = |args: &[&str]| {
            command(&cli)
                .env("HER_INSTALL_ROOT", &install)
                .args(args)
                .arg("--runtime-root")
                .arg(&runtime)
                .output()
                .unwrap()
        };
        let stopped = control(&["lifecycle", "set", "stopped", "--confirm"]);
        assert!(stopped.status.success(), "{stopped:?}");
        let log = fixture.0.join(format!("{name}.stderr"));
        let mut cmd = command(&image);
        cmd.args(["supervise", "--install-root"])
            .arg(&install)
            .arg("--runtime-root")
            .arg(&runtime)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap());
        let mut child = Reap(cmd.spawn().unwrap());
        drop(cmd);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "{name}: {}",
                std::fs::read_to_string(&log).unwrap()
            );
            let output = control(&["lifecycle", "status"]);
            assert!(output.status.success(), "{output:?}");
            let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            if status["owners"]["supervisor"]["state"] == "held"
                && status["owners"]["supervisor"]["owner"]["identity"]["pid"] == child.0.id()
            {
                assert_eq!(status["owners"]["live"]["state"], "free");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{name} never took ownership: {status}"
            );
            std::thread::sleep(Duration::from_millis(30));
        }
        if name == "installed" {
            refused(
                command(&cli)
                    .env("HER_INSTALL_ROOT", &install)
                    .args(["install-root", "check-development", "--runtime-root"])
                    .arg(&runtime)
                    .output()
                    .unwrap(),
                "development runtime root is under the production install root",
            );
        }
        let stopped = control(&["lifecycle", "stop-supervisor", "--confirm"]);
        assert!(stopped.status.success(), "{stopped:?}");
        let deadline = Instant::now() + Duration::from_secs(15);
        while child.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "{name} supervisor did not stop");
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

#[test]
fn script_helpers_allow_disposable_roots_and_existing_checks() {
    let fixture = Fixture::new();
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut runners = vec![(
        "node",
        vec![
            "--test".into(),
            repo.join("her/tests/fixtures/fake-world-faults-selfcheck.mjs")
                .to_string_lossy()
                .into_owned(),
        ],
    )];
    #[cfg(windows)]
    for name in ["test-ps-count.ps1", "test-external-path.ps1"] {
        runners.push((
            "powershell.exe",
            vec![
                "-NoProfile".into(),
                "-File".into(),
                repo.join("scripts/lifecycle")
                    .join(name)
                    .to_string_lossy()
                    .into_owned(),
            ],
        ));
    }
    for (program, args) in runners {
        let output = command(Path::new(program))
            .args(&args)
            .env("HER_TEST_CLI", env!("CARGO_BIN_EXE_her-cli"))
            .env("HER_INSTALL_ROOT", fixture.0.join("production-boundary"))
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .unwrap();
        println!(
            "{program} {args:?}: exit {:?}\n{}\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{program} {args:?}: {output:?}");
    }
}

#[cfg(windows)]
#[test]
fn affected_native_script_checks_use_disposable_roots() {
    let fixture = Fixture::new();
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/lifecycle");
    for name in [
        "test-release-timeout.py",
        "test-lifecycle-window-observer.py",
    ] {
        let mut cmd = command(Path::new(python_program()));
        cmd.arg(scripts.join(name));
        if name != "test-lifecycle-window-observer.py" {
            cmd.arg(fixture.0.join(name));
        }
        let output = cmd
            .env("HER_TEST_CLI", env!("CARGO_BIN_EXE_her-cli"))
            .env("HER_INSTALL_ROOT", fixture.0.join("production-boundary"))
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .unwrap();
        println!(
            "{name}: exit {:?}\n{}\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{name}: {output:?}");
    }
}

#[test]
fn default_production_root_is_the_one_production_folder() {
    assert_eq!(
        install_root::DEFAULT_INSTALL_ROOT,
        if cfg!(windows) { "C:/qqbot" } else { "/qqbot" }
    );
}

#[test]
fn production_root_spellings_are_inside_and_siblings_are_outside() {
    let fixture = Fixture::new();
    let root = fixture.0.join("qqbot");
    std::fs::create_dir_all(root.join("runtime")).unwrap();
    let install = install_root::InstallRoot::new(&root).unwrap();
    let text = root.to_str().unwrap().to_string();
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut inside = vec![
        root.join("runtime/data"),
        PathBuf::from(format!("{text}/runtime/../backups")),
    ];
    #[cfg(windows)]
    {
        let back = text.replace('/', "\\");
        inside.push(PathBuf::from(&back).join("runtime"));
        inside.push(PathBuf::from(back.to_uppercase()).join("RUNTIME"));
        inside.push(PathBuf::from(format!(r"\\?\{back}")).join("runtime"));
        inside.push(PathBuf::from(format!("{back}\\")).join("runtime"));
    }
    for path in &inside {
        assert!(install.protects(path).unwrap(), "{path:?} must be inside");
    }
    for path in [
        fixture.0.join("qqbot-rust/runtime"),
        fixture.0.join("qqbot2"),
        PathBuf::from(format!("{text}/../qqbot-rust")),
    ] {
        assert!(
            !install.protects(&path).unwrap(),
            "{path:?} must be outside"
        );
    }
    #[cfg(windows)]
    {
        let back = text.replace('/', "\\");
        assert!(
            install_root::InstallRoot::new(Path::new(&format!(r"\\.\{back}"))).is_err(),
            "device namespace"
        );
    }
}

#[test]
fn installed_runtime_backups_stay_inside_the_root() {
    let fixture = Fixture::new();
    let root = fixture.0.join("qqbot");
    let runtime = root.join("runtime");
    let install = install_root::InstallRoot::new(&root).unwrap();
    assert_eq!(
        install
            .backup_destination(&runtime, Path::new("backups"))
            .unwrap(),
        root.join("backups")
    );
    assert_eq!(
        install
            .backup_destination(&runtime, Path::new("archive/daily"))
            .unwrap(),
        root.join("archive/daily")
    );
    for escaping in ["../elsewhere", "backups/../../elsewhere"] {
        assert!(
            install
                .backup_destination(&runtime, Path::new(escaping))
                .is_err(),
            "{escaping}"
        );
    }
    #[cfg(windows)]
    assert!(
        install
            .backup_destination(&runtime, Path::new(r"\elsewhere"))
            .is_err(),
        "root-relative"
    );
    for area in ["releases/v1", "deps", "runtime/backups"] {
        assert!(
            install
                .backup_destination(&runtime, Path::new(area))
                .is_err(),
            "{area}"
        );
    }
    // An absolute destination is the administrator's explicit choice and stays supported.
    let external = fixture.0.join("share");
    assert_eq!(
        install.backup_destination(&runtime, &external).unwrap(),
        external
    );
    // A runtime outside the root (a development or standalone runtime) keeps runtime-relative backups, `..` included.
    let outside = fixture.0.join("qqbot-rust/runtime");
    assert_eq!(
        install
            .backup_destination(&outside, Path::new("backups"))
            .unwrap(),
        outside.join("backups")
    );
    assert_eq!(
        install
            .backup_destination(&outside, Path::new("../b"))
            .unwrap(),
        fixture.0.join("qqbot-rust/b")
    );
}

/// True when `line` carries `// layout-literal: <reason>` as a real comment (an even number of
/// unescaped quotes before it) with a non-blank reason.
fn has_layout_marker(line: &str) -> bool {
    const MARKER: &str = "// layout-literal:";
    line.match_indices(MARKER).any(|(at, _)| {
        let quotes = line[..at].replace("\\\"", "").matches('"').count();
        quotes.is_multiple_of(2) && !line[at + MARKER.len()..].trim().is_empty()
    })
}

/// Lines of `text` that spell a production path: the root, the retired `qqbot-rust` folder or a
/// profile `.dsh` folder. A line with a `// layout-literal: <reason>` comment keeps one as test data.
fn production_path_literals(text: &str) -> Vec<usize> {
    let mut lines = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if has_layout_marker(line) {
            continue;
        }
        let mut spelled = line.to_ascii_lowercase().replace('\\', "/");
        while spelled.contains("//") {
            spelled = spelled.replace("//", "/");
        }
        if [
            "c:/qqbot",
            "qqbot-rust",
            "legacy_path!",
            "join(\".dsh\")",
            "/.dsh\"",
            "\".dsh/",
            "\".dsh\"",
        ]
        .iter()
        .any(|n| spelled.contains(n))
        {
            lines.push(index + 1);
        }
    }
    lines
}

/// Findings (`path:line`) in every `.rs` file under `folders`, except the layout module itself.
fn production_path_findings(folders: Vec<PathBuf>, layout_module: &Path) -> Vec<String> {
    let mut findings = Vec::new();
    let mut folders = folders;
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            if path.extension().is_none_or(|e| e != "rs") || path == layout_module {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for line in production_path_literals(&text) {
                findings.push(format!("{}:{line}", path.display()));
            }
        }
    }
    findings
}

#[test]
fn production_path_scanner_flags_unmarked_spellings_and_skips_marked_ones() {
    let text = [
        r#"const A: &str = "C:/qqbot/data";"#,
        r#"const B: &str = "C:/qqbot/data"; // layout-literal: expected value"#,
        r#"const C: &str = "c:\\QQBOT\\state";"#,
        r#"let d = base.join("qqbot-rust");"#,
        r#"let e = home.join(".dsh");"#,
        r#"let f = home.join(".dsh"); // layout-literal: expected value"#,
        r#"let g = crate::legacy_path!("data");"#,
        r#"let h = "C:\\\\qqbot";"#,
        r#"let i = "C:/qqbot/data"; // layout-literal:"#,
        r#"let j = "C:/qqbot/data"; // layout-literal:    "#,
        r#"let k = "C:/qqbot/layout-literal: x";"#,
        r#"let l = "C:/qqbot // layout-literal: x";"#,
        r#"let m = format!("{home}/.dsh");"#,
        r#"let n = format!("{home}/.dsh"); // layout-literal: expected value"#,
        r#"let o = PathBuf::from(".dsh/config");"#,
        r#"let p = PathBuf::from("D:/people/alice/.dsh");"#,
    ]
    .join("\n");
    assert_eq!(
        production_path_literals(&text),
        vec![1, 3, 4, 5, 7, 8, 9, 10, 11, 12, 13, 15, 16]
    );
}

#[test]
fn production_path_scan_exempts_only_the_layout_module_file() {
    let fixture = Fixture::new();
    let src = fixture.0.join("src");
    std::fs::create_dir_all(src.join("nested")).unwrap();
    let spelling = "const A: &str = \"C:/qqbot/data\";\n";
    let layout_module = src.join("install_root.rs");
    std::fs::write(&layout_module, spelling).unwrap();
    std::fs::write(src.join("nested").join("install_root.rs"), spelling).unwrap();
    std::fs::write(src.join("other.rs"), spelling).unwrap();
    std::fs::write(src.join("notes.txt"), spelling).unwrap();
    let mut findings = production_path_findings(vec![src.clone()], &layout_module);
    findings.sort();
    assert_eq!(
        findings,
        vec![
            format!("{}:1", src.join("nested").join("install_root.rs").display()),
            format!("{}:1", src.join("other.rs").display()),
        ]
    );
}

/// One production root (#66): production path spellings live only in the layout module. A line may
/// keep one as sanitizer or test data by carrying `// layout-literal: <reason>`.
#[test]
fn production_path_literals_live_only_in_the_layout_module() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let findings = production_path_findings(
        vec![manifest.join("src"), manifest.join("../her-memory/src")],
        &manifest.join("src").join("install_root.rs"),
    );
    assert!(
        findings.is_empty(),
        "production path literals outside src/install_root.rs: {findings:#?}"
    );
}

#[test]
fn fixture_drop_unwind_child() {
    if std::env::var_os("HER_129_UNWIND_CHILD").is_none() {
        return;
    }
    let _held: Option<std::fs::File>;
    let fixture = Fixture::new();
    if let Ok(marker) = std::env::var("HER_129_FIXTURE_PATH_FILE") {
        let _ = std::fs::write(marker, fixture.0.to_string_lossy().as_bytes());
    }
    let ro_dir = fixture.0.join("ro-dir");
    std::fs::create_dir_all(&ro_dir).unwrap();
    let locked = ro_dir.join("locked.log");
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        _held = Some(
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .share_mode(0)
                .open(&locked)
                .unwrap(),
        );
    }
    #[cfg(not(windows))]
    {
        _held = Some(std::fs::File::create(&locked).unwrap());
    }
    let mut ro_file_perms = std::fs::metadata(&locked).unwrap().permissions();
    ro_file_perms.set_readonly(true);
    let _ = std::fs::set_permissions(&locked, ro_file_perms);
    let mut ro_dir_perms = std::fs::metadata(&ro_dir).unwrap().permissions();
    ro_dir_perms.set_readonly(true);
    let _ = std::fs::set_permissions(&ro_dir, ro_dir_perms);
    panic!("simulated test failure while fixture is live");
}

#[test]
fn fixture_drop_during_unwind_does_not_abort() {
    let marker_root = Fixture::new();
    let marker = marker_root.0.join("child-fixture-path.txt");
    let output = command(&std::env::current_exe().unwrap())
        .args(["--exact", "fixture_drop_unwind_child", "--nocapture"])
        .env("HER_129_UNWIND_CHILD", "1")
        .env("HER_129_FIXTURE_PATH_FILE", &marker)
        .output()
        .unwrap();
    if let Ok(child_path_text) = std::fs::read_to_string(&marker) {
        let child_path = PathBuf::from(child_path_text.trim());
        if child_path.exists() {
            clear_readonly_recursive(&child_path);
            let _ = std::fs::remove_dir_all(&child_path);
        }
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(101),
        "expected clean Rust test failure (exit 101, not STATUS_STACK_BUFFER_OVERRUN abort): status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    assert!(
        stdout.contains("simulated test failure while fixture is live")
            || stderr.contains("simulated test failure while fixture is live"),
        "expected unwinding panic message in child output:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn fixture_drop_clears_readonly_and_does_not_panic_when_locked() {
    let ro_fixture = Fixture::new();
    let ro_path = ro_fixture.0.clone();
    let ro_dir = ro_path.join("ro-dir");
    std::fs::create_dir_all(&ro_dir).unwrap();
    let ro_file = ro_dir.join("ro.txt");
    std::fs::write(&ro_file, "readonly").unwrap();
    for target in [&ro_file, &ro_dir] {
        let mut perms = std::fs::metadata(target).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(target, perms).unwrap();
    }
    let ro_drop = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(ro_fixture)));
    assert!(ro_drop.is_ok(), "Fixture::drop panicked on readonly tree");
    assert!(!ro_path.exists(), "Fixture::drop left readonly tree behind");

    let locked_fixture = Fixture::new();
    let locked_path = locked_fixture.0.clone();
    let locked_file = locked_path.join("locked.log");
    #[cfg(windows)]
    let held = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .open(&locked_file)
            .unwrap()
    };
    #[cfg(not(windows))]
    let held = std::fs::File::create(&locked_file).unwrap();
    let locked_drop =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(locked_fixture)));
    assert!(
        locked_drop.is_ok(),
        "Fixture::drop panicked when file was locked"
    );
    drop(held);
    let _ = std::fs::remove_dir_all(&locked_path);
}

#[test]
fn fixture_new_allocates_distinct_directories_across_threads() {
    let handles: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(|| (0..4).map(|_| Fixture::new().0.clone()).collect::<Vec<_>>())
        })
        .collect();
    let mut unique = std::collections::HashSet::new();
    for handle in handles {
        for path in handle.join().unwrap() {
            assert!(
                unique.insert(path.clone()),
                "duplicate fixture path: {path:?}"
            );
        }
    }
    assert_eq!(unique.len(), 32);
}
