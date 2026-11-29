//! Seam 1: pinned dependency versions through the real supervisor/CLI, disposable fake
//! dependency programs and a loopback fake feed. No real npm registry or DSH is contacted.
use support::install_root;
#[path = "../src/process_identity.rs"]
mod process_identity;
mod support;

use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SNOW_VERSION: &str = "1.14.22";

fn hidden(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    crate::support::hide_window(&mut command);
    command.env_remove("HER_RUNTIME_ROOT");
    command
}

struct Owned {
    child: Child,
    identity: process_identity::ProcessIdentity,
}
impl Owned {
    fn new(child: Child) -> Self {
        let identity = process_identity::identity_of(child.id()).unwrap().unwrap();
        Self { child, identity }
    }
}
impl Drop for Owned {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let outcome = process_identity::kill_verified(&self.identity);
            assert!(
                matches!(
                    outcome,
                    process_identity::KillOutcome::Killed | process_identity::KillOutcome::Gone
                ),
                "{outcome:?}; expected={:?}; observed={:?}",
                self.identity,
                process_identity::identity_of(self.identity.pid)
            );
            let _ = self.child.wait();
        }
    }
}

fn which(name: &str) -> PathBuf {
    let output = hidden(if cfg!(windows) { "where.exe" } else { "which" })
        .arg(name)
        .output()
        .unwrap();
    assert!(output.status.success(), "{name} fixture prerequisite");
    PathBuf::from(
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .trim(),
    )
}

/// SnowLuma fake: a OneBot status endpoint verifying the SnowLuma preload hook env.
const FAKE: &str = r#"
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
const cfg=JSON.parse(fs.readFileSync(new URL('./fixture.json',import.meta.url)));
if(process.env.SNOWLUMA_HOOK_AUTOLOAD!=='1') throw Error('missing SnowLuma hook');
const server=http.createServer((req,res)=>{
 let request='';req.on('data',chunk=>request+=chunk);
 req.on('end',()=>{
  const body=JSON.stringify({status:'ok',retcode:0,data:{online:true,good:true}});
  res.writeHead(200,{'Content-Length':Buffer.byteLength(body),'Connection':'close'});res.end(body);
 });
});
server.listen(cfg.port,'127.0.0.1',()=>{
 fs.mkdirSync(cfg.record,{recursive:true});
 fs.writeFileSync(path.join(cfg.record,process.pid+'.json'),JSON.stringify({pid:process.pid,cwd:process.cwd(),script:process.argv[1],args:process.argv.slice(2)}));
});
setTimeout(()=>server.close(()=>process.exit(0)),300000).unref();
"#;

struct Fixture {
    root: PathBuf,
    custody: crate::support::ports::PortCustody,
    config: Value,
    supervisor: Option<Owned>,
    console: Option<Owned>,
}

impl Fixture {
    fn new() -> Self {
        let root = install_root::development_root(std::env::temp_dir().join(format!(
            "her-pins-中文 it's {}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
        for dir in ["config", "data/lifecycle", "resources", "snow", "deps"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let mut custody = crate::support::ports::PortCustody::new();
        let [snow_port] = custody.reserve_many();
        let system_node = which("node");
        let exe = if cfg!(windows) { "node.exe" } else { "node" };
        std::fs::copy(&system_node, root.join("snow").join(exe)).unwrap();
        std::fs::write(root.join("snow/index.mjs"), FAKE).unwrap();
        std::fs::write(
            root.join("snow/fixture.json"),
            json!({"port":snow_port,"record":root.join("records/snow")}).to_string(),
        )
        .unwrap();
        let config = json!({"consoleToken":"fixture-console","consolePort":0,"snowluma":{"accessToken":"fixture-snow"},
            "backends":{"mcpRustBridge":false},"rollout":{"rustGroups":[]},
            "dependencies":{
                "directory":root.join("deps"),
                "snowluma":{"version":SNOW_VERSION,"program":root.join("snow").join(exe),"script":root.join("snow/index.mjs"),"workingDirectory":root.join("snow")}},
            "tasks":{"watchdog":{"enabled":false},"memory-digest":{"enabled":false},"memory-digest-check":{"enabled":false},"backup":{"enabled":false}}});
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            json!({"onebot":format!("http://127.0.0.1:{snow_port}"),"model":"http://127.0.0.1:1"})
                .to_string(),
        )
        .unwrap();
        let fixture = Self {
            root,
            custody,
            config,
            supervisor: None,
            console: None,
        };
        fixture.save();
        fixture
    }

    fn save(&self) {
        std::fs::write(
            self.root.join("config/config.json"),
            self.config.to_string(),
        )
        .unwrap();
    }

    fn spawn_her(&self, args: &[&str]) -> Owned {
        Owned::new(
            hidden(env!("CARGO_BIN_EXE_her"))
                .args(args)
                .arg("--runtime-root")
                .arg(&self.root)
                .stdout(Stdio::from(
                    std::fs::File::create(self.root.join(format!("{}.out", args[0]))).unwrap(),
                ))
                .stderr(Stdio::from(
                    std::fs::File::create(self.root.join(format!("{}.err", args[0]))).unwrap(),
                ))
                .spawn()
                .unwrap(),
        )
    }

    fn start(&mut self) {
        if self.console.is_none() {
            let root = self.root.clone();
            let mut config = self.config.clone();
            let (child, port) =
                crate::support::ports::start_console(Duration::from_secs(20), |port| {
                    config["consolePort"] = json!(port);
                    std::fs::write(root.join("config/config.json"), config.to_string()).unwrap();
                    hidden(env!("CARGO_BIN_EXE_her"))
                        .args(["--console-serve", "--console-port", &port.to_string()])
                        .arg("--runtime-root")
                        .arg(&root)
                        .stdout(Stdio::from(
                            std::fs::File::create(root.join("--console-serve.out")).unwrap(),
                        ))
                        .stderr(Stdio::from(
                            std::fs::File::create(root.join("--console-serve.err")).unwrap(),
                        ))
                        .spawn()
                        .unwrap()
                });
            self.config["consolePort"] = json!(port);
            self.console = Some(Owned::new(child));
        }
        // Release SnowLuma held port right before `supervise` spawns it.
        self.custody.release_all();
        self.supervisor = Some(self.spawn_her(&["supervise"]));
    }

    fn health(&self, wait: &str) -> (i32, Value) {
        let output = hidden(env!("CARGO_BIN_EXE_her-cli"))
            .args([
                "lifecycle",
                "assert-running",
                "--wait",
                wait,
                "--runtime-root",
            ])
            .arg(&self.root)
            .output()
            .unwrap();
        (
            output.status.code().unwrap(),
            serde_json::from_slice(&output.stdout).unwrap_or(Value::Null),
        )
    }

    fn healthy(&self) -> Value {
        let (code, verdict) = self.health("30s");
        assert_eq!(
            code,
            0,
            "health={verdict} states={} supervisor={}",
            self.states(),
            self.supervisor_err()
        );
        verdict
    }

    fn supervisor_err(&self) -> String {
        std::fs::read_to_string(self.root.join("supervise.err")).unwrap_or_default()
    }

    fn states(&self) -> Value {
        std::fs::read(self.root.join("data/lifecycle/dependencies.json"))
            .ok()
            .and_then(|s| serde_json::from_slice(&s).ok())
            .unwrap_or(json!({}))
    }

    fn wait(&self, predicate: impl Fn() -> bool) {
        self.wait_for(Duration::from_secs(60), predicate);
    }

    fn wait_for(&self, timeout: Duration, predicate: impl Fn() -> bool) {
        crate::support::wait::assert_eventually(
            timeout,
            Duration::from_millis(25),
            predicate,
            || {
                format!(
                    "fixture wait expired; states={} supervisor={}",
                    self.states(),
                    self.supervisor_err()
                )
            },
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.supervisor.take();
        self.console.take();
        let Ok(identity) = serde_json::from_value::<process_identity::ProcessIdentity>(
            self.states()["snowluma"]["identity"].clone(),
        ) else {
            let _ = std::fs::remove_dir_all(&self.root);
            return;
        };
        if !matches!(
            process_identity::check_identity(&identity),
            process_identity::Liveness::Gone | process_identity::Liveness::Mismatch(_)
        ) {
            let outcome = process_identity::kill_verified(&identity);
            assert!(
                matches!(
                    outcome,
                    process_identity::KillOutcome::Killed | process_identity::KillOutcome::Gone
                ),
                "cleanup snowluma: {outcome:?}"
            );
            let deadline = Instant::now() + Duration::from_secs(10);
            while !matches!(
                process_identity::check_identity(&identity),
                process_identity::Liveness::Gone | process_identity::Liveness::Mismatch(_)
            ) {
                assert!(Instant::now() < deadline, "pinned snowluma did not exit");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn health_check_reports_the_pinned_versions_from_config() {
    let mut fixture = Fixture::new();
    let (code, verdict) = fixture.health("0");
    assert_eq!(code, 1, "{verdict}");
    assert_eq!(
        verdict["parts"]["snowluma"]["pinnedVersion"], SNOW_VERSION,
        "{verdict}"
    );
    assert!(verdict["parts"].get("dsh").is_none(), "{verdict}");

    // A range or tag is not a pin: the part fails and names the problem.
    fixture.config["dependencies"]["snowluma"]["version"] = json!("^1.14.0");
    fixture.save();
    let (code, verdict) = fixture.health("0");
    assert_eq!(code, 1, "{verdict}");
    assert_eq!(verdict["parts"]["snowluma"]["verdict"], "fail", "{verdict}");
    assert!(
        verdict["parts"]["snowluma"]["reason"]
            .as_str()
            .unwrap()
            .contains("pinned SnowLuma version"),
        "{verdict}"
    );

    fixture.config["dependencies"]["snowluma"]
        .as_object_mut()
        .unwrap()
        .remove("version");
    fixture.save();
    let (code, verdict) = fixture.health("0");
    assert_eq!(code, 1, "{verdict}");
    assert!(
        verdict["parts"]["snowluma"]["pinnedVersion"].is_null(),
        "{verdict}"
    );
}

#[test]
fn supervisor_starts_snowluma_at_pinned_version_and_adopts_on_restart() {
    let mut fixture = Fixture::new();
    fixture.start();
    let verdict = fixture.healthy();
    assert_eq!(verdict["parts"]["snowluma"]["pinnedVersion"], SNOW_VERSION);
    assert!(verdict["parts"].get("dsh").is_none(), "{verdict}");
    fixture.wait(|| fixture.states()["snowluma"]["state"] == "started");
    let first = fixture.states()["snowluma"]["identity"].clone();

    fixture.supervisor.take();
    std::fs::remove_file(fixture.root.join("data/lifecycle/dependencies.json")).unwrap();
    fixture.start();
    fixture.healthy();
    fixture.wait(|| fixture.states()["snowluma"]["state"] == "adopted");
    assert_eq!(fixture.states()["snowluma"]["identity"], first);
}

#[test]
fn pins_reject_numeric_prerelease_identifiers_with_leading_zeros() {
    let mut fixture = Fixture::new();
    for version in ["1.2.3-01", "1.2.3-rc.01"] {
        fixture.config["dependencies"]["snowluma"]["version"] = json!(version);
        fixture.save();
        let (_, health) = fixture.health("0");
        assert!(
            health["parts"]["snowluma"]["pinnedVersion"].is_null(),
            "{health}"
        );
        assert!(
            health["parts"]["snowluma"]["reason"]
                .as_str()
                .unwrap()
                .contains("pinned SnowLuma version"),
            "{health}"
        );
    }
    for version in ["1.2.3-0", "1.2.3-01alpha", SNOW_VERSION] {
        fixture.config["dependencies"]["snowluma"]["version"] = json!(version);
        fixture.save();
        let (_, health) = fixture.health("0");
        assert_eq!(health["parts"]["snowluma"]["pinnedVersion"], version);
    }
}
