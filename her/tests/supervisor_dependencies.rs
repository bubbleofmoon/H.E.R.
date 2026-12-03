//! Seam 1: real supervisor/CLI and disposable fake dependency programs.
use support::install_root;
#[path = "../src/process_identity.rs"]
mod process_identity;
mod support;

use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn hidden(program: impl AsRef<std::ffi::OsStr>) -> Command {
    crate::support::ports::release_held(); // every child starts here: free the fixture's held ports first
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command.env_remove("HER_RUNTIME_ROOT");
    command
}

struct Owned {
    child: Child,
    identity: process_identity::ProcessIdentity,
}
impl Owned {
    fn new(mut child: Child) -> Self {
        let inherited_image = process_identity::current_identity().unwrap().exe;
        let deadline = Instant::now() + Duration::from_secs(5);
        let identity = loop {
            if let Some(found) = process_identity::identity_of(child.id()).unwrap() {
                // Linux can briefly expose the forked harness image after spawn returns.
                // Pin cleanup only after the native child has completed its exec transition.
                if found.exe != inherited_image {
                    break found;
                }
            }
            assert!(
                child.try_wait().unwrap().is_none(),
                "fixture child exited before exec identity was recorded"
            );
            assert!(
                Instant::now() < deadline,
                "fixture child did not complete exec"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        Self { child, identity }
    }
    fn stop(&mut self) {
        if self.child.try_wait().unwrap().is_some() {
            return;
        }
        let mut outcome = process_identity::kill_verified(&self.identity);
        if matches!(outcome, process_identity::KillOutcome::Unknown(_)) {
            let exit_deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < exit_deadline {
                if self.child.try_wait().unwrap().is_some() {
                    outcome = process_identity::KillOutcome::Gone;
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(
            matches!(
                outcome,
                process_identity::KillOutcome::Killed | process_identity::KillOutcome::Gone
            ),
            "{outcome:?}; expected={:?}; current={:?}",
            self.identity,
            process_identity::identity_of(self.child.id())
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.child.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "owned child did not exit: {:?}",
                self.identity
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
impl Drop for Owned {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            self.stop();
        }
    }
}

struct Fixture {
    root: PathBuf,
    custody: std::sync::Mutex<crate::support::ports::PortCustody>,
    supervisor: Option<Owned>,
    console: Option<Owned>,
    config: Value,
    ports: [u16; 3],
    voice_port: u16,
    image: PathBuf,
    cli: PathBuf,
    install_root: Option<PathBuf>,
}
impl Fixture {
    fn new() -> Self {
        #[cfg(windows)]
        disable_debug_privilege();
        let root = install_root::development_root(std::env::temp_dir().join(format!(
                "her-deps-中文 it's {}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )));
        for dir in ["config", "data/lifecycle", "resources", "snow"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let mut custody = crate::support::ports::PortCustody::new();
        let ports = [custody.reserve(), 0, 0];
        let node = hidden(if cfg!(windows) { "where.exe" } else { "which" })
            .arg("node")
            .output()
            .unwrap();
        assert!(node.status.success(), "Node fixture prerequisite");
        let node = PathBuf::from(
            String::from_utf8(node.stdout)
                .unwrap()
                .lines()
                .next()
                .unwrap()
                .trim(),
        );
        std::fs::copy(
            &node,
            root.join(if cfg!(windows) {
                "snow/node.exe"
            } else {
                "snow/node"
            }),
        )
        .unwrap();
        let script = r#"
import http from 'node:http';
import fs from 'node:fs';
const cfg=JSON.parse(fs.readFileSync(new URL('./fixture.json',import.meta.url)));
if(process.env.SNOWLUMA_HOOK_AUTOLOAD!=='1') throw Error('missing SnowLuma hook');
const server=http.createServer((req,res)=>{
 let request='';req.on('data',chunk=>request+=chunk);
 req.on('end',()=>{
  console.log(req.method+' '+req.url);
  if(req.url.includes('send_private_msg')) {
   if(fs.existsSync(new URL('./reject-alert',import.meta.url))) {
    fs.appendFileSync(new URL('./alert-refusals',import.meta.url),'refused\n');
    res.writeHead(401,{'Content-Length':0,'Connection':'close'});res.end();return;
   }
   fs.appendFileSync(new URL('./alerts',import.meta.url),request+'\n');
   if(fs.existsSync(new URL('./lose-alert-reply',import.meta.url))) {req.socket.destroy();return;}
  }
  const body=JSON.stringify({status:'ok',retcode:0,data:{online:true,good:true}});
  res.writeHead(200,{'Content-Length':Buffer.byteLength(body),'Connection':'close'});res.end(body);
 });
});
fs.writeFileSync(new URL('./booting',import.meta.url),String(process.pid));
console.log('BIRTH '+process.pid);
const attempts=new URL('./attempts',import.meta.url);
const first=!fs.existsSync(attempts);
fs.appendFileSync(attempts,process.pid+'\n');
if(cfg.failFirst && first) process.exit(17);
let hung=false;
const control=setInterval(()=>{
 if(fs.existsSync(new URL('./exit',import.meta.url))) process.exit(18);
 if(fs.existsSync(new URL('./hang',import.meta.url)) && !hung){
  hung=true;control.ref();server.close(()=>fs.writeFileSync(new URL('./hung',import.meta.url),'closed'));
 } else if(!fs.existsSync(new URL('./hang',import.meta.url)) && hung){
  hung=false;server.listen(cfg.port,'127.0.0.1');control.unref();
 }
},25);control.unref();
setTimeout(()=>server.listen(cfg.port,'127.0.0.1',()=>fs.appendFileSync(new URL('./starts',import.meta.url),process.pid+'\n')),cfg.delay||0);
setTimeout(()=>server.close(()=>process.exit(0)),300000).unref();
"#;
        std::fs::write(root.join("snow/index.mjs"), script).unwrap();
        std::fs::write(
            root.join("snow/fixture.json"),
            json!({"port":ports[0]}).to_string(),
        )
        .unwrap();
        let config = json!({"consoleToken":"fixture-console","update":{"policy":"off"},"consolePort":ports[2],"snowluma":{"accessToken":"fixture-snow"},
            "backends":{"mcpRustBridge":false},"rollout":{"rustGroups":[]},
            "dependencies":{
                "snowluma":{"program":root.join(if cfg!(windows) {"snow/node.exe"} else {"snow/node"}),"script":root.join("snow/index.mjs"),"workingDirectory":root.join("snow")}},
            "tasks":{"watchdog":{"enabled":false},"memory-digest":{"enabled":false},"memory-digest-check":{"enabled":false},"backup":{"enabled":false}}});
        std::fs::write(root.join("config/config.json"), config.to_string()).unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            json!({"onebot":format!("http://127.0.0.1:{}",ports[0]),"model":"http://127.0.0.1:1"})
                .to_string(),
        )
        .unwrap();
        let fixture = Self {
            root,
            custody: std::sync::Mutex::new(custody),
            supervisor: None,
            console: None,
            config,
            ports,
            voice_port: 0,
            image: PathBuf::from(env!("CARGO_BIN_EXE_her")),
            cli: PathBuf::from(env!("CARGO_BIN_EXE_her-cli")),
            install_root: None,
        };
        // A real host task (or Linux's unsupported native scheduler) can raise
        // an unrelated startup notice. Give every replacement the same matching
        // file task without filtering any sends out of the outage assertions.
        let task = fixture
            .command(&fixture.cli)
            .arg("install")
            .output()
            .unwrap();
        assert!(task.status.success(), "fixture scheduler: {task:?}");
        fixture
    }
    fn relay(&mut self, mode: &str) -> PathBuf {
        let folder = self.root.join("deps/relay/8.0.36");
        std::fs::create_dir_all(folder.join("auth")).unwrap();
        let program = folder.join(if cfg!(windows) { "relay.exe" } else { "relay" });
        std::fs::copy(
            self.config["dependencies"]["snowluma"]["program"]
                .as_str()
                .unwrap(),
            &program,
        )
        .unwrap();
        std::fs::write(folder.join("index.mjs"), include_str!("fixtures/relay.mjs")).unwrap();
        std::fs::write(folder.join("client-key"), "synthetic-relay-secret-80").unwrap();
        std::fs::write(folder.join("auth/login.json"), "synthetic-private-login").unwrap();
        std::fs::write(folder.join("mode"), mode).unwrap();
        if mode == "scripted" {
            std::fs::File::create(folder.join("probe-responses")).unwrap();
        }
        let port = self
            .custody
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reserve();
        self.ports[1] = port;
        std::fs::write(
            folder.join("fixture.json"),
            json!({"port":port}).to_string(),
        )
        .unwrap();
        self.config["dependencies"]["directory"] = json!(self.root.join("deps"));
        self.config["dependencies"]["relay"] = json!({
            "program":program, "arguments":[folder.join("index.mjs")],
            "workingDirectory":folder, "version":"8.0.36",
            "loginDirectory":folder.join("auth"), "clientKeyFile":folder.join("client-key")
        });
        std::fs::write(
            self.root.join("config/config.json"),
            self.config.to_string(),
        )
        .unwrap();
        let path = self.root.join("dependencies.json");
        let mut endpoints: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        endpoints["relay"] = json!(format!("http://127.0.0.1:{port}"));
        std::fs::write(path, endpoints.to_string()).unwrap();
        folder
    }
    fn voice(&mut self, mode: &str) -> PathBuf {
        let folder = self.root.join("deps/voice/0.1.0");
        let models = folder.join("models");
        std::fs::create_dir_all(&models).unwrap();
        let program = folder.join(if cfg!(windows) { "voice.exe" } else { "voice" });
        std::fs::copy(
            self.config["dependencies"]["snowluma"]["program"]
                .as_str()
                .unwrap(),
            &program,
        )
        .unwrap();
        std::fs::write(folder.join("index.mjs"), include_str!("fixtures/voice.mjs")).unwrap();
        std::fs::write(folder.join("mode"), mode).unwrap();
        let port = self
            .custody
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reserve();
        self.voice_port = port;
        std::fs::write(
            folder.join("fixture.json"),
            json!({"port": port}).to_string(),
        )
        .unwrap();
        self.config["dependencies"]["directory"] = json!(self.root.join("deps"));
        self.config["dependencies"]["voice"] = json!({
            "program": program,
            "arguments": [folder.join("index.mjs")],
            "workingDirectory": folder,
            "version": "0.1.0",
            "modelDirectory": models
        });
        std::fs::write(
            self.root.join("config/config.json"),
            self.config.to_string(),
        )
        .unwrap();
        let path = self.root.join("dependencies.json");
        let mut endpoints: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        endpoints["voice"] = json!(format!("http://127.0.0.1:{port}"));
        std::fs::write(path, endpoints.to_string()).unwrap();
        folder
    }
    fn command(&self, image: &std::path::Path) -> Command {
        let mut command = hidden(image);
        command
            .env("HER_TASK_SCHEDULER_FILE", self.root.join("scheduler.xml"))
            .env(
                "HER_INSTALL_ROOT",
                self.install_root
                    .clone()
                    .unwrap_or_else(|| self.root.join("install-boundary")),
            );
        #[cfg(feature = "parity-clock")]
        if self.root.join("data/lifecycle/dependency-clock").is_file() {
            command.env("HER_TEST_DEPENDENCY_CLOCK", "1");
        }
        command
    }
    fn spawn_her(&self, args: &[&str]) -> Owned {
        Owned::new(
            self.command(&self.image)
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
    fn start_console(&mut self) {
        let config_path = self.root.join("config/config.json");
        let mut disk_cfg: Value =
            serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        let (child, port) = crate::support::ports::start_console(Duration::from_secs(30), |port| {
            disk_cfg["consolePort"] = json!(port);
            std::fs::write(&config_path, disk_cfg.to_string()).unwrap();
            self.command(&self.image)
                .args([
                    "--console-serve",
                    "--console-port",
                    &port.to_string(),
                    "--runtime-root",
                ])
                .arg(&self.root)
                .stdout(Stdio::from(
                    std::fs::File::create(self.root.join("--console-serve.out")).unwrap(),
                ))
                .stderr(Stdio::from(
                    std::fs::File::create(self.root.join("--console-serve.err")).unwrap(),
                ))
                .spawn()
                .unwrap()
        });
        self.ports[2] = port;
        self.config["consolePort"] = json!(port);
        self.console = Some(Owned::new(child));
    }
    fn start(&mut self) {
        if self.console.is_none() {
            self.start_console();
        }
        self.custody
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .release_all();
        self.supervisor = Some(self.spawn_her(&["supervise"]));
    }
    fn healthy(&self) {
        let output = self
            .command(&self.cli)
            .args([
                "lifecycle",
                "assert-running",
                "--wait",
                "30s",
                "--runtime-root",
            ])
            .arg(&self.root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "health={} states={} supervisor={}",
            String::from_utf8_lossy(&output.stdout),
            self.states(),
            std::fs::read_to_string(self.root.join("supervise.err")).unwrap_or_default()
        );
        // HTTP readiness can precede the manager's post-spawn identity checkpoint.
        self.wait(|| {
            let states = self.states();
            ["snowluma"].iter().all(|name| {
                states[name]["identity"].is_object()
                    && states[name]["healthySince"].is_number()
                    && matches!(states[name]["state"].as_str(), Some("started" | "adopted"))
            })
        });
    }
    fn states(&self) -> Value {
        let path = self.root.join("data/lifecycle/dependencies.json");
        for attempt in 0..20 {
            match std::fs::read(&path) {
                Ok(bytes) => {
                    return serde_json::from_slice(&bytes)
                        .expect("dependency snapshot must be valid JSON")
                }
                Err(error) if attempt == 19 && error.kind() == std::io::ErrorKind::NotFound => {
                    return json!({})
                }
                Err(error) if attempt == 19 => panic!("dependency snapshot unavailable: {error}"),
                // Windows may temporarily refuse opening a leaf being replaced.
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        unreachable!()
    }
    fn release_port(&self, port: u16) {
        if port != 0 {
            self.custody
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .release(port);
        }
    }
    fn dependency(&self, name: &str) -> Owned {
        let port = match name {
            "snowluma" => self.ports[0],
            "relay" => self.ports[1],
            "voice" => self.voice_port,
            _ => 0,
        };
        self.release_port(port);
        let config = &self.config["dependencies"][name];
        let mut command = hidden(config["program"].as_str().unwrap());
        if let Some(arguments) = config["arguments"].as_array() {
            command.args(arguments.iter().map(|arg| arg.as_str().unwrap()));
        } else {
            command.arg(config["script"].as_str().unwrap());
        }
        command
            .current_dir(config["workingDirectory"].as_str().unwrap())
            .env("SNOWLUMA_HOOK_AUTOLOAD", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Owned::new(command.spawn().unwrap())
    }
    fn wait(&self, predicate: impl Fn() -> bool) {
        self.wait_for(
            Duration::from_secs(if cfg!(windows) { 45 } else { 30 }),
            predicate,
        );
    }
    fn wait_for(&self, timeout: Duration, predicate: impl Fn() -> bool) {
        let deadline = Instant::now() + timeout;
        while !predicate() {
            assert!(
                Instant::now() < deadline,
                "fixture wait expired; states={} supervisor={}",
                self.states(),
                std::fs::read_to_string(self.root.join("supervise.err")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    fn relay_health(&self) -> Value {
        let output = self
            .command(&self.cli)
            .args(["lifecycle", "assert-running", "--runtime-root"])
            .arg(&self.root)
            .output()
            .unwrap();
        let verdict: Value = serde_json::from_slice(&output.stdout).unwrap();
        verdict["parts"]["relay"].clone()
    }
    fn health_verdict(&self) -> (i32, Value) {
        let output = self
            .command(&self.cli)
            .args(["lifecycle", "assert-running", "--runtime-root"])
            .arg(&self.root)
            .output()
            .unwrap();
        let verdict: Value = serde_json::from_slice(&output.stdout).unwrap();
        (output.status.code().unwrap(), verdict)
    }
    fn script_relay_probes(
        &self,
        folder: &std::path::Path,
        statuses: &[u16],
        mut after_probe: impl FnMut(usize),
    ) {
        let probes = folder.join("probes");
        self.wait(|| count_lines(&probes) >= 1);
        for (index, status) in statuses.iter().enumerate() {
            reply_to_relay_probe(folder, status);
            // The next request establishes that the prior pass has checkpointed its result.
            self.wait(|| count_lines(&probes) >= index + 2);
            after_probe(index + 1);
        }
    }
    fn relay_refusal_log(&self) -> PathBuf {
        self.root.join("data/logs/dependency-relay.err.log")
    }
    fn enable_alerts(&mut self) {
        self.config["ownerQQ"] = json!(42);
        std::fs::write(
            self.root.join("config/config.json"),
            self.config.to_string(),
        )
        .unwrap();
    }
    fn fake_config(&self, folder: &str, field: &str, value: Value) {
        let path = self.root.join(folder).join("fixture.json");
        let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config[field] = value;
        std::fs::write(path, config.to_string()).unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.supervisor.take();
        self.console.take();
        for name in ["snowluma", "relay", "voice"] {
            if let Ok(identity) = serde_json::from_value::<process_identity::ProcessIdentity>(
                self.states()[name]["identity"].clone(),
            ) {
                if matches!(
                    process_identity::check_identity(&identity),
                    process_identity::Liveness::Gone | process_identity::Liveness::Mismatch(_)
                ) {
                    continue;
                }
                let outcome = process_identity::kill_verified(&identity);
                assert!(
                    matches!(
                        outcome,
                        process_identity::KillOutcome::Killed | process_identity::KillOutcome::Gone
                    ),
                    "cleanup {name}: {outcome:?}"
                );
                let deadline = Instant::now() + Duration::from_secs(10);
                while !matches!(
                    process_identity::check_identity(&identity),
                    process_identity::Liveness::Gone | process_identity::Liveness::Mismatch(_)
                ) {
                    assert!(Instant::now() < deadline, "pinned {name} did not exit");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn count_lines(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .count()
}

fn reply_to_relay_probe(folder: &std::path::Path, response: impl std::fmt::Display) {
    use std::io::Write;
    let mut responses = std::fs::OpenOptions::new()
        .append(true)
        .open(folder.join("probe-responses"))
        .unwrap();
    writeln!(responses, "{response}").unwrap();
}

#[cfg(feature = "parity-clock")]
impl Fixture {
    fn clock(&self, now: i64) {
        // Atomic fixture clock publication, read only by feature-enabled children.
        let path = self.root.join("data/lifecycle/dependency-clock");
        std::fs::write(path.with_extension("tmp"), now.to_string()).unwrap();
        std::fs::rename(path.with_extension("tmp"), path).unwrap();
    }
    fn dependency_pause(&self, point: &str) {
        let path = self.root.join("data/lifecycle/dependency-reconcile-pause");
        std::fs::write(path.with_extension("tmp"), point).unwrap();
        std::fs::rename(path.with_extension("tmp"), path).unwrap();
    }
    fn wait_dependency_pause(&self, point: &str) {
        let path = self
            .root
            .join("data/lifecycle/dependency-reconcile-reached");
        self.wait(|| std::fs::read_to_string(&path).is_ok_and(|value| value == point));
    }
    fn hold_dependency_gate(&self, name: &str) -> std::fs::File {
        let gate = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join("data/lifecycle").join(name))
            .unwrap();
        gate.lock().unwrap();
        gate
    }
    fn connect_dependency(&self, port: u16) -> std::io::Result<std::net::TcpStream> {
        std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_millis(50),
        )
    }
    fn attempts(&self, folder: &str) -> usize {
        std::fs::read_to_string(self.root.join(folder).join("attempts"))
            .unwrap_or_default()
            .lines()
            .count()
    }
    fn alerts(&self) -> usize {
        std::fs::read_to_string(self.root.join("snow/alerts"))
            .unwrap_or_default()
            .lines()
            .count()
    }
    fn assert_one_relay_notice(&self) {
        let reason = "relay models health request was refused";
        let alerts = std::fs::read_to_string(self.root.join("snow/alerts")).unwrap_or_default();
        assert_eq!(
            alerts.lines().filter(|line| line.contains(reason)).count(),
            1
        );
    }
    fn crash_dependency(&self, name: &str) -> Value {
        let identity_value = self.states()[name]["identity"].clone();
        let instance =
            serde_json::from_value::<process_identity::ProcessIdentity>(identity_value.clone())
                .unwrap();
        assert_eq!(
            process_identity::kill_verified(&instance),
            process_identity::KillOutcome::Killed
        );
        self.wait(|| self.states()[name]["state"] == "backoff");
        identity_value
    }
}

#[cfg(feature = "parity-clock")]
#[test]
fn dead_dependency_obeys_5_30_60_second_backoff_across_supervisor_replacement() {
    let mut fixture = Fixture::new();
    let mut now = 1_800_000_000_000i64;
    fixture.clock(now);
    fixture.start();
    fixture.healthy();
    for (index, delay) in [5_000, 30_000, 60_000, 60_000].into_iter().enumerate() {
        let instance: process_identity::ProcessIdentity =
            serde_json::from_value(fixture.states()["snowluma"]["identity"].clone()).unwrap();
        assert_eq!(
            process_identity::kill_verified(&instance),
            process_identity::KillOutcome::Killed
        );
        fixture.wait(|| fixture.states()["snowluma"]["state"] == "backoff");
        assert_eq!(fixture.states()["snowluma"]["restartAt"], now + delay);
        if index == 1 {
            fixture.supervisor.take();
            fixture.start();
            std::thread::sleep(Duration::from_millis(500));
        }
        fixture.clock(now + delay - 1);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            fixture.attempts("snow"),
            index + 1,
            "must not restart early"
        );
        now += delay;
        fixture.clock(now);
        fixture.wait(|| fixture.attempts("snow") == index + 2);
        fixture.wait(|| fixture.states()["snowluma"]["state"] == "started");
        fixture.healthy();
    }
}

#[cfg(feature = "parity-clock")]
fn restored_backoff_after_clock_correction(correction: i64) {
    let mut fixture = Fixture::new();
    fixture.enable_alerts();
    let epoch = 1_800_000_000_000i64;
    fixture.clock(epoch);
    fixture.start();
    fixture.healthy();
    fixture.crash_dependency("snowluma");
    fixture.clock(epoch + 5_000);
    fixture.wait(|| fixture.attempts("snow") == 2);
    fixture.healthy();
    fixture.crash_dependency("snowluma");
    fixture.supervisor.take();
    let now = epoch + 5_000 + correction;
    fixture.clock(now);
    fixture.start();
    fixture.wait(|| fixture.states()["snowluma"]["state"] == "backoff");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        fixture.attempts("snow"),
        2,
        "clock correction must not erase pending backoff"
    );
    assert_eq!(
        fixture.states()["snowluma"]["restartAt"],
        now + 30_000,
        "restored wait must be bounded by the current backoff step"
    );
    fixture.clock(now + 29_999);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(fixture.attempts("snow"), 2);
    fixture.clock(now + 30_000);
    fixture.wait(|| fixture.attempts("snow") == 3);
    fixture.healthy();
    fixture.crash_dependency("snowluma");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        fixture.states()["snowluma"]["failures"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "future or expired failures cannot count toward a new outage"
    );
    assert_eq!(fixture.alerts(), 0);
}

#[cfg(feature = "parity-clock")]
#[test]
fn restored_backoff_survives_forward_clock_correction() {
    restored_backoff_after_clock_correction(3_600_000);
}

#[cfg(feature = "parity-clock")]
#[test]
fn restored_backoff_survives_backward_clock_correction() {
    restored_backoff_after_clock_correction(-3_600_000);
}

#[cfg(feature = "parity-clock")]
#[test]
fn restored_hang_timer_keeps_observed_refusal_duration_across_clock_corrections() {
    for correction in [3_600_000, -3_600_000] {
        let mut fixture = Fixture::new();
        let epoch = 1_800_000_000_000i64;
        fixture.clock(epoch);
        fixture.start();
        fixture.healthy();
        let identity = fixture.states()["snowluma"]["identity"].clone();
        std::fs::write(fixture.root.join("snow/hang"), "").unwrap();
        fixture.wait(|| fixture.states()["snowluma"]["refusalSince"] == epoch);
        fixture.clock(epoch + 60_000);
        fixture.wait(|| fixture.states()["snowluma"]["timerAt"] == epoch + 60_000);
        fixture.supervisor.take();
        let now = epoch + 60_000 + correction;
        fixture.clock(now);
        fixture.start();
        fixture.wait(|| {
            fixture.states()["snowluma"]["state"] == "adopted"
                && fixture.states()["snowluma"]["timerAt"] == now
        });
        fixture.clock(now + 59_999);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(fixture.states()["snowluma"]["identity"], identity);
        assert_eq!(
            process_identity::check_identity(&serde_json::from_value(identity).unwrap()),
            process_identity::Liveness::Matches,
            "must not kill before two observed refusal minutes"
        );
        fixture.clock(now + 60_000);
        fixture.wait(|| fixture.states()["snowluma"]["state"] == "backoff");
        assert_eq!(fixture.states()["snowluma"]["restartAt"], now + 65_000);
    }
}

#[cfg(feature = "parity-clock")]
#[test]
fn restored_healthy_timer_keeps_observed_recovery_duration_across_clock_corrections() {
    for correction in [3_600_000, -3_600_000] {
        let mut fixture = Fixture::new();
        let epoch = 1_800_000_000_000i64;
        fixture.clock(epoch);
        fixture.start();
        fixture.healthy();
        fixture.crash_dependency("snowluma");
        fixture.clock(epoch + 5_000);
        fixture.healthy();
        fixture.clock(epoch + 305_000);
        fixture.wait(|| fixture.states()["snowluma"]["timerAt"] == epoch + 305_000);
        fixture.supervisor.take();
        let now = epoch + 305_000 + correction;
        fixture.clock(now);
        fixture.start();
        fixture.wait(|| {
            fixture.states()["snowluma"]["state"] == "adopted"
                && fixture.states()["snowluma"]["timerAt"] == now
        });
        assert_eq!(fixture.states()["snowluma"]["restartStep"], 1);
        fixture.clock(now + 299_999);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            fixture.states()["snowluma"]["restartStep"],
            1,
            "must not clear outage early"
        );
        fixture.clock(now + 300_000);
        fixture.wait(|| fixture.states()["snowluma"]["restartStep"] == 0);
    }
}

#[cfg(feature = "parity-clock")]
#[test]
fn supervisor_startup_with_ready_gateway_does_not_send_an_outage_notice() {
    // Drop the fixture's supervisor before the separately guarded fake peers.
    let _snow;
    let mut fixture = Fixture::new();
    fixture.enable_alerts();
    fixture.clock(1_800_000_000_000);
    // Make startup notices deterministic instead of racing the gateway's boot.
    _snow = fixture.dependency("snowluma");
    fixture.wait(|| fixture.root.join("snow/starts").is_file());
    fixture.start();
    fixture.healthy();
    fixture.wait(|| {
        std::fs::read(fixture.root.join("data/qq-login-episode.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|episode| episode["state"] == "logged-in")
    });
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        fixture.alerts(),
        0,
        "startup and login polling must leave outage notice counts untouched: {}",
        std::fs::read_to_string(fixture.root.join("snow/alerts")).unwrap_or_default()
    );
    let records = std::fs::read_to_string(fixture.root.join("data/run-record.jsonl")).unwrap();
    assert!(
        records
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|record| record["event"] == "scheduled-task-check" && record["outcome"] == "ok"),
        "the disposable scheduler must match: {records}"
    );
}

#[cfg(feature = "parity-clock")]
#[test]
fn dependency_failure_alert_is_once_per_outage_even_after_supervisor_replacement() {
    let mut fixture = Fixture::new();
    let folder = fixture.relay("ready");
    fixture.enable_alerts();
    let mut now = 1_800_000_000_000i64;
    fixture.clock(now);
    fixture.start();
    fixture.healthy();
    fixture.wait(|| {
        fixture.states()["relay"]["ready"] == true
            && fixture.states()["relay"]["state"] == "started"
    });
    for (index, delay) in [5_000, 30_000, 60_000, 60_000, 60_000]
        .into_iter()
        .enumerate()
    {
        let prev_identity = fixture.crash_dependency("relay");
        if index < 2 {
            assert_eq!(fixture.alerts(), 0);
        } else {
            fixture.wait(|| fixture.alerts() == 1);
        }
        if index == 2 {
            fixture.supervisor.take();
            fixture.start();
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(fixture.alerts(), 1);
        }
        now += delay;
        fixture.clock(now);
        fixture.wait(|| count_lines(&folder.join("attempts")) == index + 2);
        fixture.healthy();
        fixture.wait(|| {
            fixture.states()["relay"]["ready"] == true
                && fixture.states()["relay"]["state"] == "started"
                && fixture.states()["relay"]["identity"] != prev_identity
        });
    }
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(fixture.alerts(), 1);
    // A sustained recovery allows one notice for a subsequent outage.
    now += 600_000;
    fixture.clock(now);
    fixture.wait(|| fixture.states()["relay"]["restartStep"] == 0);
    for (index, delay) in [5_000, 30_000, 60_000].into_iter().enumerate() {
        let prev_identity = fixture.crash_dependency("relay");
        if index < 2 {
            assert_eq!(fixture.alerts(), 1);
        } else {
            fixture.wait(|| fixture.alerts() == 2);
        }
        now += delay;
        fixture.clock(now);
        fixture.wait(|| count_lines(&folder.join("attempts")) == index + 7);
        fixture.healthy();
        fixture.wait(|| {
            fixture.states()["relay"]["ready"] == true
                && fixture.states()["relay"]["state"] == "started"
                && fixture.states()["relay"]["identity"] != prev_identity
        });
    }
}

#[cfg(feature = "parity-clock")]
#[test]
fn dependency_failure_alert_uses_a_sliding_ten_minute_window() {
    let mut fixture = Fixture::new();
    fixture.enable_alerts();
    let epoch = 1_800_000_000_000i64;
    fixture.clock(epoch);
    fixture.start();
    fixture.healthy();
    for (index, next) in [epoch + 5_000, epoch + 35_000].into_iter().enumerate() {
        fixture.crash_dependency("snowluma");
        fixture.clock(next);
        fixture.wait(|| fixture.attempts("snow") == index + 2);
        fixture.healthy();
    }
    fixture.clock(epoch + 610_000);
    fixture.crash_dependency("snowluma");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        fixture.alerts(),
        0,
        "expired failures must not trigger an outage alert; states={} alerts={}",
        fixture.states(),
        std::fs::read_to_string(fixture.root.join("snow/alerts")).unwrap_or_default()
    );
    assert_eq!(
        fixture.states()["snowluma"]["failures"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[cfg(feature = "parity-clock")]
#[test]
fn snowluma_crash_loop_delivers_one_pending_alert_after_recovery_and_replacement() {
    for replace in [false, true] {
        let mut fixture = Fixture::new();
        fixture.enable_alerts();
        let mut now = 1_800_000_000_000i64;
        fixture.clock(now);
        fixture.start();
        fixture.healthy();
        for (index, delay) in [5_000, 30_000, 60_000, 60_000].into_iter().enumerate() {
            let instance = serde_json::from_value::<process_identity::ProcessIdentity>(
                fixture.states()["snowluma"]["identity"].clone(),
            )
            .unwrap();
            assert_eq!(
                process_identity::kill_verified(&instance),
                process_identity::KillOutcome::Killed
            );
            fixture.wait(|| fixture.states()["snowluma"]["state"] == "backoff");
            if index == 2 {
                std::thread::sleep(Duration::from_millis(500));
                assert_eq!(fixture.alerts(), 0, "gateway is down");
                let health = fixture
                    .command(&fixture.cli)
                    .args(["lifecycle", "assert-running", "--runtime-root"])
                    .arg(&fixture.root)
                    .output()
                    .unwrap();
                let health: Value = serde_json::from_slice(&health.stdout).unwrap();
                assert_eq!(health["dependencyNotices"][0]["status"], "pending");
                assert!(
                    std::fs::read_to_string(fixture.root.join("data/run-record.jsonl"))
                        .unwrap()
                        .contains("pending administrator notice")
                );
                if replace {
                    fixture.supervisor.take();
                    fixture.start();
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
            now += delay;
            fixture.clock(now);
            fixture.wait(|| fixture.attempts("snow") == index + 2);
            fixture.healthy();
            if index >= 2 {
                fixture.wait(|| fixture.alerts() == 1);
            }
        }
        fixture.supervisor.take();
        fixture.start();
        fixture.healthy();
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(fixture.alerts(), 1, "replacement must preserve suppression");
    }
}

#[cfg(feature = "parity-clock")]
fn outage_notice_after_send_failure(unknown: bool) {
    let mut fixture = Fixture::new();
    let folder = fixture.relay("ready");
    fixture.enable_alerts();
    let mut now = 1_800_000_000_000i64;
    fixture.clock(now);
    fixture.start();
    fixture.healthy();
    fixture.wait(|| {
        fixture.states()["relay"]["ready"] == true
            && fixture.states()["relay"]["state"] == "started"
    });
    let control = fixture.root.join(if unknown {
        "snow/lose-alert-reply"
    } else {
        "snow/reject-alert"
    });
    std::fs::write(&control, "").unwrap();
    let mut prev_identity = Value::Null;
    for (index, delay) in [5_000, 30_000, 60_000].into_iter().enumerate() {
        prev_identity = fixture.crash_dependency("relay");
        if index == 2 {
            break;
        }
        now += delay;
        fixture.clock(now);
        fixture.wait(|| count_lines(&folder.join("attempts")) == index + 2);
        fixture.healthy();
        fixture.wait(|| {
            fixture.states()["relay"]["ready"] == true
                && fixture.states()["relay"]["state"] == "started"
                && fixture.states()["relay"]["identity"] != prev_identity
        });
    }
    if unknown {
        fixture.wait(|| fixture.states()["relay"]["outageNotice"]["status"] == "unknown");
        assert_eq!(
            fixture.alerts(),
            1,
            "request arrived but the reply was lost"
        );
    } else {
        fixture.wait(|| fixture.root.join("snow/alert-refusals").is_file());
        fixture.wait(|| fixture.states()["relay"]["outageNotice"]["status"] == "pending");
        assert_eq!(fixture.alerts(), 0, "401 refused the send action");
    }
    std::fs::remove_file(control).unwrap();
    fixture.supervisor.take();
    // Make the replacement's first timer checkpoint distinguishable from the old one.
    now += 1;
    fixture.clock(now);
    fixture.start();
    fixture.wait(|| fixture.states()["relay"]["timerAt"] == now);
    if !unknown {
        fixture.wait(|| fixture.alerts() == 1);
        fixture.wait(|| fixture.states()["relay"]["outageNotice"]["status"] == "sent");
    }
    now += 60_000;
    fixture.clock(now);
    fixture.healthy();
    fixture.wait(|| {
        fixture.states()["relay"]["ready"] == true
            && fixture.states()["relay"]["state"] == "started"
            && fixture.states()["relay"]["identity"] != prev_identity
    });
    fixture.supervisor.take();
    fixture.start();
    fixture.healthy();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        fixture.alerts(),
        1,
        "replacement must never duplicate a delivered notice"
    );
}

#[cfg(feature = "parity-clock")]
#[test]
fn outage_notice_retries_a_known_pre_send_refusal_after_replacement() {
    outage_notice_after_send_failure(false);
}

#[cfg(feature = "parity-clock")]
#[test]
fn outage_notice_never_retries_a_lost_reply_even_after_replacement() {
    outage_notice_after_send_failure(true);
}

#[cfg(feature = "parity-clock")]
#[test]
fn live_dependency_restarts_only_after_two_minutes_of_continuous_port_refusal() {
    let mut fixture = Fixture::new();
    let epoch = 1_800_000_000_000i64;
    fixture.clock(epoch);
    fixture.start();
    fixture.healthy();
    fixture.wait(|| fixture.states()["snowluma"]["healthySince"].is_number());
    let before = fixture.states();
    let old: process_identity::ProcessIdentity =
        serde_json::from_value(before["snowluma"]["identity"].clone()).unwrap();
    let hang = fixture.root.join("snow/hang");
    std::fs::write(&hang, "close owned fake listener").unwrap();
    fixture.wait(|| fixture.root.join("snow/hung").exists());
    fixture.wait(|| fixture.states()["snowluma"]["refusalSince"] == epoch);
    fixture.clock(epoch + 119_999);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        process_identity::check_identity(&old),
        process_identity::Liveness::Matches
    );
    assert_eq!(fixture.attempts("snow"), 1);
    // A reachable endpoint resets the continuous-refusal interval.
    std::fs::remove_file(&hang).unwrap();
    fixture.wait(|| fixture.states()["snowluma"]["refusalSince"].is_null());
    std::fs::write(&hang, "hang again").unwrap();
    fixture.wait(|| fixture.states()["snowluma"]["refusalSince"] == epoch + 119_999);
    fixture.clock(epoch + 120_000);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        process_identity::check_identity(&old),
        process_identity::Liveness::Matches
    );
    fixture.clock(epoch + 239_998);
    // Replacement can restore only the refusal duration actually checkpointed.
    fixture.wait(|| fixture.states()["snowluma"]["timerAt"] == epoch + 239_998);
    assert_eq!(
        process_identity::check_identity(&old),
        process_identity::Liveness::Matches
    );
    // The refusal interval survives supervisor replacement too.
    fixture.supervisor.take();
    fixture.start();
    fixture.wait(|| fixture.states()["snowluma"]["state"] == "adopted");
    fixture.clock(epoch + 239_999);
    fixture.wait(|| fixture.states()["snowluma"]["state"] == "backoff");
    fixture.wait(|| process_identity::check_identity(&old) == process_identity::Liveness::Gone);
    assert_eq!(fixture.states()["snowluma"]["restartAt"], epoch + 244_999);
    std::fs::remove_file(hang).unwrap();
    fixture.clock(epoch + 244_999);
    fixture.wait(|| fixture.attempts("snow") == 2);
    fixture.healthy();
    assert_ne!(
        fixture.states()["snowluma"]["identity"],
        before["snowluma"]["identity"]
    );
}

#[cfg(feature = "parity-clock")]
#[test]
fn explicit_stop_preserves_dependencies_unless_with_dependencies_is_requested() {
    for adopted in [false, true] {
        for with_dependencies in [false, true] {
            let mut fixture = Fixture::new();
            fixture.clock(1_800_000_000_000);
            let _adopted = adopted.then(|| fixture.dependency("snowluma"));
            if adopted {
                fixture.wait(|| fixture.root.join("snow/starts").exists());
            }
            fixture.start();
            fixture.healthy();
            let before = fixture.states();
            let console = fixture.console.as_ref().unwrap().identity.clone();
            let mut command = fixture.command(&fixture.cli);
            command
                .args(["stop", "--confirm", "--runtime-root"])
                .arg(&fixture.root);
            if with_dependencies {
                command.arg("--with-dependencies");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "adopted={adopted} with_dependencies={with_dependencies}: {output:?}"
            );
            fixture.wait(|| {
                process_identity::check_identity(&console) == process_identity::Liveness::Gone
            });
            let instance = serde_json::from_value::<process_identity::ProcessIdentity>(
                before["snowluma"]["identity"].clone(),
            )
            .unwrap();
            let expected = if with_dependencies {
                process_identity::Liveness::Gone
            } else {
                process_identity::Liveness::Matches
            };
            fixture.wait(|| process_identity::check_identity(&instance) == expected);
            fixture.clock(1_800_001_000_000);
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(fixture.attempts("snow"), 1);
            if with_dependencies {
                let resume = fixture
                    .command(&fixture.cli)
                    .args(["lifecycle", "set", "running", "--runtime-root"])
                    .arg(&fixture.root)
                    .output()
                    .unwrap();
                assert!(resume.status.success(), "{resume:?}");
                fixture.console.take();
                fixture.supervisor.take();
                fixture.start();
                fixture.healthy();
                assert_eq!(fixture.attempts("snow"), 2);
            }
        }
    }
}

#[cfg(all(windows, feature = "parity-clock"))]
#[test]
fn explicit_stop_and_hang_recovery_never_kill_uninspectable_dependencies() {
    let mut fixture = Fixture::new();
    let epoch = 1_800_000_000_000i64;
    fixture.clock(epoch);
    let snow = fixture.dependency("snowluma");
    fixture.wait(|| fixture.root.join("snow/starts").exists());
    fixture.start();
    fixture.healthy();
    std::fs::write(fixture.root.join("snow/hang"), "close fake listener").unwrap();
    fixture.wait(|| fixture.states()["snowluma"]["refusalSince"] == epoch);
    deny_full_inspection(&snow);
    fixture.clock(epoch + 120_000);
    fixture.wait(|| fixture.states()["snowluma"]["state"] == "refused");
    assert!(fixture.states()["snowluma"]["reason"]
        .as_str()
        .unwrap()
        .contains("cannot inspect elevated or access-restricted dependency"));
    let output = fixture
        .command(&fixture.cli)
        .args(["stop", "--with-dependencies", "--confirm", "--runtime-root"])
        .arg(&fixture.root)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(
        process_identity::check_identity(&snow.identity),
        process_identity::Liveness::Matches
    );
    assert_eq!(fixture.attempts("snow"), 1);
}

#[cfg(feature = "parity-clock")]
#[test]
fn explicit_stop_refuses_a_foreign_port_before_stopping_any_dependency() {
    let mut fixture = Fixture::new();
    let folder = fixture.relay("ready");
    fixture.clock(1_800_000_000_000);
    fixture.start();
    fixture.healthy();
    fixture.wait(|| fixture.states()["relay"]["ready"] == true);
    let snow: process_identity::ProcessIdentity =
        serde_json::from_value(fixture.states()["snowluma"]["identity"].clone()).unwrap();
    let relay_cfg: Value =
        serde_json::from_slice(&std::fs::read(folder.join("fixture.json")).unwrap()).unwrap();
    let relay_port = relay_cfg["port"].as_u64().unwrap() as u16;
    fixture.crash_dependency("relay");
    let foreign = std::net::TcpListener::bind(("127.0.0.1", relay_port)).unwrap();
    let output = fixture
        .command(&fixture.cli)
        .args(["stop", "--with-dependencies", "--confirm", "--runtime-root"])
        .arg(&fixture.root)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unknown process"),
        "{output:?}"
    );
    assert_eq!(
        process_identity::check_identity(&snow),
        process_identity::Liveness::Matches
    );
    assert!(std::net::TcpStream::connect(foreign.local_addr().unwrap()).is_ok());
}

fn initial_failure_is_retried(name: &str, folder: &str) {
    let mut fixture = Fixture::new();
    #[cfg(feature = "parity-clock")]
    fixture.clock(1_800_000_000_000);
    fixture.fake_config(folder, "failFirst", json!(true));
    fixture.start();
    fixture.wait(|| fixture.states()[name]["state"] == "backoff");
    assert!(
        !fixture.root.join(folder).join("starts").exists(),
        "first launch must fail before readiness"
    );
    let failed = fixture.states()[name]["identity"].clone();
    #[cfg(feature = "parity-clock")]
    fixture.clock(1_800_000_005_000);
    fixture.wait_for(Duration::from_secs(80), || {
        fixture.states()[name]["state"] == "started" && fixture.states()[name]["identity"] != failed
    });
    fixture.healthy();
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        std::fs::read_to_string(fixture.root.join(folder).join("attempts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.join(folder).join("starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn snowluma_retries_after_initial_startup_failure() {
    initial_failure_is_retried("snowluma", "snow");
}

#[test]
fn snowluma_recovers_after_a_previously_running_dependency_exits() {
    let mut fixture = Fixture::new();
    let _folder = fixture.relay("ready");
    fixture.start();
    fixture.healthy();
    fixture.wait(|| fixture.states()["relay"]["ready"] == true);
    let before = fixture.states();
    let failed: process_identity::ProcessIdentity =
        serde_json::from_value(before["snowluma"]["identity"].clone()).unwrap();
    let exit = fixture.root.join("snow/exit");
    std::fs::write(&exit, "exit owned fake").unwrap();
    fixture.wait(|| process_identity::check_identity(&failed) == process_identity::Liveness::Gone);
    std::fs::remove_file(exit).unwrap();
    fixture.wait_for(Duration::from_secs(80), || {
        let states = fixture.states();
        states["snowluma"]["state"] == "started"
            && states["snowluma"]["identity"].is_object()
            && states["snowluma"]["identity"] != before["snowluma"]["identity"]
    });
    fixture.healthy();
    assert_eq!(fixture.states()["snowluma"]["state"], "started");
    assert_eq!(
        fixture.states()["relay"]["identity"],
        before["relay"]["identity"],
        "healthy sibling must survive recovery"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("snow/attempts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("snow/starts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

fn immediately_exiting_adoption_recovers(name: &str, folder: &str) {
    let mut fixture = Fixture::new();
    #[cfg(feature = "parity-clock")]
    fixture.clock(1_800_000_000_000);
    // Hold readiness so the seam can observe adoption and then request immediate exit.
    fixture.fake_config(folder, "delay", json!(10000));
    let mut adopted = fixture.dependency(name);
    fixture.wait(|| fixture.root.join(folder).join("booting").exists());
    fixture.start();
    fixture.wait(|| fixture.states()[name]["state"] == "adopted");
    assert_eq!(
        fixture.states()[name]["identity"]["pid"],
        adopted.identity.pid
    );
    assert_eq!(
        fixture.states()[name]["identity"]["start"],
        adopted.identity.start
    );
    std::fs::write(
        fixture.root.join(folder).join("exit"),
        "exit just after adoption",
    )
    .unwrap();
    fixture.wait(|| {
        process_identity::check_identity(&adopted.identity) == process_identity::Liveness::Gone
    });
    assert_eq!(adopted.child.wait().unwrap().code(), Some(18));
    fixture.wait(|| fixture.states()[name]["state"] == "backoff");
    assert!(fixture.states()[name]["reason"]
        .as_str()
        .unwrap()
        .contains("exited"));
    assert!(!fixture.root.join(folder).join("starts").exists());
    std::fs::remove_file(fixture.root.join(folder).join("exit")).unwrap();
    fixture.fake_config(folder, "delay", json!(0));
    #[cfg(feature = "parity-clock")]
    fixture.clock(1_800_000_005_000);
    fixture.wait_for(Duration::from_secs(80), || {
        fixture.states()[name]["state"] == "started"
    });
    fixture.healthy();
    assert_ne!(fixture.states()[name]["identity"], json!(adopted.identity));
    assert_eq!(
        std::fs::read_to_string(fixture.root.join(folder).join("attempts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.join(folder).join("starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn snowluma_recovers_after_exit_immediately_after_adoption() {
    immediately_exiting_adoption_recovers("snowluma", "snow");
}

fn listening_adoption_recovers(name: &str, folder: &str) {
    let mut fixture = Fixture::new();
    let mut adopted = fixture.dependency(name);
    fixture.wait(|| fixture.root.join(folder).join("starts").exists());
    fixture.start();
    fixture.wait(|| fixture.states()[name]["state"] == "adopted");
    assert_eq!(fixture.states()[name]["identity"], json!(adopted.identity));
    let exit = fixture.root.join(folder).join("exit");
    std::fs::write(&exit, "exit listening fake immediately after adoption").unwrap();
    fixture.wait(|| {
        process_identity::check_identity(&adopted.identity) == process_identity::Liveness::Gone
    });
    assert_eq!(adopted.child.wait().unwrap().code(), Some(18));
    std::fs::remove_file(exit).unwrap();
    fixture.wait_for(Duration::from_secs(80), || {
        fixture.states()[name]["state"] == "started"
    });
    fixture.healthy();
    assert_ne!(fixture.states()[name]["identity"], json!(adopted.identity));
    assert_eq!(
        std::fs::read_to_string(fixture.root.join(folder).join("attempts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.join(folder).join("starts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn snowluma_recovers_after_a_listening_dependency_exits_immediately_after_adoption() {
    listening_adoption_recovers("snowluma", "snow");
}

#[test]
fn cold_start_launches_configured_dependency_and_health_passes() {
    let mut fixture = Fixture::new();
    let closed = hidden(env!("CARGO_BIN_EXE_her-cli"))
        .args(["lifecycle", "assert-running", "--runtime-root"])
        .arg(&fixture.root)
        .output()
        .unwrap();
    assert_eq!(closed.status.code(), Some(1));
    let verdict: Value = serde_json::from_slice(&closed.stdout).unwrap();
    assert_eq!(
        verdict["parts"]["snowluma"]["verdict"], "fail",
        "closed selected dependency ports must be down: {verdict}"
    );
    fixture.start();
    fixture.healthy();
    assert_eq!(fixture.states()["snowluma"]["state"], "started");
}

#[test]
fn adopts_existing_dependencies_and_readopts_them_after_supervisor_stop() {
    let mut fixture = Fixture::new();
    let snow = fixture.dependency("snowluma");
    fixture.wait(|| fixture.root.join("snow/starts").exists());
    fixture.start();
    fixture.healthy();
    fixture.wait(|| fixture.states()["snowluma"]["state"] == "adopted");
    assert_eq!(
        fixture.states()["snowluma"]["identity"]["pid"],
        snow.identity.pid
    );
    assert_eq!(
        fixture.states()["snowluma"]["identity"]["start"],
        snow.identity.start
    );
    fixture.supervisor.take();
    assert_eq!(
        process_identity::check_identity(&snow.identity),
        process_identity::Liveness::Matches
    );
    // Adoption must be established from the OS even without the previous report.
    std::fs::remove_file(fixture.root.join("data/lifecycle/dependencies.json")).unwrap();
    fixture.start();
    fixture.healthy();
    fixture.wait(|| fixture.states()["snowluma"]["identity"]["pid"] == snow.identity.pid);
    assert_eq!(fixture.states()["snowluma"]["state"], "adopted");
    assert_eq!(
        fixture.states()["snowluma"]["identity"]["start"],
        snow.identity.start
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("snow/starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn adopts_matching_dependencies_that_are_still_starting_without_duplicates() {
    let mut fixture = Fixture::new();
    let path = fixture.root.join("snow/fixture.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["delay"] = json!(2000);
    std::fs::write(path, config.to_string()).unwrap();
    let snow = fixture.dependency("snowluma");
    fixture.wait(|| fixture.root.join("snow/booting").exists());
    fixture.start();
    fixture.wait(|| fixture.states()["snowluma"]["identity"]["pid"].is_number());
    assert_eq!(
        fixture.states()["snowluma"]["identity"]["pid"],
        snow.identity.pid,
        "must wait for the matching booting process, never launch a duplicate"
    );
    fixture.healthy();
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("snow/starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn foreign_port_holders_are_alerted_and_left_running() {
    let mut fixture = Fixture::new();
    fixture.config["ownerQQ"] = json!(42);
    std::fs::write(
        fixture.root.join("config/config.json"),
        fixture.config.to_string(),
    )
    .unwrap();
    let foreign_dir = fixture.root.join("foreign");
    std::fs::create_dir(&foreign_dir).unwrap();
    for file in ["index.mjs", "fixture.json"] {
        std::fs::copy(fixture.root.join("snow").join(file), foreign_dir.join(file)).unwrap();
    }
    fixture.release_port(fixture.ports[0]);
    let foreign = Owned::new(
        hidden(
            fixture.config["dependencies"]["snowluma"]["program"]
                .as_str()
                .unwrap(),
        )
        .arg(foreign_dir.join("index.mjs"))
        .current_dir(&foreign_dir)
        .env("SNOWLUMA_HOOK_AUTOLOAD", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap(),
    );
    fixture.wait(|| foreign_dir.join("starts").exists());
    fixture.start();
    fixture.wait(|| fixture.states()["snowluma"]["state"] == "refused");
    let reason = fixture.states()["snowluma"]["reason"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        reason.contains("port") && reason.contains("taken by an unknown process"),
        "{reason}"
    );
    assert_eq!(
        process_identity::check_identity(&foreign.identity),
        process_identity::Liveness::Matches
    );
    assert_eq!(
        std::fs::read_to_string(foreign_dir.join("starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert!(
        !fixture.root.join("snow/starts").exists(),
        "foreign holder must prevent a configured duplicate"
    );
    fixture.wait(|| {
        std::fs::read_to_string(foreign_dir.join("alerts"))
            .unwrap_or_default()
            .contains("taken by an unknown process")
    });
}

/// An administrator token with SeDebugPrivilege enabled bypasses every process DACL, so the hosted
/// runner could not model another token's process. Disabling it in the test process also disables
/// it for the supervisor and its children, which inherit this token.
#[cfg(windows)]
fn disable_debug_privilege() {
    use std::ffi::c_void;
    #[repr(C)]
    struct Luid {
        low: u32,
        high: i32,
    }
    #[repr(C)]
    struct TokenPrivileges {
        count: u32,
        luid: Luid,
        attributes: u32,
    }
    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
        fn LookupPrivilegeValueW(system: *const u16, name: *const u16, luid: *mut Luid) -> i32;
        fn AdjustTokenPrivileges(
            token: *mut c_void,
            disable_all: i32,
            new: *const TokenPrivileges,
            length: u32,
            previous: *mut c_void,
            returned: *mut u32,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let name: Vec<u16> = "SeDebugPrivilege".encode_utf16().chain(Some(0)).collect();
        let mut luid = Luid { low: 0, high: 0 };
        let mut token = std::ptr::null_mut();
        // TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY. A token without the privilege has nothing to disable.
        if OpenProcessToken(GetCurrentProcess(), 0x20 | 0x8, &mut token) != 0 {
            if LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &mut luid) != 0 {
                let disable = TokenPrivileges {
                    count: 1,
                    luid,
                    attributes: 0,
                };
                AdjustTokenPrivileges(
                    token,
                    0,
                    &disable,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
            }
            CloseHandle(token);
        }
    });
}

/// Replaces the DACL of a process handle we hold, to model a process owned by another token.
#[cfg(windows)]
fn set_process_dacl(process: *mut std::ffi::c_void, sddl: &str) {
    use std::ffi::c_void;
    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text: *const u16,
            revision: u32,
            descriptor: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
        fn SetKernelObjectSecurity(
            handle: *mut c_void,
            information: u32,
            descriptor: *const c_void,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }
    let text: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
    let mut descriptor = std::ptr::null_mut();
    unsafe {
        assert_ne!(
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                1,
                &mut descriptor,
                std::ptr::null_mut()
            ),
            0
        );
        let changed = SetKernelObjectSecurity(process, 4, descriptor);
        LocalFree(descriptor);
        assert_ne!(
            changed,
            0,
            "set fake process DACL: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// Denies even limited-information access, so the image path cannot be read; restores on drop so
/// the fixture can still stop the process.
#[cfg(windows)]
struct ImageHidden(*mut std::ffi::c_void);
#[cfg(windows)]
impl Drop for ImageHidden {
    fn drop(&mut self) {
        set_process_dacl(self.0, "D:(A;;GA;;;WD)");
    }
}
#[cfg(windows)]
fn deny_image_access(process: &Owned) -> ImageHidden {
    use std::os::windows::io::AsRawHandle;
    let handle = process.child.as_raw_handle();
    // QUERY_INFORMATION, VM_READ and QUERY_LIMITED_INFORMATION are denied; the owner keeps the rest.
    set_process_dacl(handle, "D:(D;;0x1410;;;WD)(A;;GA;;;OW)");
    assert!(
        process_identity::identity_of(process.identity.pid).is_err(),
        "native image access must actually be denied"
    );
    ImageHidden(handle)
}

#[cfg(windows)]
fn deny_full_inspection(process: &Owned) {
    // Model the native access boundary of an elevated process, using only our
    // fake: VM_READ is denied while limited-query liveness and termination work.
    use std::os::windows::io::AsRawHandle;
    set_process_dacl(
        process.child.as_raw_handle(),
        "D:(D;;0x0010;;;WD)(A;;GA;;;OW)",
    );
    assert!(
        process_identity::identify(process.identity.pid).is_err(),
        "native full inspection must actually be denied"
    );
}

#[cfg(windows)]
#[test]
fn denied_inspection_reports_an_elevated_or_access_restricted_dependency_and_leaves_it_alone() {
    let mut fixture = Fixture::new();
    let snow = fixture.dependency("snowluma");
    fixture.wait(|| fixture.root.join("snow/starts").exists());
    deny_full_inspection(&snow);
    assert_eq!(
        process_identity::check_identity(&snow.identity),
        process_identity::Liveness::Matches
    );
    fixture.start();
    fixture.wait(|| fixture.states()["snowluma"]["state"] == "refused");
    assert!(fixture.states()["snowluma"]["reason"]
        .as_str()
        .unwrap()
        .contains("cannot inspect elevated or access-restricted dependency"));
    assert_eq!(
        process_identity::check_identity(&snow.identity),
        process_identity::Liveness::Matches
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("snow/starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[cfg(windows)]
#[test]
fn a_node_process_whose_image_cannot_be_read_does_not_block_dependency_startup() {
    let mut fixture = Fixture::new();
    let foreign_dir = fixture.root.join("foreign");
    std::fs::create_dir(&foreign_dir).unwrap();
    let program = foreign_dir.join("node.exe");
    std::fs::copy(
        fixture.config["dependencies"]["snowluma"]["program"]
            .as_str()
            .unwrap(),
        &program,
    )
    .unwrap();
    let script = foreign_dir.join("unrelated.js");
    std::fs::write(&script, "setInterval(()=>{},1000);").unwrap();
    let mut foreign = Owned::new(
        hidden(&program)
            .arg(script)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // Like a production node under another token: even its image path cannot be read.
    let hidden_image = deny_image_access(&foreign);
    fixture.start();
    fixture.healthy();
    assert_eq!(fixture.states()["snowluma"]["state"], "started");
    assert!(foreign.child.try_wait().unwrap().is_none());
    drop(hidden_image);
}

#[cfg(windows)]
#[test]
fn an_uninspectable_foreign_node_image_does_not_block_configured_dependency_startup() {
    let mut fixture = Fixture::new();
    let foreign_dir = fixture.root.join("foreign");
    std::fs::create_dir(&foreign_dir).unwrap();
    let program = foreign_dir.join("node.exe");
    std::fs::copy(
        fixture.config["dependencies"]["snowluma"]["program"]
            .as_str()
            .unwrap(),
        &program,
    )
    .unwrap();
    let script = foreign_dir.join("unrelated.js");
    std::fs::write(&script, "setInterval(()=>{},1000);").unwrap();
    let foreign = Owned::new(
        hidden(&program)
            .arg(script)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    deny_full_inspection(&foreign);
    fixture.start();
    fixture.healthy();
    fixture.wait(|| fixture.states()["snowluma"]["state"] == "started");
    assert_eq!(
        process_identity::check_identity(&foreign.identity),
        process_identity::Liveness::Matches
    );
}

/// The legacy `tasks.start-all.snowLumaDirectory` form, as older installs configure it.
fn legacy_node_config(fixture: &mut Fixture, folder: &std::path::Path) {
    let root = fixture.root.clone();
    fixture
        .config
        .as_object_mut()
        .unwrap()
        .remove("dependencies");
    fixture.config["ownerQQ"] = json!(42);
    fixture.config["tasks"]["start-all"] = json!({
        "snowLumaDirectory": folder,
    });
    std::fs::write(root.join("config/config.json"), fixture.config.to_string()).unwrap();
}

/// A folder with spaces holding node, index.mjs, and fixture.json.
fn spaced_snow_dir(fixture: &Fixture) -> (PathBuf, PathBuf) {
    let folder = fixture.root.join("node folder with spaces");
    std::fs::create_dir(&folder).unwrap();
    let copy = folder.join(if cfg!(windows) { "node.exe" } else { "node" });
    std::fs::copy(
        fixture.config["dependencies"]["snowluma"]["program"]
            .as_str()
            .unwrap(),
        &copy,
    )
    .unwrap();
    for file in ["index.mjs", "fixture.json"] {
        std::fs::copy(fixture.root.join("snow").join(file), folder.join(file)).unwrap();
    }
    (folder, copy)
}

#[test]
fn spaced_node_path_starts_dependency_from_the_legacy_configuration() {
    let mut fixture = Fixture::new();
    let (folder, node) = spaced_snow_dir(&fixture);
    assert!(node.to_string_lossy().contains(' '), "{node:?}");
    legacy_node_config(&mut fixture, &folder);
    fixture.start();
    fixture.healthy();
    let states = fixture.states();
    assert_eq!(states["snowluma"]["state"], "started", "{states}");
    let identity: process_identity::ProcessIdentity =
        serde_json::from_value(states["snowluma"]["identity"].clone()).unwrap();
    assert!(
        identity.exe.eq_ignore_ascii_case(&node.to_string_lossy()) || cfg!(unix),
        "SnowLuma ran {} instead of {node:?}",
        identity.exe
    );
    assert!(folder.join("starts").exists());
}

#[test]
fn an_unrelated_process_of_the_same_node_image_does_not_block_dependency_startup() {
    let mut fixture = Fixture::new();
    let (folder, node) = spaced_snow_dir(&fixture);
    legacy_node_config(&mut fixture, &folder);
    // Another tool on the host runs the same node image with a switch the supervisor cannot classify.
    let script = fixture.root.join("unrelated.js");
    std::fs::write(&script, "setInterval(()=>{},1000);").unwrap();
    let bystander = Owned::new(
        hidden(&node)
            .arg("--no-deprecation")
            .arg(&script)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    fixture.start();
    fixture.healthy();
    assert_eq!(fixture.states()["snowluma"]["state"], "started");
    assert_eq!(
        process_identity::check_identity(&bystander.identity),
        process_identity::Liveness::Matches
    );
}

#[test]
fn a_refused_dependency_start_leaves_a_log_line() {
    let mut fixture = Fixture::new();
    fixture.config["dependencies"]["snowluma"]["script"] =
        json!(fixture.root.join("snow/missing.mjs"));
    std::fs::write(
        fixture.root.join("config/config.json"),
        fixture.config.to_string(),
    )
    .unwrap();
    fixture.start();
    fixture.wait(|| fixture.states()["snowluma"]["state"] == "refused");
    let reason = "script or working directory is unavailable";
    let log = fixture.root.join("data/logs/dependency-snowluma.err.log");
    // The err log also takes the dependency's own stderr once it has run; count only our lines.
    let lines = || -> Vec<String> {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains("] refused: "))
            .map(str::to_string)
            .collect()
    };
    fixture.wait(|| lines().iter().any(|line| line.contains(reason)));
    assert!(!fixture.root.join("snow/starts").exists());
    // One `[epoch-ms] refused: <reason>` line per refusal episode, not one per reconcile pass.
    std::thread::sleep(Duration::from_millis(1500));
    let first = lines();
    assert_eq!(first.len(), 1, "{first:?}");
    let (stamp, text) = first[0][1..].split_once("] refused: ").expect("line shape");
    assert!(first[0].starts_with('['));
    stamp.parse::<i64>().expect("epoch-ms stamp");
    assert!(text.contains(reason), "{text}");
    // The episode ends when the dependency runs again; a later refusal for the same reason logs again.
    std::fs::copy(
        fixture.root.join("snow/index.mjs"),
        fixture.root.join("snow/missing.mjs"),
    )
    .unwrap();
    // "started" is recorded at spawn; wait until node has loaded the script and listens.
    fixture.wait(|| fixture.states()["snowluma"]["state"] == "started");
    fixture.wait(|| fixture.root.join("snow/starts").exists());
    std::fs::remove_file(fixture.root.join("snow/missing.mjs")).unwrap();
    fixture.wait(|| lines().len() == 2);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(lines().len(), 2, "{:?}", lines());
}

#[test]
fn dependencies_started_by_the_supervisor_survive_cli_stop_and_are_readopted() {
    let mut fixture = Fixture::new();
    fixture.start();
    fixture.healthy();
    let before = fixture.states();
    for args in [
        vec!["lifecycle", "set", "stopped", "--confirm", "--runtime-root"],
        vec![
            "lifecycle",
            "stop-supervisor",
            "--confirm",
            "--runtime-root",
        ],
    ] {
        let output = hidden(env!("CARGO_BIN_EXE_her-cli"))
            .args(args)
            .arg(&fixture.root)
            .output()
            .unwrap();
        assert!(output.status.success(), "selected CLI stop: {output:?}");
    }
    fixture.supervisor.take();
    fixture.console.take();
    let instance = serde_json::from_value::<process_identity::ProcessIdentity>(
        before["snowluma"]["identity"].clone(),
    )
    .unwrap();
    assert_eq!(
        process_identity::check_identity(&instance),
        process_identity::Liveness::Matches
    );
    let output = hidden(env!("CARGO_BIN_EXE_her-cli"))
        .args(["lifecycle", "set", "running", "--runtime-root"])
        .arg(&fixture.root)
        .output()
        .unwrap();
    assert!(output.status.success(), "selected CLI resume: {output:?}");
    fixture.start();
    fixture.healthy();
    fixture.wait(|| fixture.states()["snowluma"]["state"] == "adopted");
    assert_eq!(
        fixture.states()["snowluma"]["identity"],
        before["snowluma"]["identity"]
    );
}

#[test]
fn start_all_helper_and_task_entry_are_retired() {
    let fixture = Fixture::new();
    let output = hidden(env!("CARGO_BIN_EXE_her-cli"))
        .args(["tasks", "list", "--runtime-root"])
        .arg(&fixture.root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let list: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(!list["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|task| task["id"] == "start-all"));
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    for helper in [
        "start-all.ps1",
        "start-all.bat",
        "start-all-task.bat",
        "启动QQ机器人.bat",
    ] {
        assert!(
            !repo.join(helper).exists(),
            "retired startup helper remains: {helper}"
        );
    }
    #[cfg(windows)]
    {
        let output = hidden("powershell.exe")
            .args(["-NoProfile", "-File"])
            .arg(repo.join("scripts/lifecycle/test-ps-count.ps1"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "maintained PowerShell static verification: {output:?}"
        );
        eprintln!("{}", String::from_utf8_lossy(&output.stdout));
    }
}

#[test]
fn matching_script_from_another_node_installation_is_never_adopted() {
    let mut fixture = Fixture::new();
    let foreign_dir = fixture.root.join("foreign-node");
    std::fs::create_dir(&foreign_dir).unwrap();
    let other_node = foreign_dir.join(if cfg!(windows) { "node.exe" } else { "node" });
    std::fs::copy(
        fixture.config["dependencies"]["snowluma"]["program"]
            .as_str()
            .unwrap(),
        &other_node,
    )
    .unwrap();
    fixture.release_port(fixture.ports[0]);
    let foreign = Owned::new(
        hidden(&other_node)
            .arg(fixture.root.join("snow/index.mjs"))
            .env("SNOWLUMA_HOOK_AUTOLOAD", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    fixture.wait(|| fixture.root.join("snow/starts").exists());
    fixture.start();
    fixture.wait(|| fixture.states()["snowluma"]["state"] == "refused");
    assert!(fixture.states()["snowluma"]["reason"]
        .as_str()
        .unwrap()
        .contains("taken by an unknown process"));
    assert_eq!(
        process_identity::check_identity(&foreign.identity),
        process_identity::Liveness::Matches
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("snow/starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[cfg(windows)]
fn hold_dependency_mutex(fixture: &Fixture, seconds: u32) -> Owned {
    let script = fixture.root.join("hold-mutex.ps1");
    std::fs::write(&script,r#"
param($Root, [int]$Seconds)
$ErrorActionPreference='Stop'
$sha=[Security.Cryptography.SHA256]::Create()
try {$key=[BitConverter]::ToString($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes([IO.Path]::GetFullPath($Root).ToLowerInvariant()))).Replace('-','')}
finally {$sha.Dispose()}
$mutex=[Threading.Mutex]::new($false,('Global\QQBot-StartAll-'+$key))
$acquired=$mutex.WaitOne(0)
if(-not $acquired){throw 'fixture mutex already held'}
try {
 [IO.File]::WriteAllText((Join-Path $Root 'mutex-ready'),'ready')
 Start-Sleep -Seconds $Seconds
} finally {$mutex.ReleaseMutex();$mutex.Dispose()}
"#).unwrap();
    let holder = Owned::new(
        hidden("powershell.exe")
            .args(["-NoProfile", "-File"])
            .arg(script)
            .arg(&fixture.root)
            .arg(seconds.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    fixture.wait(|| fixture.root.join("mutex-ready").exists());
    holder
}

#[cfg(windows)]
#[test]
fn native_dependency_actions_serialize_with_the_runtime_mutex() {
    let mut fixture = Fixture::new();
    let mut holder = hold_dependency_mutex(&fixture, 4);
    fixture.start();
    fixture.wait(|| {
        std::fs::read_to_string(fixture.root.join("supervise.err"))
            .unwrap_or_default()
            .contains("already running")
    });
    assert!(!fixture.root.join("snow/booting").exists());
    fixture.supervisor.take();
    assert!(holder.child.wait().unwrap().success());
    fixture.start();
    fixture.healthy();
}

#[cfg(windows)]
#[test]
fn supervisor_and_dependencies_have_no_sampled_visible_windows_during_startup() {
    use std::ffi::c_void;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    };
    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(
            callback: Option<unsafe extern "system" fn(*mut c_void, isize) -> i32>,
            data: isize,
        ) -> i32;
        fn IsWindowVisible(window: *mut c_void) -> i32;
        fn GetWindowThreadProcessId(window: *mut c_void, pid: *mut u32) -> u32;
    }
    unsafe extern "system" fn collect(window: *mut c_void, data: isize) -> i32 {
        if IsWindowVisible(window) != 0 {
            let mut pid = 0;
            GetWindowThreadProcessId(window, &mut pid);
            (*(data as *mut Vec<u32>)).push(pid);
        }
        1
    }
    struct Observer {
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for Observer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            self.thread.take().unwrap().join().unwrap();
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let samples = Arc::new(Mutex::new(std::collections::BTreeSet::<u32>::new()));
    let stopping = stop.clone();
    let observed = samples.clone();
    let observer = Observer {
        stop,
        thread: Some(std::thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                let mut pids = Vec::<u32>::new();
                assert_ne!(
                    unsafe { EnumWindows(Some(collect), &mut pids as *mut _ as isize) },
                    0,
                    "native window enumeration"
                );
                observed.lock().unwrap().extend(pids);
                std::thread::sleep(Duration::from_millis(10));
            }
        })),
    };
    let mut fixture = Fixture::new();
    fixture.start();
    fixture.healthy();
    drop(observer);
    let states = fixture.states();
    let pids = [
        fixture.supervisor.as_ref().unwrap().identity.pid,
        fixture.console.as_ref().unwrap().identity.pid,
        states["snowluma"]["identity"]["pid"].as_u64().unwrap() as u32,
    ];
    for pid in pids {
        assert!(
            !samples.lock().unwrap().contains(&pid),
            "fixture process {pid} had a visible window"
        );
    }
    eprintln!("window enumeration passed at 10 ms sampling; shorter windows can be missed");
}

#[test]
fn stopped_or_unknown_desired_state_never_starts_dependencies_from_either_image() {
    for image in [env!("CARGO_BIN_EXE_her"), env!("CARGO_BIN_EXE_her-cli")] {
        for state in ["stopped", "unknown"] {
            let mut fixture = Fixture::new();
            if state == "stopped" {
                let result = hidden(env!("CARGO_BIN_EXE_her-cli"))
                    .args(["lifecycle", "set", "stopped", "--confirm", "--runtime-root"])
                    .arg(&fixture.root)
                    .output()
                    .unwrap();
                assert!(result.status.success(), "{result:?}");
            } else {
                std::fs::write(
                    fixture.root.join("data/lifecycle/desired-state.json"),
                    "invalid fixture desired state",
                )
                .unwrap();
            }
            fixture.supervisor = Some(Owned::new(
                hidden(image)
                    .args(["supervise", "--runtime-root"])
                    .arg(&fixture.root)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap(),
            ));
            fixture.wait(|| {
                let output = hidden(env!("CARGO_BIN_EXE_her-cli"))
                    .args(["lifecycle", "status", "--runtime-root"])
                    .arg(&fixture.root)
                    .output()
                    .unwrap();
                serde_json::from_slice::<Value>(&output.stdout)
                    .ok()
                    .is_some_and(|v| v["owners"]["supervisor"]["state"] == "held")
            });
            std::thread::sleep(Duration::from_millis(300));
            assert!(
                !fixture.root.join("snow/booting").exists(),
                "{image}: dependency started while {state}"
            );
            assert!(fixture.states().as_object().unwrap().is_empty());
        }
    }
}

#[test]
fn an_installed_release_starts_dependencies_inside_a_throwaway_install_root() {
    let mut fixture = Fixture::new();
    let release = fixture.root.join("releases/fixture");
    std::fs::create_dir_all(&release).unwrap();
    fixture.image = release.join(if cfg!(windows) { "her.exe" } else { "her" });
    fixture.cli = release.join(if cfg!(windows) {
        "her-cli.exe"
    } else {
        "her-cli"
    });
    std::fs::copy(env!("CARGO_BIN_EXE_her"), &fixture.image).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_her-cli"), &fixture.cli).unwrap();
    fixture.install_root = Some(fixture.root.clone());
    fixture.start();
    fixture.healthy();
    assert_eq!(fixture.states()["snowluma"]["state"], "started");
}

#[test]
fn a_development_image_refuses_dependency_paths_inside_a_protected_install_root() {
    for field in ["program", "script", "workingDirectory"] {
        let mut fixture = Fixture::new();
        let protected = fixture.root.join("protected-install");
        std::fs::create_dir(&protected).unwrap();
        let path = match field {
            "program" => {
                let path = protected.join(if cfg!(windows) { "node.exe" } else { "node" });
                std::fs::copy(
                    fixture.config["dependencies"]["snowluma"]["program"]
                        .as_str()
                        .unwrap(),
                    &path,
                )
                .unwrap();
                path
            }
            "script" => {
                for file in ["index.mjs", "fixture.json"] {
                    std::fs::copy(fixture.root.join("snow").join(file), protected.join(file))
                        .unwrap();
                }
                protected.join("index.mjs")
            }
            _ => protected.clone(),
        };
        fixture.config["dependencies"]["snowluma"][field] = json!(path);
        std::fs::write(
            fixture.root.join("config/config.json"),
            fixture.config.to_string(),
        )
        .unwrap();
        fixture.install_root = Some(protected.clone());
        fixture.supervisor = Some(fixture.spawn_her(&["supervise"]));
        fixture.wait(|| {
            std::fs::read_to_string(fixture.root.join("supervise.err"))
                .unwrap_or_default()
                .contains("production install root")
        });
        assert!(
            std::fs::read_to_string(fixture.root.join("supervise.err"))
                .unwrap_or_default()
                .contains("production install root"),
            "{field}: development image used a protected dependency path: {}",
            fixture.states()
        );
        for folder in [fixture.root.join("snow"), protected] {
            assert!(
                !folder.join("booting").exists(),
                "{field}: dependency started across install boundary"
            );
        }
    }
}

#[test]
fn relay_readiness_gates_shared_health_without_exposing_secrets() {
    let mut fixture = Fixture::new();
    let folder = fixture.relay("503");
    fixture.start();
    fixture.wait(|| folder.join("probes").exists());
    std::fs::write(folder.join("mode"), "ready").unwrap();
    fixture.healthy();
    fixture.wait(|| fixture.states()["relay"]["ready"] == true);
    // A refused health probe recovers through the existing manager's adopted state.
    assert!(matches!(
        fixture.states()["relay"]["state"].as_str(),
        Some("started" | "adopted")
    ));
    assert_eq!(
        std::fs::read_to_string(folder.join("attempts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let output = fixture
        .command(&fixture.cli)
        .args(["lifecycle", "assert-running", "--runtime-root"])
        .arg(&fixture.root)
        .output()
        .unwrap();
    assert!(output.status.success());
    let verdict: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(verdict["parts"]["relay"]["pinnedVersion"], "8.0.36");
    for mode in ["401", "429", "500", "timeout"] {
        std::fs::write(folder.join("mode"), mode).unwrap();
        let output = fixture
            .command(&fixture.cli)
            .args(["lifecycle", "assert-running", "--runtime-root"])
            .arg(&fixture.root)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let verdict: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(verdict["parts"]["relay"]["verdict"], "fail");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("synthetic-relay-secret-80"));
    }
    assert!(
        !folder.join("unexpected-request").exists(),
        "health never calls a model"
    );
    fn check(path: &std::path::Path) {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                check(&path);
            } else if let Ok(text) = std::fs::read_to_string(path) {
                assert!(
                    !text.contains("synthetic-relay-secret-80"),
                    "secret in diagnostics"
                );
                assert!(
                    !text.contains("synthetic-private-login"),
                    "login in diagnostics"
                );
            }
        }
    }
    check(&fixture.root.join("data"));
    check(&fixture.root.join("snow"));
    for name in ["supervise.out", "supervise.err"] {
        let text = std::fs::read_to_string(fixture.root.join(name)).unwrap();
        assert!(!text.contains("synthetic-relay-secret-80"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [
            &folder,
            &folder.join("auth"),
            &folder.join("auth/login.json"),
            &folder.join("client-key"),
        ] {
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o077,
                0
            );
        }
    }
}

#[test]
fn relay_reconciler_and_shared_health_use_the_same_probe_budget() {
    let mut fixture = Fixture::new();
    fixture.enable_alerts();
    let folder = fixture.relay("slow");
    fixture.start();
    // The fourth request starts after three full reconciler probes have completed.
    fixture.wait(|| count_lines(&folder.join("probes")) >= 4);
    assert_eq!(
        fixture.states()["relay"]["ready"],
        true,
        "reconciler must accept a relay response after a brief first-read stall"
    );
    assert_eq!(count_lines(&fixture.relay_refusal_log()), 0);
    assert_eq!(count_lines(&fixture.root.join("snow/alerts")), 0);
    assert_eq!(fixture.relay_health()["verdict"], "pass");

    // The same probes must time out before a response that would fit the CLI's outer budget.
    std::fs::write(folder.join("mode"), "late").unwrap();
    assert_eq!(fixture.relay_health()["verdict"], "fail");
    fixture.wait_for(Duration::from_secs(25), || {
        fixture.states()["relay"]["state"] == "refused"
    });
    assert_eq!(
        fixture.states()["relay"]["reason"],
        "relay health response failed or timed out"
    );
}

#[test]
fn relay_alerts_only_on_the_third_consecutive_failed_probe() {
    let mut fixture = Fixture::new();
    fixture.enable_alerts();
    let folder = fixture.relay("scripted");
    fixture.start();
    let reason = "relay models health request was refused";
    let alerts = fixture.root.join("snow/alerts");
    let relay_alerts = || {
        std::fs::read_to_string(&alerts)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains(reason))
            .count()
    };

    fixture.script_relay_probes(&folder, &[200, 503, 503, 503, 503, 503], |completed| {
        let state = &fixture.states()["relay"];
        assert_eq!(state["ready"], true);
        if completed < 4 {
            assert_ne!(
                state["state"], "refused",
                "the reconciler must wait for three failed relay probes"
            );
            assert_eq!(count_lines(&fixture.relay_refusal_log()), 0);
            assert_eq!(relay_alerts(), 0);
        } else {
            assert_eq!(state["state"], "refused");
            assert_eq!(state["reason"], reason);
            assert_eq!(count_lines(&fixture.relay_refusal_log()), 1);
            if completed == 4 {
                fixture.wait(|| relay_alerts() == 1);
            }
            assert_eq!(relay_alerts(), 1);
            // The notice limiter could also suppress a duplicate send. Count attempts too.
            let log = std::fs::read_to_string(fixture.root.join("supervise.err")).unwrap();
            assert_eq!(log.matches(&format!("[dependencies] {reason}")).count(), 1);
        }
    });
}

#[test]
fn a_successful_relay_probe_resets_the_failure_streak() {
    let mut fixture = Fixture::new();
    fixture.enable_alerts();
    let folder = fixture.relay("scripted");
    fixture.start();
    fixture.script_relay_probes(&folder, &[200, 503, 503, 200, 503, 503], |completed| {
        assert_ne!(
            fixture.states()["relay"]["state"],
            "refused",
            "a success must reset the failed-probe streak (after probe {completed})"
        );
        assert_eq!(count_lines(&fixture.relay_refusal_log()), 0);
        assert_eq!(count_lines(&fixture.root.join("snow/alerts")), 0);
    });
}

#[cfg(feature = "parity-clock")]
#[test]
fn relay_third_probe_failure_at_hang_threshold_alerts_before_backoff() {
    let mut fixture = Fixture::new();
    fixture.enable_alerts();
    let folder = fixture.relay("scripted");
    let probes = folder.join("probes");
    let offline = folder.join("offline");
    let epoch = 1_800_000_000_000;
    fixture.clock(epoch);
    fixture.start();
    fixture.wait(|| count_lines(&probes) == 1);
    reply_to_relay_probe(&folder, "200 offline");
    fixture.wait(|| {
        let states = fixture.states();
        let relay = &states["relay"];
        offline.exists() && relay["ready"] == true && relay["refusalSince"] == epoch
    });
    std::fs::remove_file(&offline).unwrap();
    fixture.wait(|| count_lines(&probes) == 2);

    let original: process_identity::ProcessIdentity =
        serde_json::from_value(fixture.states()["relay"]["identity"].clone()).unwrap();
    for failure in 1..=2 {
        let now = epoch + failure * 1_000;
        fixture.clock(now);
        reply_to_relay_probe(&folder, "503 offline");
        fixture.wait(|| fixture.states()["relay"]["timerAt"] == now);
        assert_eq!(count_lines(&fixture.relay_refusal_log()), 0);
        fixture.clock(now + 1);
        // The fixture closes before replying, so this later pass sees a refused connect.
        fixture.wait(|| fixture.states()["relay"]["timerAt"] == now + 1);
        if failure == 1 {
            std::fs::remove_file(&offline).unwrap();
            fixture.wait(|| count_lines(&probes) == 3);
        }
    }

    fixture.clock(epoch + 119_999);
    fixture.wait(|| fixture.states()["relay"]["timerAt"] == epoch + 119_999);
    assert_eq!(fixture.states()["relay"]["relayProbeFailures"], 2);
    assert_eq!(
        process_identity::check_identity(&original),
        process_identity::Liveness::Matches
    );
    std::fs::remove_file(&offline).unwrap();
    fixture.wait(|| count_lines(&probes) == 4);

    fixture.dependency_pause("relay before-stop-lock");
    fixture.clock(epoch + 120_000);
    reply_to_relay_probe(&folder, "503 offline");
    fixture.wait_dependency_pause("relay before-stop-lock");
    assert_eq!(fixture.states()["relay"]["state"], "refused");
    assert_eq!(count_lines(&fixture.relay_refusal_log()), 1);
    assert_eq!(
        fixture.alerts(),
        1,
        "the third failed probe must reach the administrator before backoff"
    );
    assert!(std::fs::read_to_string(fixture.root.join("snow/alerts"))
        .unwrap()
        .contains("relay models health request was refused"));
    fixture.dependency_pause("");
    fixture.wait(|| fixture.states()["relay"]["state"] == "backoff");
    fixture
        .wait(|| process_identity::check_identity(&original) == process_identity::Liveness::Gone);
    assert_eq!(fixture.states()["relay"]["restartAt"], epoch + 125_000);

    // The replacement fails its first probe without any intervening successful probe.
    std::fs::write(folder.join("probe-responses"), "503\n").unwrap();
    std::fs::remove_file(offline).unwrap();
    fixture.clock(epoch + 125_000);
    fixture.wait(|| count_lines(&probes) == 6);
    let relay = &fixture.states()["relay"];
    assert_ne!(relay["identity"], json!(original));
    assert_eq!(relay["relayProbeFailures"], 1);
    assert_eq!(relay["state"], "started");
    assert_eq!(fixture.alerts(), 1);
}

#[cfg(feature = "parity-clock")]
#[test]
fn relay_exit_after_third_failure_delivers_one_refusal() {
    let mut fixture = Fixture::new();
    fixture.enable_alerts();
    let folder = fixture.relay("scripted");
    let epoch = 1_800_000_000_000;
    fixture.clock(epoch);
    fixture.start();
    fixture.script_relay_probes(&folder, &[200, 503, 503], |_| {});
    let relay = serde_json::from_value(fixture.states()["relay"]["identity"].clone()).unwrap();

    // Hold the completed third response until the fixture process is observably gone.
    fixture.dependency_pause("relay after-failed-probe");
    reply_to_relay_probe(&folder, "503 exit");
    fixture.wait_dependency_pause("relay after-failed-probe");
    fixture.wait(|| process_identity::check_identity(&relay) == process_identity::Liveness::Gone);
    fixture.dependency_pause("");
    fixture.wait(|| fixture.states()["relay"]["state"] == "backoff");
    fixture.clock(epoch + 1);
    fixture.wait(|| fixture.states()["relay"]["timerAt"] == epoch + 1);
    assert_eq!(
        count_lines(&fixture.relay_refusal_log()),
        1,
        "the third failure must be logged even if the relay exits"
    );
    fixture.assert_one_relay_notice();
}

#[cfg(feature = "parity-clock")]
#[test]
fn busy_gate_then_closed_relay_delivers_one_refusal() {
    let mut fixture = Fixture::new();
    fixture.enable_alerts();
    let folder = fixture.relay("scripted");
    let epoch = 1_800_000_000_000;
    fixture.clock(epoch);
    fixture.start();
    fixture.script_relay_probes(&folder, &[200, 503, 503], |_| {});

    let gate = fixture.hold_dependency_gate("lifecycle.lock");
    fixture.clock(epoch + 120_000);
    reply_to_relay_probe(&folder, "503 offline");
    fixture.wait(|| {
        let journal = fixture.root.join("data/lifecycle/relay-probe-refusal.json");
        std::fs::read(journal)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|record| {
                record["observation"]["state"] == "refused"
                    && record["notices"][0]["reason"] == "relay models health request was refused"
                    && record["notices"][0]["status"] == "pending"
            })
    });
    assert!(folder.join("offline").exists());
    // Keep the gate past a full five-second checkpoint attempt. The next observation
    // will be TCP refusal, so it cannot recreate the lost HTTP failure.
    std::thread::sleep(Duration::from_secs(6));
    fixture.supervisor.take();
    drop(gate);
    fixture.start();
    fixture.wait(|| fixture.states()["relay"]["state"] == "backoff");
    fixture.clock(epoch + 120_001);
    fixture.wait(|| fixture.states()["relay"]["timerAt"] == epoch + 120_001);
    assert_eq!(count_lines(&fixture.relay_refusal_log()), 1);
    fixture.assert_one_relay_notice();
}

#[cfg(feature = "parity-clock")]
#[test]
fn supervisor_restart_discards_the_relay_streak_after_launch_gate_contention() {
    let mut fixture = Fixture::new();
    fixture.enable_alerts();
    let folder = fixture.relay("scripted");
    let probes = folder.join("probes");
    let epoch = 1_800_000_000_000;
    fixture.clock(epoch);
    fixture.start();
    fixture.script_relay_probes(&folder, &[200, 503, 503], |_| {});
    let relay = fixture.states()["relay"].clone();
    assert_eq!(relay["relayProbeFailures"], 2);
    fixture.supervisor.take();

    // Supply the slot for the old supervisor's interrupted request.
    reply_to_relay_probe(&folder, 200);
    fixture.clock(epoch + 60_001);
    #[cfg(windows)]
    let (gate, busy) = (
        hold_dependency_mutex(&fixture, 30),
        "a start operation for this runtime is already running",
    );
    #[cfg(not(windows))]
    let (gate, busy) = (
        fixture.hold_dependency_gate("dependencies.lock"),
        "gate is busy",
    );
    fixture.start();
    fixture.wait(|| fixture.states()["configuration"]["reason"] == busy);
    assert_eq!(fixture.states()["relay"]["relayProbeFailures"], 2);
    fixture.dependency_pause("relay before-probe");
    drop(gate);
    fixture.wait_dependency_pause("relay before-probe");
    let output = fixture
        .command(&fixture.cli)
        .args(["lifecycle", "set", "running", "--confirm", "--runtime-root"])
        .arg(&fixture.root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    reply_to_relay_probe(&folder, 503);
    fixture.dependency_pause("");
    fixture.wait(|| count_lines(&probes) == 6);
    assert_eq!(fixture.states()["relay"]["relayProbeFailures"], 2);
    reply_to_relay_probe(&folder, 503);
    fixture.wait(|| count_lines(&probes) == 7);
    let restarted = &fixture.states()["relay"];
    assert_eq!(restarted["identity"], relay["identity"]);
    assert_eq!(restarted["relayProbeFailures"], 1);
    assert_eq!(restarted["state"], "adopted");
    assert_eq!(count_lines(&fixture.relay_refusal_log()), 0);
    let alerts = std::fs::read_to_string(fixture.root.join("snow/alerts")).unwrap_or_default();
    assert!(!alerts.contains("relay models health request was refused"));
}

#[cfg(feature = "parity-clock")]
#[test]
fn snowluma_reopened_before_the_locked_stop_survives() {
    let mut fixture = Fixture::new();
    let epoch = 1_800_000_000_000;
    fixture.clock(epoch);
    fixture.start();
    fixture.healthy();
    let hang = fixture.root.join("snow/hang");
    let hung = fixture.root.join("snow/hung");
    std::fs::write(&hang, "").unwrap();
    fixture.wait(|| hung.exists() && fixture.states()["snowluma"]["refusalSince"] == epoch);
    let original: process_identity::ProcessIdentity =
        serde_json::from_value(fixture.states()["snowluma"]["identity"].clone()).unwrap();

    fixture.dependency_pause("snowluma before-stop-lock");
    fixture.clock(epoch + 120_000);
    fixture.wait_dependency_pause("snowluma before-stop-lock");
    std::fs::remove_file(&hang).unwrap();
    fixture.wait(|| fixture.connect_dependency(fixture.ports[0]).is_ok());
    fixture.dependency_pause("");

    fixture.wait(|| fixture.states()["snowluma"]["timerAt"] == epoch + 120_000);
    assert_ne!(
        fixture.states()["snowluma"]["state"],
        "backoff",
        "the locked decision must preserve a listening SnowLuma"
    );
    assert_eq!(
        process_identity::check_identity(&original),
        process_identity::Liveness::Matches,
        "the locked decision must preserve a listening SnowLuma"
    );
}

#[cfg(feature = "parity-clock")]
#[test]
fn relay_that_listens_during_lifecycle_gate_contention_survives() {
    let mut fixture = Fixture::new();
    let folder = fixture.relay("ready");
    let offline = folder.join("offline");
    let epoch = 1_800_000_000_000;
    std::fs::write(&offline, "").unwrap();
    fixture.clock(epoch);
    fixture.start();
    fixture.wait(|| fixture.states()["relay"]["refusalSince"] == epoch);
    let original: process_identity::ProcessIdentity =
        serde_json::from_value(fixture.states()["relay"]["identity"].clone()).unwrap();

    fixture.dependency_pause("relay before-stop-lock");
    fixture.clock(epoch + 120_000);
    fixture.wait_dependency_pause("relay before-stop-lock");
    let gate = fixture.hold_dependency_gate("lifecycle.lock");
    fixture.dependency_pause("");
    std::fs::remove_file(&offline).unwrap();
    fixture.wait(|| folder.join("listening").exists());
    drop(gate);

    fixture.wait(|| fixture.states()["relay"]["timerAt"] == epoch + 120_000);
    assert_ne!(
        fixture.states()["relay"]["state"],
        "backoff",
        "the locked decision must preserve a listening relay"
    );
    assert_eq!(
        process_identity::check_identity(&original),
        process_identity::Liveness::Matches,
        "the locked decision must preserve a listening relay"
    );
}

#[cfg(all(feature = "parity-clock", target_os = "linux"))]
#[test]
fn relay_connect_timeout_starts_the_hang_timer_without_a_probe_failure() {
    let mut fixture = Fixture::new();
    let folder = fixture.relay("connect-timeout");
    let config: Value =
        serde_json::from_slice(&std::fs::read(folder.join("fixture.json")).unwrap()).unwrap();
    let port = config["port"].as_u64().unwrap() as u16;
    let epoch = 1_800_000_000_000;
    fixture.clock(epoch);
    fixture.dependency_pause("relay before-probe");
    fixture.start();
    fixture.wait_dependency_pause("relay before-probe");
    fixture.wait(|| folder.join("connect-timeout-ready").exists());
    // Linux admits two connections to a backlog of one while accept is paused.
    let _queued = [
        fixture.connect_dependency(port).unwrap(),
        fixture.connect_dependency(port).unwrap(),
    ];
    assert_eq!(
        fixture.connect_dependency(port).unwrap_err().kind(),
        std::io::ErrorKind::TimedOut
    );
    fixture.dependency_pause("");
    fixture.wait(|| fixture.states()["relay"]["timerAt"] == epoch);
    let state = &fixture.states()["relay"];
    assert_eq!(
        state["refusalSince"], epoch,
        "connect timeout must start the hang timer"
    );
    assert!(state["relayProbeFailures"].is_null());
    assert_eq!(count_lines(&folder.join("probes")), 0);
    let health = fixture.relay_health();
    assert_eq!(health["verdict"], "fail");
    assert_eq!(health["reason"], "relay health connection failed");
}

#[cfg(feature = "parity-clock")]
#[test]
fn relay_restarts_after_two_minutes_of_tcp_refusal() {
    let mut fixture = Fixture::new();
    let folder = fixture.relay("ready");
    let offline = folder.join("offline");
    let epoch = 1_800_000_000_000;
    std::fs::write(&offline, "").unwrap();
    fixture.clock(epoch);
    fixture.start();
    fixture.wait(|| fixture.states()["relay"]["refusalSince"] == epoch);
    let original: process_identity::ProcessIdentity =
        serde_json::from_value(fixture.states()["relay"]["identity"].clone()).unwrap();

    fixture.clock(epoch + 119_999);
    fixture.wait(|| fixture.states()["relay"]["timerAt"] == epoch + 119_999);
    assert_eq!(
        process_identity::check_identity(&original),
        process_identity::Liveness::Matches
    );
    assert!(fixture.states()["relay"]["relayProbeFailures"].is_null());
    assert_eq!(count_lines(&folder.join("attempts")), 1);
    fixture.clock(epoch + 120_000);
    fixture.wait(|| fixture.states()["relay"]["state"] == "backoff");
    fixture
        .wait(|| process_identity::check_identity(&original) == process_identity::Liveness::Gone);
    assert_eq!(fixture.states()["relay"]["restartAt"], epoch + 125_000);
    std::fs::remove_file(offline).unwrap();
    fixture.clock(epoch + 125_000);
    fixture.wait(|| count_lines(&folder.join("attempts")) == 2);
    fixture.wait(|| {
        let states = fixture.states();
        states["relay"]["state"] == "started" && states["relay"]["ready"] == true
    });
    assert_ne!(fixture.states()["relay"]["identity"], json!(original));
}

#[test]
fn relay_is_adopted_without_duplicates_and_survives_ordinary_stop() {
    let mut fixture = Fixture::new();
    let folder = fixture.relay("ready");
    let relay = fixture.dependency("relay");
    fixture.wait(|| folder.join("listening").exists());
    fixture.start();
    fixture.healthy();
    fixture.wait(|| fixture.states()["relay"]["state"] == "adopted");
    assert_eq!(fixture.states()["relay"]["identity"], json!(relay.identity));
    fixture.supervisor.take();
    std::fs::remove_file(fixture.root.join("data/lifecycle/dependencies.json")).unwrap();
    fixture.start();
    fixture.healthy();
    fixture.wait(|| fixture.states()["relay"]["state"] == "adopted");
    assert_eq!(fixture.states()["relay"]["identity"], json!(relay.identity));
    assert_eq!(
        std::fs::read_to_string(folder.join("attempts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let output = fixture
        .command(&fixture.cli)
        .args(["stop", "--confirm", "--runtime-root"])
        .arg(&fixture.root)
        .output()
        .unwrap();
    assert!(output.status.success(), "ordinary stop failed");
    assert_eq!(
        process_identity::check_identity(&relay.identity),
        process_identity::Liveness::Matches
    );
    let output = fixture
        .command(&fixture.cli)
        .args(["stop", "--confirm", "--with-dependencies", "--runtime-root"])
        .arg(&fixture.root)
        .output()
        .unwrap();
    assert!(output.status.success(), "explicit dependency stop failed");
    fixture.wait(|| {
        process_identity::check_identity(&relay.identity) == process_identity::Liveness::Gone
    });
    assert_eq!(fixture.states()["relay"]["state"], "stopped");
}

#[cfg(feature = "parity-clock")]
#[test]
fn relay_crashes_share_backoff_and_one_outage_notice_across_supervisor_replacement() {
    let mut fixture = Fixture::new();
    let folder = fixture.relay("ready");
    fixture.enable_alerts();
    let mut now = 1_800_000_000_000;
    fixture.clock(now);
    fixture.start();
    fixture.healthy();
    fixture.wait(|| fixture.states()["relay"]["ready"] == true);
    let snow = fixture.states()["snowluma"]["identity"].clone();
    for (index, delay) in [5_000, 30_000, 60_000, 60_000].into_iter().enumerate() {
        let identity =
            serde_json::from_value(fixture.states()["relay"]["identity"].clone()).unwrap();
        assert_eq!(
            process_identity::kill_verified(&identity),
            process_identity::KillOutcome::Killed
        );
        fixture.wait(|| fixture.states()["relay"]["state"] == "backoff");
        assert_eq!(fixture.states()["relay"]["restartAt"], now + delay);
        if index == 1 {
            fixture.supervisor.take();
            fixture.start();
            fixture.wait(|| fixture.states()["snowluma"]["state"] == "adopted");
        }
        fixture.clock(now + delay - 1);
        fixture.wait(|| fixture.states()["relay"]["timerAt"] == now + delay - 1);
        assert_eq!(
            std::fs::read_to_string(folder.join("attempts"))
                .unwrap()
                .lines()
                .count(),
            index + 1
        );
        now += delay;
        fixture.clock(now);
        fixture.wait(|| {
            fixture.states()["relay"]["ready"] == true
                && fixture.states()["relay"]["state"] == "started"
        });
        fixture.healthy();
        assert_eq!(
            fixture.states()["snowluma"]["identity"],
            snow,
            "established SnowLuma heals independently"
        );
    }
    fixture.wait(|| fixture.states()["relay"]["outageNotice"]["status"] == "sent");
    let alerts = std::fs::read_to_string(fixture.root.join("snow/alerts")).unwrap();
    assert_eq!(
        alerts
            .lines()
            .filter(|line| line.contains("relay failed 3 times"))
            .count(),
        1
    );
    assert!(!alerts.contains("synthetic-relay-secret-80"));
    assert!(!fixture
        .states()
        .to_string()
        .contains("synthetic-relay-secret-80"));
    now += 600_000;
    fixture.clock(now);
    fixture.wait(|| fixture.states()["relay"]["restartStep"] == 0);
}

#[test]
fn relay_with_foreign_arguments_is_never_adopted_or_stopped() {
    let mut fixture = Fixture::new();
    let folder = fixture.relay("ready");
    fixture.release_port(fixture.ports[1]);
    let cfg = &fixture.config["dependencies"]["relay"];
    let foreign = Owned::new(
        hidden(cfg["program"].as_str().unwrap())
            .args(
                cfg["arguments"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|arg| arg.as_str().unwrap()),
            )
            .arg("--foreign-instance")
            .current_dir(&folder)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    fixture.wait(|| folder.join("listening").exists());
    fixture.start();
    fixture.wait(|| fixture.states()["relay"]["state"] == "refused");
    assert!(fixture.states()["relay"]["reason"]
        .as_str()
        .unwrap()
        .contains("unknown process"));
    assert_eq!(
        process_identity::check_identity(&foreign.identity),
        process_identity::Liveness::Matches
    );
    let output = fixture
        .command(&fixture.cli)
        .args(["stop", "--confirm", "--with-dependencies", "--runtime-root"])
        .arg(&fixture.root)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(
        process_identity::check_identity(&foreign.identity),
        process_identity::Liveness::Matches
    );
}

#[test]
fn relay_pin_and_private_paths_are_validated_before_launch() {
    for field in [
        "version",
        "program",
        "workingDirectory",
        "loginDirectory",
        "clientKeyFile",
    ] {
        let mut fixture = Fixture::new();
        let folder = fixture.relay("ready");
        fixture.config["dependencies"]["relay"][field] = if field == "version" {
            json!("^8.0.36")
        } else {
            json!(fixture.root.join("snow"))
        };
        std::fs::write(
            fixture.root.join("config/config.json"),
            fixture.config.to_string(),
        )
        .unwrap();
        fixture.start();
        fixture.wait(|| fixture.states()["relay"]["state"] == "refused");
        assert!(
            !folder.join("attempts").exists(),
            "invalid relay must not launch"
        );
        assert_eq!(fixture.states()["snowluma"]["state"], "started");
    }
}

#[test]
fn installed_relay_uses_default_deps_directory_and_reports_its_pin() {
    let mut fixture = Fixture::new();
    let folder = fixture.relay("ready");
    let install = fixture.root.clone();
    let runtime = install.join("runtime");
    std::fs::create_dir(&runtime).unwrap();
    for name in ["config", "data", "resources", "dependencies.json"] {
        std::fs::rename(install.join(name), runtime.join(name)).unwrap();
    }
    fixture.root = runtime;
    fixture.config["dependencies"]
        .as_object_mut()
        .unwrap()
        .remove("directory");
    std::fs::write(
        fixture.root.join("config/config.json"),
        fixture.config.to_string(),
    )
    .unwrap();
    let release = install.join("releases/fixture");
    std::fs::create_dir_all(&release).unwrap();
    fixture.image = release.join(if cfg!(windows) { "her.exe" } else { "her" });
    fixture.cli = release.join(if cfg!(windows) {
        "her-cli.exe"
    } else {
        "her-cli"
    });
    std::fs::copy(env!("CARGO_BIN_EXE_her"), &fixture.image).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_her-cli"), &fixture.cli).unwrap();
    fixture.install_root = Some(install.clone());
    fixture.start();
    fixture.healthy();
    fixture.wait(|| fixture.states()["relay"]["ready"] == true);
    assert!(folder.join("attempts").exists());
    assert!(std::fs::canonicalize(std::path::Path::new(
        fixture.states()["relay"]["identity"]["exe"]
            .as_str()
            .unwrap()
    ))
    .unwrap()
    .starts_with(std::fs::canonicalize(install.join("deps")).unwrap()));
    drop(fixture);
    std::fs::remove_dir_all(install).unwrap();
}

#[test]
fn relay_refuses_configuration_arguments_outside_its_pinned_folder() {
    let mut fixture = Fixture::new();
    let folder = fixture.relay("ready");
    let outside = fixture.root.join("outside-relay.yaml");
    std::fs::write(&outside, "fixture: true\n").unwrap();
    fixture.config["dependencies"]["relay"]["arguments"]
        .as_array_mut()
        .unwrap()
        .extend([json!("-config"), json!(outside)]);
    std::fs::write(
        fixture.root.join("config/config.json"),
        fixture.config.to_string(),
    )
    .unwrap();
    fixture.start();
    fixture.wait(|| {
        fixture.states()["relay"]["state"] == "refused"
            || fixture.states()["relay"]["ready"] == true
    });
    assert_eq!(
        fixture.states()["relay"]["state"],
        "refused",
        "configuration outside the relay pin must be refused"
    );
    assert!(!folder.join("attempts").exists());
}

#[test]
fn voice_is_adopted_without_duplicates_and_survives_ordinary_stop() {
    let mut fixture = Fixture::new();
    let folder = fixture.voice("ready");
    let voice = fixture.dependency("voice");
    fixture.wait(|| folder.join("listening").exists());
    fixture.start();
    fixture.healthy();
    fixture.wait(|| {
        let states = fixture.states();
        states["voice"]["state"] == "adopted" && states["voice"]["ready"] == true
    });
    assert_eq!(fixture.states()["voice"]["identity"], json!(voice.identity));

    // Replacement supervisor without dependencies.json state re-adopts the running voice helper.
    fixture.supervisor.take();
    std::fs::remove_file(fixture.root.join("data/lifecycle/dependencies.json")).unwrap();
    fixture.start();
    fixture.healthy();
    fixture.wait(|| fixture.states()["voice"]["state"] == "adopted");
    assert_eq!(fixture.states()["voice"]["identity"], json!(voice.identity));
    assert_eq!(count_lines(&folder.join("attempts")), 1);

    // Ordinary stop leaves the voice helper running.
    let output = fixture
        .command(&fixture.cli)
        .args(["stop", "--confirm", "--runtime-root"])
        .arg(&fixture.root)
        .output()
        .unwrap();
    assert!(output.status.success(), "ordinary stop failed");
    assert_eq!(
        process_identity::check_identity(&voice.identity),
        process_identity::Liveness::Matches
    );

    // Explicit --with-dependencies stop terminates the verified voice helper.
    let output = fixture
        .command(&fixture.cli)
        .args(["stop", "--confirm", "--with-dependencies", "--runtime-root"])
        .arg(&fixture.root)
        .output()
        .unwrap();
    assert!(output.status.success(), "explicit dependency stop failed");
    fixture.wait(|| {
        process_identity::check_identity(&voice.identity) == process_identity::Liveness::Gone
    });
    assert_eq!(fixture.states()["voice"]["state"], "stopped");
}

#[test]
fn voice_startup_order_and_health_readiness() {
    let mut fixture = Fixture::new();
    let relay_folder = fixture.relay("ready");
    let voice_folder = fixture.voice("not-ready");
    fixture.start();
    fixture.healthy();
    fixture.wait(|| fixture.states()["relay"]["ready"] == true);
    assert!(
        relay_folder.join("starts").exists() || relay_folder.join("listening").exists(),
        "relay must start before voice"
    );
    fixture.wait(|| {
        fixture.states()["voice"]["state"] == "started"
            && count_lines(&voice_folder.join("probes")) >= 1
    });
    assert_eq!(fixture.states()["voice"]["ready"], false);

    // Unready voice helper is reported beside parts and NEVER fails Verdict.ok.
    let (code, unready_verdict) = fixture.health_verdict();
    assert_eq!(code, 0, "{unready_verdict}");
    assert_eq!(unready_verdict["ok"], true, "{unready_verdict}");
    assert!(unready_verdict["parts"].get("voice").is_none());
    assert_eq!(
        unready_verdict["voice"]["verdict"], "fail",
        "{unready_verdict}"
    );

    std::fs::write(voice_folder.join("mode"), "ready").unwrap();
    fixture.wait(|| fixture.states()["voice"]["ready"] == true);
    let (code, ready_verdict) = fixture.health_verdict();
    assert_eq!(code, 0, "{ready_verdict}");
    assert_eq!(ready_verdict["ok"], true, "{ready_verdict}");
    assert!(ready_verdict["parts"].get("voice").is_none());
    assert_eq!(ready_verdict["voice"]["verdict"], "pass", "{ready_verdict}");
    assert_eq!(
        ready_verdict["voice"]["pinnedVersion"], "0.1.0",
        "{ready_verdict}"
    );
}

#[cfg(feature = "parity-clock")]
#[test]
fn voice_crashes_share_backoff_and_one_outage_notice_across_supervisor_replacement() {
    let mut fixture = Fixture::new();
    let folder = fixture.voice("ready");
    fixture.enable_alerts();
    let mut now = 1_800_000_000_000i64;
    fixture.clock(now);
    fixture.start();
    fixture.healthy();
    fixture.wait(|| fixture.states()["voice"]["ready"] == true);
    let snow = fixture.states()["snowluma"]["identity"].clone();

    for (index, delay) in [5_000, 30_000, 60_000, 60_000].into_iter().enumerate() {
        let identity =
            serde_json::from_value(fixture.states()["voice"]["identity"].clone()).unwrap();
        assert_eq!(
            process_identity::kill_verified(&identity),
            process_identity::KillOutcome::Killed
        );
        fixture.wait(|| fixture.states()["voice"]["state"] == "backoff");
        assert_eq!(fixture.states()["voice"]["restartAt"], now + delay);
        if index == 1 {
            fixture.supervisor.take();
            fixture.start();
            fixture.wait(|| fixture.states()["snowluma"]["state"] == "adopted");
        }
        fixture.clock(now + delay - 1);
        fixture.wait(|| fixture.states()["voice"]["timerAt"] == now + delay - 1);
        assert_eq!(count_lines(&folder.join("attempts")), index + 1);
        now += delay;
        fixture.clock(now);
        fixture.wait(|| {
            fixture.states()["voice"]["ready"] == true
                && fixture.states()["voice"]["state"] == "started"
        });
        fixture.healthy();
        assert_eq!(
            fixture.states()["snowluma"]["identity"],
            snow,
            "established SnowLuma heals independently"
        );
    }

    fixture.wait(|| fixture.states()["voice"]["outageNotice"]["status"] == "sent");
    let alerts = std::fs::read_to_string(fixture.root.join("snow/alerts")).unwrap();
    assert_eq!(
        alerts
            .lines()
            .filter(|line| line.contains("voice failed 3 times"))
            .count(),
        1
    );
    let (code, verdict) = fixture.health_verdict();
    assert_eq!(code, 0, "{verdict}");
    assert!(
        verdict["dependencyNotices"]
            .as_array()
            .is_some_and(|list| list.iter().any(|item| item["dependency"] == "voice")),
        "voice outage notice must appear in dependencyNotices: {verdict}"
    );
    now += 600_000;
    fixture.clock(now);
    fixture.wait(|| fixture.states()["voice"]["restartStep"] == 0);
}

#[test]
fn voice_with_foreign_arguments_is_never_adopted_or_stopped() {
    let mut fixture = Fixture::new();
    let folder = fixture.voice("ready");
    fixture.release_port(fixture.voice_port);
    let cfg = &fixture.config["dependencies"]["voice"];
    let foreign = Owned::new(
        hidden(cfg["program"].as_str().unwrap())
            .args(
                cfg["arguments"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|arg| arg.as_str().unwrap()),
            )
            .arg("--foreign-instance")
            .current_dir(&folder)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    fixture.wait(|| folder.join("listening").exists());
    fixture.start();
    fixture.wait(|| fixture.states()["voice"]["state"] == "refused");
    assert!(fixture.states()["voice"]["reason"]
        .as_str()
        .unwrap()
        .contains("unknown process"));
    assert_eq!(
        process_identity::check_identity(&foreign.identity),
        process_identity::Liveness::Matches
    );
    let output = fixture
        .command(&fixture.cli)
        .args(["stop", "--confirm", "--with-dependencies", "--runtime-root"])
        .arg(&fixture.root)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(
        process_identity::check_identity(&foreign.identity),
        process_identity::Liveness::Matches
    );
}

#[test]
fn voice_pin_paths_and_model_directory_are_validated_before_launch() {
    for field in ["version", "program", "workingDirectory", "modelDirectory"] {
        let mut fixture = Fixture::new();
        let folder = fixture.voice("ready");
        fixture.config["dependencies"]["voice"][field] = if field == "version" {
            json!("^0.1.0")
        } else {
            json!(fixture.root.join("snow"))
        };
        std::fs::write(
            fixture.root.join("config/config.json"),
            fixture.config.to_string(),
        )
        .unwrap();
        fixture.start();
        fixture.wait(|| fixture.states()["voice"]["state"] == "refused");
        assert!(
            !folder.join("attempts").exists(),
            "invalid voice {field} must not launch"
        );
        assert_eq!(fixture.states()["snowluma"]["state"], "started");
    }
}

#[cfg(feature = "parity-clock")]
#[test]
fn voice_restarts_after_two_minutes_of_tcp_refusal() {
    let mut fixture = Fixture::new();
    let folder = fixture.voice("ready");
    let offline = folder.join("offline");
    let epoch = 1_800_000_000_000i64;
    std::fs::write(&offline, "").unwrap();
    fixture.clock(epoch);
    fixture.start();
    fixture.wait(|| fixture.states()["voice"]["refusalSince"] == epoch);
    let original: process_identity::ProcessIdentity =
        serde_json::from_value(fixture.states()["voice"]["identity"].clone()).unwrap();

    fixture.clock(epoch + 119_999);
    fixture.wait(|| fixture.states()["voice"]["timerAt"] == epoch + 119_999);
    assert_eq!(
        process_identity::check_identity(&original),
        process_identity::Liveness::Matches
    );
    assert_eq!(count_lines(&folder.join("attempts")), 1);
    fixture.clock(epoch + 120_000);
    fixture.wait(|| fixture.states()["voice"]["state"] == "backoff");
    fixture
        .wait(|| process_identity::check_identity(&original) == process_identity::Liveness::Gone);
    assert_eq!(fixture.states()["voice"]["restartAt"], epoch + 125_000);
    std::fs::remove_file(offline).unwrap();
    fixture.clock(epoch + 125_000);
    fixture.wait(|| count_lines(&folder.join("attempts")) == 2);
    fixture.wait(|| {
        let states = fixture.states();
        states["voice"]["state"] == "started" && states["voice"]["ready"] == true
    });
    assert_ne!(fixture.states()["voice"]["identity"], json!(original));
}

// Dependency upgrades use the real console/supervisor boundary and loopback metadata only.
fn dependency_api(
    f: &Fixture,
    method: &str,
    route: &str,
    body: Value,
    agent: bool,
) -> (u16, Value) {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", f.ports[2])).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(40)))
        .unwrap();
    let text = body.to_string();
    let port = f.ports[2];
    write!(stream, "{method} {route} HTTP/1.1\r\nHost: localhost:{port}\r\nx-console-token: fixture-console\r\n{}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", if agent {"x-agent-token: rejected-agent\r\n"} else {""}, text.len()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, text) = response.split_once("\r\n\r\n").unwrap();
    (
        head.split_whitespace().nth(1).unwrap().parse().unwrap(),
        serde_json::from_str(text).unwrap(),
    )
}

fn upgrade_feed(f: &Fixture) -> (Owned, String) {
    let reservation = crate::support::ports::reserve();
    let port = reservation.port();
    crate::support::ports::hold(reservation); // freed by hidden() on the line before the feed starts
    let script = f.root.join("feed.mjs");
    std::fs::write(&script, format!(r#"
import http from 'node:http'; import fs from 'node:fs';
http.createServer((req,res)=>{{
 fs.appendFileSync(new URL('./feed-requests',import.meta.url),req.url+'\n');
 const mode=req.url!=='/archive.zip'&&fs.existsSync(new URL('./feed-mode',import.meta.url))?fs.readFileSync(new URL('./feed-mode',import.meta.url),'utf8'):'';
 if(mode==='timeout'){{fs.appendFileSync(new URL('./feed-stalled',import.meta.url),req.url+'\n');return;}}
 if(mode){{res.writeHead(Number(mode),{{'Content-Length':0,'Connection':'close'}});res.end();return;}}
 if(req.url==='/archive.zip'){{const data=fs.readFileSync(new URL('./snow.zip',import.meta.url));res.writeHead(200,{{'Content-Length':data.length,'Connection':'close'}});res.end(data);return;}}
 const data=fs.readFileSync(new URL('./snow-feed.json',import.meta.url));
 res.writeHead(200,{{'Content-Length':data.length,'Connection':'close'}});res.end(data);
}}).listen({port},'127.0.0.1',()=>fs.writeFileSync(new URL('./feed-ready',import.meta.url),'ready'));
"#)).unwrap();
    std::fs::write(f.root.join("snow-feed.json"), "[]").unwrap();
    let process = Owned::new(
        hidden(
            f.config["dependencies"]["snowluma"]["program"]
                .as_str()
                .unwrap(),
        )
        .arg(script)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap(),
    );
    f.wait(|| f.root.join("feed-ready").exists());
    (process, format!("http://127.0.0.1:{port}/"))
}

#[test]
fn dependency_discovery_reports_sources_and_never_installs_under_any_policy() {
    for policy in ["off", "notify", "auto"] {
        let mut f = Fixture::new();
        let (_feed, url) = upgrade_feed(&f);
        let destination = snow_upgrade(&mut f, &url, true);
        f.config["update"]["policy"] = json!(policy);
        f.config["update"]["feedUrl"] = json!(format!("{url}snow"));
        std::fs::write(f.root.join("config/config.json"), f.config.to_string()).unwrap();
        f.start();
        f.healthy();
        let (code, result) = dependency_api(&f, "GET", "/api/dependencies", Value::Null, false);
        assert_eq!(code, 200, "{result}");
        assert!(result["dependencies"]["snowluma"]["sourceUnavailable"].is_null());
        assert_eq!(
            result["dependencies"]["snowluma"]["source"],
            format!("{url}snow")
        );
        assert!(result["dependencies"]["relay"]["sourceUnavailable"]
            .as_str()
            .is_some());
        let (code, checked) =
            dependency_api(&f, "POST", "/api/dependencies/check", json!({}), false);
        assert_eq!(code, 200, "{checked}");
        assert_eq!(
            checked["dependencies"]["snowluma"]["latest"],
            if policy == "off" {
                Value::Null
            } else {
                json!("1.14.23")
            }
        );
        let identity = f.states()["snowluma"]["identity"].clone();
        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!(f.states()["snowluma"]["identity"], identity);
        assert!(!destination.exists());
        let (code, _) = dependency_api(
            &f,
            "POST",
            "/api/dependencies/approve",
            json!({"confirm":true,"name":"snowluma","version":"1.14.23"}),
            true,
        );
        assert!(code == 401 || code == 403);
        let (code, _) = dependency_api(
            &f,
            "POST",
            "/api/dependencies/approve",
            json!({"confirm":true,"name":"snowluma","version":"9.9.9"}),
            false,
        );
        assert_eq!(code, 409, "approval must bind the displayed version");
    }
}

fn snow_upgrade(f: &mut Fixture, url: &str, healthy: bool) -> PathBuf {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let destination = f.root.join("deps/snowluma/1.14.23");
    f.config["dependencies"]["directory"] = json!(f.root.join("deps"));
    f.config["dependencies"]["snowluma"]["version"] = json!("1.14.22");
    f.config["dependencies"]["snowluma"]["feedUrl"] = json!(format!("{url}snow"));
    f.config["update"] = json!({"policy":"notify","feedUrl":format!("{url}snow")});
    for dir in ["config", "data/session"] {
        std::fs::create_dir_all(f.root.join("snow").join(dir)).unwrap();
    }
    std::fs::write(
        f.root.join("snow/config/account.json"),
        "synthetic-config-16",
    )
    .unwrap();
    std::fs::write(f.root.join("snow/data/session/login"), "synthetic-login-16").unwrap();
    let script = std::fs::read_to_string(f.root.join("snow/index.mjs")).unwrap();
    let script=script.replace("const server=http",r#"
if(fs.readFileSync(new URL('./config/account.json',import.meta.url),'utf8')!=='synthetic-config-16')throw Error('config not carried');
if(fs.readFileSync(new URL('./data/session/login',import.meta.url),'utf8')!=='synthetic-login-16')throw Error('login not carried');
if(process.platform!=='win32') execFileSync('./check-state.sh',[],{stdio:'ignore'});
fs.writeFileSync(new URL('./carried-verified',import.meta.url),'config/data/login verified by candidate');
const server=http"#).replace("online:true,good:true",&format!("online:{healthy},good:{healthy}"));
    let script = format!("import {{execFileSync}} from 'node:child_process';\n{script}");
    let file = std::fs::File::create(f.root.join("snow.zip")).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    for (name, bytes) in [
        ("index.mjs", script.into_bytes()),
        (
            "fixture.json",
            std::fs::read(f.root.join("snow/fixture.json")).unwrap(),
        ),
        (
            "check-state.sh",
            b"#!/bin/sh\ntest \"$(cat data/session/login)\" = synthetic-login-16\n".to_vec(),
        ),
    ] {
        let options = zip::write::SimpleFileOptions::default()
            .unix_permissions(if name.ends_with(".sh") { 0o755 } else { 0o644 });
        zip.start_file(name, options).unwrap();
        zip.write_all(&bytes).unwrap();
    }
    zip.finish().unwrap();
    let digest = format!(
        "{:x}",
        Sha256::digest(std::fs::read(f.root.join("snow.zip")).unwrap())
    );
    std::fs::write(f.root.join("snow-feed.json"),json!([{"tag_name":"v1.14.23","draft":false,"prerelease":false,"assets":[{"name":"SnowLuma-v1.14.23-win-x64.zip","browser_download_url":format!("{url}archive.zip"),"digest":format!("sha256:{digest}")}]}]).to_string()).unwrap();
    std::fs::write(f.root.join("config/config.json"), f.config.to_string()).unwrap();
    destination
}

#[test]
fn snowluma_approved_upgrade_carries_config_data_and_login_and_keeps_previous_install() {
    let mut f = Fixture::new();
    let (_feed, url) = upgrade_feed(&f);
    let destination = snow_upgrade(&mut f, &url, true);
    f.start();
    f.healthy();
    let previous = f.states()["snowluma"]["identity"].clone();
    let (code, checked) = dependency_api(&f, "POST", "/api/dependencies/check", json!({}), false);
    assert_eq!(code, 200, "{checked}");
    assert_eq!(checked["dependencies"]["snowluma"]["available"], "1.14.23");
    assert!(!destination.exists(), "discovery never stages a dependency");
    let (code, result) = dependency_api(
        &f,
        "POST",
        "/api/dependencies/approve",
        json!({"confirm":true,"name":"snowluma","version":"1.14.23"}),
        false,
    );
    assert_eq!(code, 200, "{result}");
    f.wait(|| {
        std::fs::read_to_string(f.root.join("config/config.json"))
            .unwrap()
            .contains("1.14.23")
            && destination.join("carried-verified").exists()
    });
    f.wait(|| {
        dependency_api(&f, "GET", "/api/dependencies", Value::Null, false).1["result"]["status"]
            == "succeeded"
    });
    f.healthy();
    assert_ne!(f.states()["snowluma"]["identity"], previous);
    assert!(matches!(
        process_identity::check_identity(&serde_json::from_value(previous).unwrap()),
        process_identity::Liveness::Gone | process_identity::Liveness::Mismatch(_)
    ));
    assert!(f.root.join("snow/index.mjs").exists());
    assert_eq!(
        std::fs::read_to_string(f.root.join("snow/data/session/login")).unwrap(),
        "synthetic-login-16"
    );
}

fn await_upgrade(f: &Fixture, expected: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let latest = dependency_api(f, "GET", "/api/dependencies", Value::Null, false).1;
        if latest["result"]["status"] == expected {
            return latest;
        }
        assert!(
            Instant::now() < deadline,
            "upgrade result did not become {expected}: {latest}; states={}",
            f.states()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn approve_upgrade(f: &Fixture, name: &str, version: &str) {
    let (code, checked) = dependency_api(f, "POST", "/api/dependencies/check", json!({}), false);
    assert_eq!(code, 200, "{checked}");
    assert_eq!(checked["dependencies"][name]["available"], version);
    let (code, result) = dependency_api(
        f,
        "POST",
        "/api/dependencies/approve",
        json!({"confirm":true,"name":name,"version":version}),
        false,
    );
    assert_eq!(code, 200, "{result}");
}

#[test]
fn snowluma_upgrade_health_failure_restores_pin_process_and_alerts_administrator() {
    let mut f = Fixture::new();
    let (_feed, url) = upgrade_feed(&f);
    let destination = snow_upgrade(&mut f, &url, false);
    f.config["ownerQQ"] = json!(42);
    std::fs::write(f.root.join("config/config.json"), f.config.to_string()).unwrap();
    f.start();
    f.healthy();
    approve_upgrade(&f, "snowluma", "1.14.23");
    let result = await_upgrade(&f, "rolled-back");
    assert_eq!(result["result"]["rollback"], "succeeded");
    f.healthy();
    let cfg: Value =
        serde_json::from_slice(&std::fs::read(f.root.join("config/config.json")).unwrap()).unwrap();
    assert_eq!(
        cfg["dependencies"]["snowluma"],
        f.config["dependencies"]["snowluma"]
    );
    assert!(
        destination.join("carried-verified").exists(),
        "candidate itself must verify carried state even on failure"
    );
    assert!(destination.join("index.mjs").exists());
    f.wait(|| {
        std::fs::read_to_string(f.root.join("snow/alerts"))
            .unwrap_or_default()
            .contains("依赖升级失败")
    });
}

#[test]
fn dependency_metadata_failures_never_leave_an_approvable_candidate() {
    let mut f = Fixture::new();
    let (_feed, url) = upgrade_feed(&f);
    let destination = snow_upgrade(&mut f, &url, true);
    let valid_feed = std::fs::read(f.root.join("snow-feed.json")).unwrap();
    // Only the console is needed. No supervisor races the explicit refreshes.
    f.start_console();
    for failure in ["429", "500", "empty", "malformed", "timeout"] {
        let _ = std::fs::remove_file(f.root.join("feed-mode"));
        std::fs::write(f.root.join("snow-feed.json"), &valid_feed).unwrap();
        let (code, available) =
            dependency_api(&f, "POST", "/api/dependencies/check", json!({}), false);
        assert_eq!(code, 200, "{available}");
        assert_eq!(
            available["dependencies"]["snowluma"]["available"],
            "1.14.23"
        );
        match failure {
            "empty" => std::fs::write(f.root.join("snow-feed.json"), "").unwrap(),
            "malformed" => std::fs::write(
                f.root.join("snow-feed.json"),
                "printed an error with HTTP 200",
            )
            .unwrap(),
            mode => std::fs::write(f.root.join("feed-mode"), mode).unwrap(),
        }
        let (code, result) =
            dependency_api(&f, "POST", "/api/dependencies/check", json!({}), false);
        assert_eq!(code, 200, "{failure}: {result}");
        assert!(
            result["dependencies"]["snowluma"]["available"].is_null(),
            "{failure}: {result}"
        );
        assert!(
            result["dependencies"]["snowluma"]["error"].is_string(),
            "{failure}: {result}"
        );
        assert_eq!(
            dependency_api(
                &f,
                "POST",
                "/api/dependencies/approve",
                json!({"confirm":true,"name":"snowluma","version":"1.14.23"}),
                false
            )
            .0,
            409
        );
        assert!(!destination.exists());
    }
}

#[test]
fn dependency_approval_requires_confirmation_fresh_configuration_and_a_free_install_gate() {
    let mut f = Fixture::new();
    let (_feed, url) = upgrade_feed(&f);
    let destination = snow_upgrade(&mut f, &url, true);
    f.start();
    f.healthy();
    assert_eq!(
        dependency_api(&f, "POST", "/api/dependencies/check", json!({}), false).0,
        200
    );
    assert_eq!(
        dependency_api(
            &f,
            "POST",
            "/api/dependencies/approve",
            json!({"name":"snowluma","version":"1.14.23"}),
            false
        )
        .0,
        400
    );
    std::fs::create_dir_all(f.root.join("data/locks")).unwrap();
    let gate = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(f.root.join("data/locks/update-restore.lock"))
        .unwrap();
    gate.lock().unwrap();
    assert_eq!(
        dependency_api(
            &f,
            "POST",
            "/api/dependencies/approve",
            json!({"confirm":true,"name":"snowluma","version":"1.14.23"}),
            false
        )
        .0,
        409
    );
    drop(gate);
    // Stop discovery before changing the pin, keeping the displayed proposal stale.
    f.supervisor.take();
    f.config["dependencies"]["snowluma"]["version"] = json!("1.14.21");
    std::fs::write(f.root.join("config/config.json"), f.config.to_string()).unwrap();
    let (code, status) = dependency_api(&f, "GET", "/api/dependencies", Value::Null, false);
    assert_eq!(code, 200);
    assert!(status["dependencies"]["snowluma"]["available"].is_null());
    assert_eq!(
        dependency_api(
            &f,
            "POST",
            "/api/dependencies/approve",
            json!({"confirm":true,"name":"snowluma","version":"1.14.23"}),
            false
        )
        .0,
        409,
        "{status}"
    );
    assert!(!destination.exists());
}

#[cfg(feature = "parity-clock")]
#[test]
fn stalled_dependency_discovery_does_not_delay_dependency_recovery() {
    let mut f = Fixture::new();
    let (_feed, url) = upgrade_feed(&f);
    f.clock(1_000_000);
    f.start();
    f.healthy();
    std::fs::write(f.root.join("feed-mode"), "timeout").unwrap();
    f.config["dependencies"]["snowluma"]["feedUrl"] = json!(format!("{url}snow"));
    f.config["update"] = json!({"policy":"notify","feedUrl":format!("{url}snow")});
    std::fs::write(f.root.join("config/config.json"), f.config.to_string()).unwrap();
    f.wait(|| {
        std::fs::read_to_string(f.root.join("feed-stalled"))
            .unwrap_or_default()
            .lines()
            .any(|path| path == "/snow")
    });
    let instance: process_identity::ProcessIdentity =
        serde_json::from_value(f.states()["snowluma"]["identity"].clone()).unwrap();
    assert_eq!(
        process_identity::kill_verified(&instance),
        process_identity::KillOutcome::Killed
    );
    f.wait_for(Duration::from_secs(3), || {
        f.states()["snowluma"]["state"] == "backoff"
    });
    f.clock(1_005_001);
    f.healthy();
    assert_ne!(f.states()["snowluma"]["identity"], json!(instance));
}

#[test]
fn approved_upgrade_finishes_while_an_independent_metadata_refresh_is_stalled() {
    let mut f = Fixture::new();
    let (_feed, url) = upgrade_feed(&f);
    snow_upgrade(&mut f, &url, true);
    f.start();
    f.healthy();
    let (code, checked) = dependency_api(&f, "POST", "/api/dependencies/check", json!({}), false);
    assert_eq!(code, 200, "{checked}");
    assert_eq!(checked["dependencies"]["snowluma"]["available"], "1.14.23");
    let before = std::fs::read_to_string(f.root.join("feed-requests"))
        .unwrap()
        .lines()
        .count();
    std::fs::write(f.root.join("feed-mode"), "timeout").unwrap();
    let finished = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let refresh = scope.spawn(|| {
            let result = dependency_api(&f, "POST", "/api/dependencies/check", json!({}), false);
            finished.store(true, std::sync::atomic::Ordering::SeqCst);
            result
        });
        f.wait(|| {
            std::fs::read_to_string(f.root.join("feed-requests"))
                .unwrap()
                .lines()
                .count()
                > before
        });
        let (code, result) = dependency_api(
            &f,
            "POST",
            "/api/dependencies/approve",
            json!({"confirm":true,"name":"snowluma","version":"1.14.23"}),
            false,
        );
        assert_eq!(code, 200, "{result}");
        await_upgrade(&f, "succeeded");
        assert!(
            !finished.load(std::sync::atomic::Ordering::SeqCst),
            "upgrade result publication waited for the stalled metadata transfer"
        );
        assert_eq!(
            refresh.join().unwrap().0,
            503,
            "the old-pin discovery result must be discarded after the upgrade"
        );
    });
    assert_eq!(
        dependency_api(&f, "GET", "/api/dependencies", Value::Null, false).1["result"]["status"],
        "succeeded"
    );
    f.healthy();
}

#[test]
fn dependency_discovery_reports_newest_snowluma_without_requiring_old_release_assets() {
    let mut f = Fixture::new();
    let (_feed, url) = upgrade_feed(&f);
    snow_upgrade(&mut f, &url, true);
    let path = f.root.join("snow-feed.json");
    let mut releases: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    releases.as_array_mut().unwrap().extend([
        json!({"tag_name":"v1.14.21","draft":false,"prerelease":false,"assets":[]}),
        json!({"tag_name":"v9.0.0","draft":true,"prerelease":false,"assets":[]}),
        json!({"tag_name":"v8.0.0","draft":false,"prerelease":true,"assets":[]}),
    ]);
    std::fs::write(&path, releases.to_string()).unwrap();
    f.start();
    f.healthy();
    let (code, result) = dependency_api(&f, "POST", "/api/dependencies/check", json!({}), false);
    assert_eq!(code, 200, "{result}");
    assert_eq!(
        result["dependencies"]["snowluma"]["available"], "1.14.23",
        "{result}"
    );
    releases
        .as_array_mut()
        .unwrap()
        .push(json!({"tag_name":"v1.14.24","draft":false,"prerelease":false,"assets":[]}));
    std::fs::write(path, releases.to_string()).unwrap();
    let (code, result) = dependency_api(&f, "POST", "/api/dependencies/check", json!({}), false);
    assert_eq!(code, 200, "{result}");
    assert_eq!(
        result["dependencies"]["snowluma"]["latest"], "1.14.24",
        "{result}"
    );
    assert!(result["dependencies"]["snowluma"]["available"].is_null());
    assert!(result["dependencies"]["snowluma"]["error"].is_string());
    assert!(!f.root.join("deps/snowluma/1.14.23").exists());
    assert!(!f.root.join("deps/snowluma/1.14.24").exists());
}

#[test]
fn dependency_discovery_keeps_existing_http_feed_configuration_without_network_when_off() {
    let mut f = Fixture::new();
    f.config["dependencies"]["snowluma"]["feedUrl"] =
        json!("https://feed.example.invalid/releases");
    std::fs::write(f.root.join("config/config.json"), f.config.to_string()).unwrap();
    // Status only, with policy off: the reserved .invalid host must never be contacted.
    f.start_console();
    let (code, result) = dependency_api(&f, "GET", "/api/dependencies", Value::Null, false);
    assert_eq!(code, 200, "{result}");
    assert_eq!(
        result["dependencies"]["snowluma"]["source"],
        "https://feed.example.invalid/releases"
    );
    assert_eq!(
        dependency_api(&f, "POST", "/api/dependencies/check", json!({}), false).0,
        200
    );
    assert!(!f.root.join("deps").exists());
}

#[cfg(feature = "parity-clock")]
#[test]
fn interrupted_dependency_upgrade_recovers_pin_process_and_failure_notice() {
    for (point, healthy) in [
        ("pin-changed", false),
        ("candidate-started", false),
        ("candidate-started", true),
    ] {
        let mut f = Fixture::new();
        let (_feed, url) = upgrade_feed(&f);
        snow_upgrade(&mut f, &url, healthy);
        f.config["ownerQQ"] = json!(42);
        std::fs::write(f.root.join("config/config.json"), f.config.to_string()).unwrap();
        f.start();
        f.healthy();
        let control = f.root.join("data/lifecycle/dependency-upgrade-pause");
        std::fs::write(&control, point).unwrap();
        approve_upgrade(&f, "snowluma", "1.14.23");
        f.wait(|| {
            std::fs::read_to_string(f.root.join("data/lifecycle/dependency-upgrade-reached"))
                .ok()
                .as_deref()
                == Some(point)
        });
        let candidate = f.states()["snowluma"]["identity"].clone();
        f.supervisor.take(); // Verified PID/start/image kill, leaving dependencies alive.
        std::fs::remove_file(&control).unwrap();
        let config_path = f.root.join("config/config.json");
        let mut cfg: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        cfg["update"]["policy"] = json!("off");
        std::fs::write(&config_path, cfg.to_string()).unwrap();
        f.start();
        let result = await_upgrade(&f, if healthy { "succeeded" } else { "rolled-back" });
        assert_eq!(
            result["result"]["rollback"],
            if healthy { "not-needed" } else { "succeeded" },
            "{point}: {result}"
        );
        f.healthy();
        let cfg: Value =
            serde_json::from_slice(&std::fs::read(f.root.join("config/config.json")).unwrap())
                .unwrap();
        if healthy {
            assert_eq!(cfg["dependencies"]["snowluma"]["version"], "1.14.23");
            assert_eq!(f.states()["snowluma"]["identity"], candidate);
            continue;
        }
        assert_eq!(
            cfg["dependencies"]["snowluma"],
            f.config["dependencies"]["snowluma"]
        );
        if point == "candidate-started" {
            assert!(matches!(
                process_identity::check_identity(&serde_json::from_value(candidate).unwrap()),
                process_identity::Liveness::Gone | process_identity::Liveness::Mismatch(_)
            ));
        }
        f.wait(|| {
            std::fs::read_to_string(f.root.join("snow/alerts"))
                .unwrap_or_default()
                .contains("依赖升级失败")
        });
    }
}

#[cfg(feature = "parity-clock")]
#[test]
fn dependency_upgrade_rollback_obeys_changed_desired_revision_during_candidate_startup() {
    for desired in ["running", "stopped", "maintenance"] {
        let mut f = Fixture::new();
        let (_feed, url) = upgrade_feed(&f);
        let destination = snow_upgrade(&mut f, &url, true);
        f.config["ownerQQ"] = json!(42);
        std::fs::write(f.root.join("config/config.json"), f.config.to_string()).unwrap();
        f.fake_config("snow", "delay", json!(1000));
        f.start();
        f.healthy();
        let old: process_identity::ProcessIdentity =
            serde_json::from_value(f.states()["snowluma"]["identity"].clone()).unwrap();
        let control = f.root.join("data/lifecycle/dependency-upgrade-pause");
        std::fs::write(&control, "candidate-started").unwrap();
        approve_upgrade(&f, "snowluma", "1.14.23");
        f.wait(|| {
            std::fs::read_to_string(f.root.join("data/lifecycle/dependency-upgrade-reached"))
                .ok()
                .as_deref()
                == Some("candidate-started")
        });
        f.wait(|| destination.join("booting").exists());
        let candidate: process_identity::ProcessIdentity =
            serde_json::from_value(f.states()["snowluma"]["identity"].clone()).unwrap();
        let output = f
            .command(&f.cli)
            .args(["lifecycle", "set", desired, "--confirm", "--runtime-root"])
            .arg(&f.root)
            .output()
            .unwrap();
        assert!(output.status.success(), "{desired}: {output:?}");
        std::fs::remove_file(control).unwrap();
        let result_path = f.root.join("data/lifecycle/dependency-upgrades.json");
        f.wait(|| {
            let result: Value =
                serde_json::from_slice(&std::fs::read(&result_path).unwrap()).unwrap();
            result["result"]["status"] == "rolled-back"
        });
        let cfg: Value =
            serde_json::from_slice(&std::fs::read(f.root.join("config/config.json")).unwrap())
                .unwrap();
        assert_eq!(
            cfg["dependencies"]["snowluma"], f.config["dependencies"]["snowluma"],
            "{desired}"
        );
        assert!(
            matches!(
                process_identity::check_identity(&candidate),
                process_identity::Liveness::Gone | process_identity::Liveness::Mismatch(_)
            ),
            "candidate survived rollback under {desired}"
        );
        assert!(matches!(
            process_identity::check_identity(&old),
            process_identity::Liveness::Gone | process_identity::Liveness::Mismatch(_)
        ));
        if desired == "running" {
            f.healthy();
            f.wait(|| {
                std::fs::read_to_string(f.root.join("snow/alerts"))
                    .unwrap_or_default()
                    .contains("依赖升级失败")
            });
        } else {
            let attempts = std::fs::read_to_string(f.root.join("snow/attempts")).unwrap();
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(
                std::fs::read_to_string(f.root.join("snow/attempts")).unwrap(),
                attempts,
                "rollback restarted old SnowLuma while {desired}"
            );
            assert_eq!(attempts.lines().count(), 1);
        }
    }
}

#[test]
fn snowluma_default_source_full_windows_asset_and_github_digest_are_enforced() {
    let mut f = Fixture::new();
    let (_feed, url) = upgrade_feed(&f);
    // Policy off: inspect the built-in URL without ever contacting GitHub.
    f.start_console();
    let (code, status) = dependency_api(&f, "GET", "/api/dependencies", Value::Null, false);
    assert_eq!(code, 200, "{status}");
    assert!(
        status["dependencies"]["snowluma"]["source"].is_null(),
        "{status}"
    );
    assert_eq!(
        status["dependencies"]["snowluma"]["sourceUnavailable"],
        "Automatic SnowLuma release discovery is disabled because no feedUrl is configured; upgrade from a local verified archive with `her-cli dependencies upgrade snowluma`."
    );
    assert!(status["dependencies"]["relay"]["sourceUnavailable"].is_string());
    let destination = snow_upgrade(&mut f, &url, true);
    f.config["dependencies"]["snowluma"]["feedUrl"] =
        json!(format!("{url}repos/SnowLuma/SnowLuma/releases"));
    f.config["ownerQQ"] = json!(42);
    std::fs::write(f.root.join("config/config.json"), f.config.to_string()).unwrap();
    let feed_path = f.root.join("snow-feed.json");
    let mut releases: Value = serde_json::from_slice(&std::fs::read(&feed_path).unwrap()).unwrap();
    releases[0]["assets"][0]["name"] = json!("SnowLuma-v1.14.23-win-x64.zip");
    let full = releases[0]["assets"][0].clone();
    let mut lite = full.clone();
    lite["name"] = json!("SnowLuma-v1.14.23-win-x64-lite.zip");
    let mut linux = full.clone();
    linux["name"] = json!("SnowLuma-v1.14.23-linux-x64.zip");
    releases[0]["assets"] = json!([lite, linux, full]);
    std::fs::write(&feed_path, releases.to_string()).unwrap();
    f.start();
    f.healthy();
    let previous = f.states()["snowluma"]["identity"].clone();
    let (code, checked) = dependency_api(&f, "POST", "/api/dependencies/check", json!({}), false);
    assert_eq!(code, 200, "{checked}");
    assert_eq!(
        checked["dependencies"]["snowluma"]["source"],
        format!("{url}repos/SnowLuma/SnowLuma/releases")
    );
    assert_eq!(
        checked["dependencies"]["snowluma"]["available"], "1.14.23",
        "{checked}"
    );
    // A lite-only release or a full asset without GitHub's digest is never approvable.
    for assets in [json!([lite]), {
        let mut no_digest = full.clone();
        no_digest.as_object_mut().unwrap().remove("digest");
        json!([no_digest])
    }] {
        releases[0]["assets"] = assets;
        std::fs::write(&feed_path, releases.to_string()).unwrap();
        let (_, checked) = dependency_api(&f, "POST", "/api/dependencies/check", json!({}), false);
        assert_eq!(checked["dependencies"]["snowluma"]["latest"], "1.14.23");
        assert!(
            checked["dependencies"]["snowluma"]["available"].is_null(),
            "{checked}"
        );
        assert!(checked["dependencies"]["snowluma"]["error"].is_string());
        assert_eq!(
            dependency_api(
                &f,
                "POST",
                "/api/dependencies/approve",
                json!({"confirm":true,"name":"snowluma","version":"1.14.23"}),
                false
            )
            .0,
            409
        );
    }
    let mut wrong_digest = full;
    wrong_digest["digest"] = json!(format!("sha256:{}", "0".repeat(64)));
    releases[0]["assets"] = json!([lite, wrong_digest]);
    std::fs::write(&feed_path, releases.to_string()).unwrap();
    approve_upgrade(&f, "snowluma", "1.14.23");
    let failed = await_upgrade(&f, "failed");
    assert!(
        failed["result"]["reason"]
            .as_str()
            .unwrap()
            .contains("checksum"),
        "{failed}"
    );
    assert_eq!(failed["result"]["rollback"], "not-needed");
    assert_eq!(f.states()["snowluma"]["identity"], previous);
    assert!(!destination.exists());
    let cfg: Value =
        serde_json::from_slice(&std::fs::read(f.root.join("config/config.json")).unwrap()).unwrap();
    assert_eq!(
        cfg["dependencies"]["snowluma"],
        f.config["dependencies"]["snowluma"]
    );
    f.wait(|| {
        std::fs::read_to_string(f.root.join("snow/alerts"))
            .unwrap_or_default()
            .contains("依赖升级失败")
    });
}

#[cfg(feature = "parity-clock")]
#[test]
fn unfinished_candidate_retirement_keeps_its_pin_across_restart_until_authority_recovers() {
    let mut f = Fixture::new();
    let (_feed, url) = upgrade_feed(&f);
    snow_upgrade(&mut f, &url, true);
    f.config["ownerQQ"] = json!(42);
    std::fs::write(f.root.join("config/config.json"), f.config.to_string()).unwrap();
    f.start();
    f.healthy();
    let control = f.root.join("data/lifecycle/dependency-upgrade-pause");
    std::fs::write(&control, "candidate-started").unwrap();
    approve_upgrade(&f, "snowluma", "1.14.23");
    f.wait(|| {
        std::fs::read_to_string(f.root.join("data/lifecycle/dependency-upgrade-reached"))
            .ok()
            .as_deref()
            == Some("candidate-started")
    });
    let candidate: process_identity::ProcessIdentity =
        serde_json::from_value(f.states()["snowluma"]["identity"].clone()).unwrap();
    std::fs::write(
        f.root.join("data/lifecycle/desired-state.json"),
        "{unreadable",
    )
    .unwrap();
    std::fs::remove_file(control).unwrap();
    let journal_path = f.root.join("data/lifecycle/dependency-upgrades.json");
    f.wait(|| {
        let journal: Value =
            serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
        journal["transaction"]["phase"] == "retiring-candidate"
            && journal["result"]["rollback"] == "failed"
    });
    let cfg: Value =
        serde_json::from_slice(&std::fs::read(f.root.join("config/config.json")).unwrap()).unwrap();
    assert_eq!(
        cfg["dependencies"]["snowluma"]["version"], "1.14.23",
        "unproven retirement must preserve the candidate pin"
    );
    assert_eq!(
        process_identity::check_identity(&candidate),
        process_identity::Liveness::Matches
    );
    f.supervisor.take();
    f.start();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        process_identity::check_identity(&candidate),
        process_identity::Liveness::Matches
    );
    let journal: Value = serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
    assert_eq!(journal["transaction"]["phase"], "retiring-candidate");
    let output = f
        .command(&f.cli)
        .args([
            "lifecycle",
            "set",
            "maintenance",
            "--confirm",
            "--runtime-root",
        ])
        .arg(&f.root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let result = await_upgrade(&f, "rolled-back");
    assert_eq!(result["result"]["rollback"], "succeeded");
    let cfg: Value =
        serde_json::from_slice(&std::fs::read(f.root.join("config/config.json")).unwrap()).unwrap();
    assert_eq!(
        cfg["dependencies"]["snowluma"],
        f.config["dependencies"]["snowluma"]
    );
    assert!(matches!(
        process_identity::check_identity(&candidate),
        process_identity::Liveness::Gone | process_identity::Liveness::Mismatch(_)
    ));
    assert_eq!(
        std::fs::read_to_string(f.root.join("snow/attempts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[cfg(windows)]
#[test]
fn stop_still_refuses_while_a_same_name_process_cannot_be_read() {
    let mut fixture = Fixture::new();
    fixture.start();
    fixture.healthy();
    let foreign_dir = fixture.root.join("foreign");
    std::fs::create_dir(&foreign_dir).unwrap();
    let program = foreign_dir.join("node.exe");
    std::fs::copy(
        fixture.config["dependencies"]["snowluma"]["program"]
            .as_str()
            .unwrap(),
        &program,
    )
    .unwrap();
    let script = foreign_dir.join("unrelated.js");
    std::fs::write(&script, "setInterval(()=>{},1000);").unwrap();
    let foreign = Owned::new(
        hidden(&program)
            .arg(script)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let before = fixture.states();
    let hidden_image = deny_image_access(&foreign);
    // Only a start may skip an unreadable image; stopping must not act around a process it
    // cannot identify, so nothing is stopped.
    let output = fixture
        .command(&fixture.cli)
        .args(["stop", "--with-dependencies", "--confirm", "--runtime-root"])
        .arg(&fixture.root)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let identity: process_identity::ProcessIdentity =
        serde_json::from_value(before["snowluma"]["identity"].clone()).unwrap();
    assert_eq!(
        process_identity::check_identity(&identity),
        process_identity::Liveness::Matches,
        "snowluma must not be stopped"
    );
    drop(hidden_image);
}

fn build_local_snowluma_release(
    f: &Fixture,
    version: &str,
    healthy: bool,
    with_bundled_node: bool,
) -> (PathBuf, PathBuf, String) {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let destination = f.root.join("deps/snowluma").join(version);
    let bundled_rel = if cfg!(windows) {
        "node.exe"
    } else {
        "bin/node"
    };
    let script = std::fs::read_to_string(f.root.join("snow/index.mjs")).unwrap();
    let bundled_check = if with_bundled_node {
        format!(
            "if(path.resolve(process.execPath)!==path.resolve(fileURLToPath(new URL('./{bundled_rel}',import.meta.url))))throw Error('wrong node binary: '+process.execPath);"
        )
    } else {
        String::new()
    };
    let script = format!("import path from 'node:path';\nimport {{fileURLToPath}} from 'node:url';\n{script}")
        .replace(
            "const server=http",
            &format!(
                "{bundled_check}
if(fs.readFileSync(new URL('./config/account.json',import.meta.url),'utf8')!=='synthetic-config-462')throw Error('config not carried');
if(fs.readFileSync(new URL('./data/session/login',import.meta.url),'utf8')!=='synthetic-login-462')throw Error('login not carried');
fs.writeFileSync(new URL('./carried-verified',import.meta.url),'verified');
const server=http"
            ),
        )
        .replace(
            "online:true,good:true",
            &format!("online:{healthy},good:{healthy}"),
        );

    let from_dir = f.root.join(format!("local-release-{version}"));
    std::fs::create_dir_all(&from_dir).unwrap();
    let zip_name = format!("SnowLuma-v{version}-win-x64.zip");
    let zip_path = from_dir.join(&zip_name);
    {
        let file = std::fs::File::create(&zip_path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let stored = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .unix_permissions(0o644);
        zip.start_file("index.mjs", stored).unwrap();
        zip.write_all(script.as_bytes()).unwrap();
        zip.start_file("fixture.json", stored).unwrap();
        zip.write_all(&std::fs::read(f.root.join("snow/fixture.json")).unwrap())
            .unwrap();
        if with_bundled_node {
            let node_bytes = std::fs::read(f.root.join(if cfg!(windows) {
                "snow/node.exe"
            } else {
                "snow/node"
            }))
            .unwrap();
            let node_opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored)
                .unix_permissions(0o755);
            zip.start_file(bundled_rel, node_opts).unwrap();
            zip.write_all(&node_bytes).unwrap();
        }
        zip.finish().unwrap();
    }
    let digest = format!("{:x}", Sha256::digest(std::fs::read(&zip_path).unwrap()));
    std::fs::write(
        from_dir.join("release.json"),
        json!({
            "tag_name": format!("v{version}"),
            "draft": false,
            "prerelease": false,
            "assets": [{
                "name": zip_name,
                "browser_download_url": "https://example.invalid/unused.zip",
                "digest": format!("sha256:{digest}")
            }]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        from_dir.join("checksums.sha256"),
        format!("{digest}  {zip_name}\n"),
    )
    .unwrap();
    (destination, from_dir, digest)
}

fn prepare_local_snowluma_upgrade(
    f: &mut Fixture,
    version: &str,
    healthy: bool,
    with_bundled_node: bool,
    launcher_inside_old: bool,
) -> (PathBuf, PathBuf, String, Value, Value) {
    f.config["dependencies"]["directory"] = json!(f.root.join("deps"));
    f.config["dependencies"]["snowluma"]["version"] = json!("1.14.22");
    f.config["snowluma"]["homeDir"] = json!(f.root.join("snow/data/home"));
    f.config["snowluma"]["launcherPath"] = if launcher_inside_old {
        json!(f.root.join("snow/bin/SnowLuma.exe"))
    } else {
        json!(f.root.join("external/SnowLuma.exe"))
    };
    for dir in ["config", "data/session", "data/home", "bin"] {
        std::fs::create_dir_all(f.root.join("snow").join(dir)).unwrap();
    }
    std::fs::write(
        f.root.join("snow/config/account.json"),
        "synthetic-config-462",
    )
    .unwrap();
    std::fs::write(
        f.root.join("snow/data/session/login"),
        "synthetic-login-462",
    )
    .unwrap();
    std::fs::write(f.root.join("config/config.json"), f.config.to_string()).unwrap();

    let (destination, from_dir, digest) =
        build_local_snowluma_release(f, version, healthy, with_bundled_node);
    (
        destination,
        from_dir,
        digest,
        f.config["snowluma"]["homeDir"].clone(),
        f.config["snowluma"]["launcherPath"].clone(),
    )
}

#[test]
fn snowluma_cli_upgrade_from_dir_rewrites_bundled_node_and_snowluma_paths_and_keeps_old_install() {
    let mut f = Fixture::new();
    f.config["update"]["policy"] = json!("notify");
    let (destination, from_dir, digest, old_home, old_launcher) =
        prepare_local_snowluma_upgrade(&mut f, "2.4.2", true, true, true);
    f.start();
    f.healthy();

    // Unset feedUrl checks cleanly without HTTP noise.
    let (code, checked) = dependency_api(&f, "POST", "/api/dependencies/check", json!({}), false);
    assert_eq!(code, 200, "{checked}");
    assert!(
        checked["dependencies"]["snowluma"]["source"].is_null(),
        "{checked}"
    );
    assert!(
        checked["dependencies"]["snowluma"]["error"].is_null(),
        "{checked}"
    );

    // Bad checksum via --archive fails pre-lock with zero mutation.
    let zip_path = from_dir.join("SnowLuma-v2.4.2-win-x64.zip");
    let bad = f
        .command(&f.cli)
        .args(["dependencies", "upgrade", "snowluma", "--runtime-root"])
        .arg(&f.root)
        .arg("--archive")
        .arg(&zip_path)
        .args(["--sha256", &"0".repeat(64), "--version", "2.4.2"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(1), "{bad:?}");
    assert!(!destination.exists());

    // Valid --from-dir upgrade succeeds.
    let previous = f.states()["snowluma"]["identity"].clone();
    let output = f
        .command(&f.cli)
        .args(["dependencies", "upgrade", "snowluma", "--runtime-root"])
        .arg(&f.root)
        .arg("--from-dir")
        .arg(&from_dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["status"], "succeeded", "{body}");
    assert_eq!(body["from"], "1.14.22");
    assert_eq!(body["to"], "2.4.2");

    f.healthy();
    assert!(destination.join("carried-verified").exists());
    assert!(
        f.root.join("snow/index.mjs").exists(),
        "1.14.22 must stay side-by-side"
    );
    assert_ne!(f.states()["snowluma"]["identity"], previous);
    let cfg: Value =
        serde_json::from_slice(&std::fs::read(f.root.join("config/config.json")).unwrap()).unwrap();
    let bundled_rel = if cfg!(windows) {
        "node.exe"
    } else {
        "bin/node"
    };
    assert_eq!(
        std::fs::canonicalize(cfg["dependencies"]["snowluma"]["program"].as_str().unwrap())
            .unwrap(),
        std::fs::canonicalize(destination.join(bundled_rel)).unwrap()
    );
    assert_eq!(
        std::fs::canonicalize(cfg["snowluma"]["homeDir"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(destination.join("data/home")).unwrap()
    );
    assert_ne!(cfg["snowluma"]["homeDir"], old_home);
    assert_ne!(cfg["snowluma"]["launcherPath"], old_launcher);
    assert_eq!(cfg["snowluma"]["accessToken"], "fixture-snow");

    // Second upgrade with --archive/--sha256/--version and external launcherPath keeps external launcherPath untouched.
    let mut current_cfg: Value =
        serde_json::from_slice(&std::fs::read(f.root.join("config/config.json")).unwrap()).unwrap();
    let ext_launcher = json!(f.root.join("external/SnowLuma.exe"));
    current_cfg["snowluma"]["launcherPath"] = ext_launcher.clone();
    std::fs::write(f.root.join("config/config.json"), current_cfg.to_string()).unwrap();

    let (dest2, from_dir2, digest2) = build_local_snowluma_release(&f, "2.4.3", true, false);
    let zip2 = from_dir2.join("SnowLuma-v2.4.3-win-x64.zip");
    let out2 = f
        .command(&f.cli)
        .args(["dependencies", "upgrade", "snowluma", "--runtime-root"])
        .arg(&f.root)
        .arg("--archive")
        .arg(&zip2)
        .args(["--sha256", &digest2, "--version", "2.4.3"])
        .output()
        .unwrap();
    assert!(out2.status.success(), "{out2:?}");
    let body2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(body2["status"], "succeeded", "{body2}");
    assert_eq!(body2["from"], "2.4.2");
    assert_eq!(body2["to"], "2.4.3");
    f.healthy();
    let cfg2: Value =
        serde_json::from_slice(&std::fs::read(f.root.join("config/config.json")).unwrap()).unwrap();
    // Without bundled node in 2.4.3 archive, program remains the previous (2.4.2 bundled) node.
    assert_eq!(
        cfg2["dependencies"]["snowluma"]["program"],
        cfg["dependencies"]["snowluma"]["program"]
    );
    assert_eq!(
        std::fs::canonicalize(cfg2["snowluma"]["homeDir"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(dest2.join("data/home")).unwrap()
    );
    assert_eq!(cfg2["snowluma"]["launcherPath"], ext_launcher);
    assert_eq!(cfg2["snowluma"]["accessToken"], "fixture-snow");
    let _ = digest;
}

#[test]
fn snowluma_cli_upgrade_health_failure_rolls_back_bundled_program_and_snowluma_paths() {
    let mut f = Fixture::new();
    f.config["ownerQQ"] = json!(42);
    let (destination, from_dir, digest, old_home, old_launcher) =
        prepare_local_snowluma_upgrade(&mut f, "2.4.2", false, true, true);
    f.start();
    f.healthy();

    let zip_path = from_dir.join("SnowLuma-v2.4.2-win-x64.zip");
    let output = f
        .command(&f.cli)
        .args(["dependencies", "upgrade", "snowluma", "--runtime-root"])
        .arg(&f.root)
        .arg("--archive")
        .arg(&zip_path)
        .args(["--sha256", &digest, "--version", "2.4.2"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["status"], "rolled-back", "{body}");
    assert_eq!(body["rollback"], "succeeded", "{body}");
    assert!(destination.join("carried-verified").exists());
    f.healthy();

    let cfg: Value =
        serde_json::from_slice(&std::fs::read(f.root.join("config/config.json")).unwrap()).unwrap();
    assert_eq!(
        cfg["dependencies"]["snowluma"],
        f.config["dependencies"]["snowluma"]
    );
    assert_eq!(cfg["snowluma"]["homeDir"], old_home);
    assert_eq!(cfg["snowluma"]["launcherPath"], old_launcher);
    assert_eq!(cfg["snowluma"]["accessToken"], "fixture-snow");
    f.wait(|| {
        std::fs::read_to_string(f.root.join("snow/alerts"))
            .unwrap_or_default()
            .contains("依赖升级失败")
    });
}

#[cfg(feature = "parity-clock")]
#[test]
fn snowluma_cli_upgrade_crash_at_pin_changed_recovers_program_and_snowluma_paths() {
    let mut f = Fixture::new();
    f.config["ownerQQ"] = json!(42);
    let (_destination, from_dir, _digest, old_home, old_launcher) =
        prepare_local_snowluma_upgrade(&mut f, "2.4.2", true, true, true);
    f.start();
    f.healthy();

    let control = f.root.join("data/lifecycle/dependency-upgrade-pause");
    std::fs::write(&control, "pin-changed").unwrap();
    let cli_child = Owned::new(
        f.command(&f.cli)
            .args(["dependencies", "upgrade", "snowluma", "--runtime-root"])
            .arg(&f.root)
            .arg("--from-dir")
            .arg(&from_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    f.wait(|| {
        std::fs::read_to_string(f.root.join("data/lifecycle/dependency-upgrade-reached"))
            .ok()
            .as_deref()
            == Some("pin-changed")
    });

    // Pin + bundled program + snowluma.homeDir/launcherPath are already rewritten before crash.
    let mid_cfg: Value =
        serde_json::from_slice(&std::fs::read(f.root.join("config/config.json")).unwrap()).unwrap();
    assert_eq!(mid_cfg["dependencies"]["snowluma"]["version"], "2.4.2");
    assert_ne!(mid_cfg["snowluma"]["homeDir"], old_home);
    assert_ne!(mid_cfg["snowluma"]["launcherPath"], old_launcher);

    // Live supervisor reconcile ticks (100ms under parity-clock) must not publish
    // configuration refusal or err logs while the CLI upgrade holds launch_gate.
    std::thread::sleep(Duration::from_millis(350));
    let mid_states = f.states();
    assert!(mid_states["configuration"].is_null(), "{mid_states}");
    assert!(!f
        .root
        .join("data/logs/dependency-configuration.err.log")
        .exists());

    // Simulate crash of CLI + supervisor, then recover on supervisor restart.
    drop(cli_child);
    f.supervisor.take();
    std::fs::remove_file(&control).unwrap();
    f.start();

    let result = await_upgrade(&f, "rolled-back");
    assert_eq!(result["result"]["rollback"], "succeeded", "{result}");
    f.healthy();

    let cfg: Value =
        serde_json::from_slice(&std::fs::read(f.root.join("config/config.json")).unwrap()).unwrap();
    assert_eq!(
        cfg["dependencies"]["snowluma"],
        f.config["dependencies"]["snowluma"]
    );
    assert_eq!(cfg["snowluma"]["homeDir"], old_home);
    assert_eq!(cfg["snowluma"]["launcherPath"], old_launcher);
    assert_eq!(cfg["snowluma"]["accessToken"], "fixture-snow");
    f.wait(|| {
        std::fs::read_to_string(f.root.join("snow/alerts"))
            .unwrap_or_default()
            .contains("依赖升级失败")
    });
}
