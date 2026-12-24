//! Seam 2 end-to-end tests for Ticket #29: background memory migration, concurrent recall,
//! interruption + resume idempotency, and pre-migration backup reversal (`backup restore --memory-only`).

mod support;

use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const CONSOLE_TOKEN: &str = "fixture-migration-console-token";
const GROUP_AGENT_TOKEN: &str = "fixture-migration-group-token";
const OWNER_AGENT_TOKEN: &str = "fixture-migration-owner-token";

struct ConsoleRig {
    root: support::RuntimeRoot,
    port: u16,
    child: Option<Child>,
    reservation: Option<support::ports::Reserved>,
}

impl ConsoleRig {
    fn new(label: &str) -> Self {
        let root = support::RuntimeRoot::new(label);
        let reservation = support::ports::reserve();
        let port = reservation.port();
        fs::write(
            root.join("config/config.json"),
            json!({
                "consoleToken": CONSOLE_TOKEN,
                "consolePort": port,
                "ownerQQ": 7001,
                "allow": { "groups": [7002], "private": [7001] },
                "memory": {"enabled": true},
                "backup": {}
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            root.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:7002": {"agentToken": GROUP_AGENT_TOKEN},
                    "private:7001": {"agentToken": OWNER_AGENT_TOKEN}
                }
            })
            .to_string(),
        )
        .unwrap();
        support::write_dependencies(root.path(), support::CLOSED, support::CLOSED, None);
        Self {
            root,
            port,
            child: None,
            reservation: Some(reservation),
        }
    }

    fn start(&mut self) {
        assert!(self.child.is_none(), "console already running");
        let port = self.port;
        let root = self.root.path().to_path_buf();
        if let Some(res) = self.reservation.take() {
            let _ = res.release();
        }
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_her-cli"));
        support::hide_window(&mut cmd);
        let mut child = cmd
            .args([
                "--console-serve",
                "--console-port",
                &port.to_string(),
                "--runtime-root",
            ])
            .arg(&root)
            .env("MEMORY_DB_PATH", root.join("must-not-create.db"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn her-cli --console-serve");
        support::ports::wait_owned_health(&mut child, port, Duration::from_secs(15))
            .expect("console health ready");
        self.child = Some(child);
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }

    fn http(
        &self,
        method: &str,
        path: &str,
        console_token: Option<&str>,
        agent_token: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let body_str = body.map(|v| v.to_string()).unwrap_or_default();
        let mut stream =
            TcpStream::connect(("127.0.0.1", self.port)).expect("connect to console port");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut auth = String::new();
        if let Some(t) = console_token {
            auth.push_str(&format!("x-console-token: {t}\r\n"));
        }
        if let Some(t) = agent_token {
            auth.push_str(&format!("x-agent-token: {t}\r\n"));
        }
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: http://127.0.0.1:{}\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
            self.port,
            self.port,
            body_str.len()
        )
        .unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap();
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        let parsed = serde_json::from_str(resp_body).unwrap_or(Value::Null);
        (status, parsed)
    }

    fn db_path(&self) -> PathBuf {
        self.root.join("data/memory.db")
    }
}

impl Drop for ConsoleRig {
    fn drop(&mut self) {
        self.stop();
    }
}

fn seed_legacy_v1_db(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(include_str!("../../her-memory/spec/memory-schema.sql"))
        .unwrap();
    let legacy_rows = [
        (
            "session",
            "group:7002",
            "group",
            "fact",
            Some("周末登山"),
            "大家约好周六早晨在山脚集合去爬山看日出",
            "unknown",
            0,
            1000i64,
        ),
        (
            "session",
            "group:7002",
            "group",
            "topic",
            Some("饮食偏好"),
            "群友小李喜欢无糖热豆浆并且不吃香菜",
            "manual",
            0,
            2000i64,
        ),
        (
            "session",
            "private:7001",
            "private",
            "preference",
            Some("作息习惯"),
            "管理员晚上十一点后不喜欢被打扰",
            "agents-md",
            0,
            3000i64,
        ),
        (
            "session",
            "group:7002",
            "group",
            "impression",
            Some("5001"),
            "说话很温柔，经常给大家带小零食",
            "auto-digest",
            0,
            4000i64,
        ),
        (
            "session",
            "private:7001",
            "private",
            "impression",
            Some("7001"),
            "工作很认真但常常忘记按时吃饭",
            "import",
            0,
            5000i64,
        ),
        (
            "session",
            "group:7002",
            "group",
            "impression",
            Some("5002"),
            "已归档的旧印象不应生成激活卡片",
            "auto-digest",
            1,
            6000i64,
        ),
    ];
    for (owner_type, owner_id, scope, kind, subject, content, source, archived, created_at) in
        legacy_rows
    {
        conn.execute(
            "INSERT INTO memory(owner_type,owner_id,scope,kind,subject,content,tags,source,importance,archived,created_at)
             VALUES(?1,?2,?3,?4,?5,?6,NULL,?7,0.6,?8,?9)",
            params![
                owner_type,
                owner_id,
                scope,
                kind,
                subject,
                content,
                source,
                archived,
                created_at
            ],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        let seg = her_memory::segment(&format!("{} {} ", subject.unwrap_or(""), content)).join(" ");
        conn.execute(
            "INSERT INTO memory_fts(rowid, seg) VALUES(?1, ?2)",
            params![id, seg],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO memory_acl(reader_type,reader_id,read_type,read_id,level,created_at)
         VALUES('session','group:7002','session','group:7003','read',1000)",
        [],
    )
    .unwrap();
    conn.execute_batch("PRAGMA user_version = 1; PRAGMA wal_autocheckpoint = 0;")
        .unwrap();
    // Checkpoint into main file so pre-migration comparison matches byte-level schema & rows cleanly.
    conn.execute_batch("PRAGMA journal_mode = DELETE;").unwrap();
}

#[derive(Debug, PartialEq, Eq)]
struct DbSnapshot {
    user_version: i64,
    tables: Vec<String>,
    memories: Vec<(
        i64,
        String,
        String,
        String,
        Option<String>,
        String,
        String,
        i64,
    )>,
    acl_count: i64,
    fts_count: i64,
}

fn snapshot_db(path: &Path) -> DbSnapshot {
    let conn = Connection::open(path).unwrap();
    let user_version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    let mut tstmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
        .unwrap();
    let tables: Vec<String> = tstmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let mut mstmt = conn
        .prepare(
            "SELECT id, owner_id, scope, kind, subject, content, source, archived
             FROM memory ORDER BY id",
        )
        .unwrap();
    let memories = mstmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let acl_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM memory_acl", [], |r| r.get(0))
        .unwrap();
    let fts_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM memory_fts", [], |r| r.get(0))
        .unwrap();
    DbSnapshot {
        user_version,
        tables,
        memories,
        acl_count,
        fts_count,
    }
}

fn run_cli(args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_her-cli"));
    support::hide_window(&mut cmd);
    cmd.args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run her-cli")
}

fn assert_legacy_search(rig: &ConsoleRig) {
    let (search_code, search_body) = rig.http(
        "POST",
        "/api/memory/search",
        Some(CONSOLE_TOKEN),
        Some(GROUP_AGENT_TOKEN),
        Some(json!({"key": "group:7002", "query": "爬山看日出", "limit": 5})),
    );
    assert_eq!(
        search_code, 200,
        "concurrent search must stay healthy: {search_body}"
    );
    assert!(
        !search_body["memories"].as_array().unwrap().is_empty(),
        "concurrent search must return existing rows: {search_body}"
    );
}

fn preview_legacy(rig: &ConsoleRig) -> (u16, Value) {
    rig.http(
        "POST",
        "/api/memory/preview",
        Some(CONSOLE_TOKEN),
        Some(GROUP_AGENT_TOKEN),
        Some(json!({
            "key": "group:7002",
            "unread": [{"text": "周末一起去爬山看日出吗"}],
            "recentMessages": []
        })),
    )
}

#[test]
fn legacy_search_works_before_migration_but_untagged_preview_does_not_publish() {
    let mut rig = ConsoleRig::new("migration-e2e-untagged");
    seed_legacy_v1_db(&rig.db_path());
    let before = snapshot_db(&rig.db_path());
    assert!(!before.tables.iter().any(|t| t == "memory_runtime_meta"));

    // The background pass skips a held migration lock. Exercise an exact
    // pre-initialization interval independent of how fast the backup runs.
    let path = rig.root.join("data/locks/memory-migration.lock");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lock = fs::File::create_new(path).unwrap();
    lock.try_lock().unwrap();
    rig.start();
    assert_legacy_search(&rig);
    let (status, body) = preview_legacy(&rig);
    assert_eq!(
        status, 503,
        "preview must refuse an untagged source: {body}"
    );
    assert_eq!(body["ok"], false);
    assert!(body.get("block").is_none());
    rig.stop();
    assert_eq!(snapshot_db(&rig.db_path()), before);
}

#[test]
fn legacy_database_migrates_in_background_while_concurrent_recall_works_and_restores_exact_state() {
    let mut rig = ConsoleRig::new("migration-e2e");
    seed_legacy_v1_db(&rig.db_path());
    let pre_snapshot = snapshot_db(&rig.db_path());
    assert_eq!(pre_snapshot.user_version, 1);
    assert_eq!(pre_snapshot.memories.len(), 6);

    rig.start();

    // Admin-only enforcement on migration status route.
    let (unauth_status, unauth_body) = rig.http("GET", "/api/memory/migration", None, None, None);
    assert_eq!(
        unauth_status, 401,
        "unauthenticated must be 401: {unauth_body}"
    );
    let (agent_status, agent_body) = rig.http(
        "GET",
        "/api/memory/migration",
        Some(CONSOLE_TOKEN),
        Some(GROUP_AGENT_TOKEN),
        None,
    );
    assert_eq!(
        agent_status, 403,
        "agent credential must be 403: {agent_body}"
    );

    // Concurrent recall keeps working while background migration runs/completes.
    let migration_status: Value;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        assert_legacy_search(&rig);

        let (mig_code, mig_body) = rig.http(
            "GET",
            "/api/memory/migration",
            Some(CONSOLE_TOKEN),
            None,
            None,
        );
        assert_eq!(
            mig_code, 200,
            "GET /api/memory/migration must succeed: {mig_body}"
        );
        // Recording the backup requires a tagged store. Before that point
        // the read-only preview cannot prove which database it is publishing.
        if mig_body["status"]["backupPath"].is_string() || mig_body["status"]["complete"] == true {
            let (status, body) = preview_legacy(&rig);
            assert_eq!(status, 200, "tagged recall preview must succeed: {body}");
            assert_eq!(body["ok"], true);
            assert!(body["block"].is_string());
        }
        if mig_body["status"]["complete"] == true {
            migration_status = mig_body["status"].clone();
            break;
        }
        assert!(
            Instant::now() < deadline,
            "background migration did not complete before deadline: {mig_body}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // Verify pre-migration backup ZIP was created once inside backups/memory/.
    let backup_path_str = migration_status["backupPath"]
        .as_str()
        .expect("backupPath must be recorded");
    let backup_path = PathBuf::from(backup_path_str);
    assert!(
        backup_path.is_file(),
        "pre-migration backup ZIP must exist: {backup_path_str}"
    );
    let mem_backups: Vec<_> = fs::read_dir(rig.root.join("backups/memory"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("zip"))
        .collect();
    assert_eq!(
        mem_backups.len(),
        1,
        "exactly one pre-migration backup ZIP should exist"
    );

    // Verify phase statuses: provenance completed, embeddings gracefully skipped_unavailable (no ONNX weights), initial_cards completed.
    assert_eq!(migration_status["provenance"]["status"], "completed");
    assert!(
        matches!(
            migration_status["embeddings"]["status"].as_str(),
            Some("completed" | "skipped_unavailable")
        ),
        "embeddings status must complete or gracefully skip when ONNX unavailable: {migration_status}"
    );
    assert_eq!(migration_status["initialCards"]["status"], "completed");

    // Verify unverified legacy rows are all marked inference (never promoted to fact) and zero rows deleted.
    let (search_code, search_body) = rig.http(
        "POST",
        "/api/memory/search",
        Some(CONSOLE_TOKEN),
        Some(OWNER_AGENT_TOKEN),
        Some(json!({"key": "private:7001", "query": "作息习惯", "limit": 5})),
    );
    assert_eq!(search_code, 200);
    let hit = &search_body["memories"].as_array().unwrap()[0];
    assert_eq!(
        hit["provenance"], "inference",
        "legacy agents-md/manual/unknown rows must never be promoted to fact: {hit}"
    );

    // Verify initial impression cards were created for active impression rows only.
    let (people_code, people_body) =
        rig.http("GET", "/api/memory/people", Some(CONSOLE_TOKEN), None, None);
    assert_eq!(people_code, 200, "{people_body}");
    let people = people_body["people"].as_array().unwrap();
    assert_eq!(
        people.len(),
        2,
        "expected 2 initial cards (5001@group:7002 and 7001@private:7001; archived 5002 skipped): {people_body}"
    );
    for card in people {
        assert_eq!(card["activeVersion"], 1);
        assert_eq!(card["provenance"], "inference");
    }

    // Verify zero rows were deleted from memory.
    let post_snapshot = snapshot_db(&rig.db_path());
    assert_eq!(
        post_snapshot.memories, pre_snapshot.memories,
        "migration must never delete or mutate existing memory rows"
    );
    assert_eq!(post_snapshot.acl_count, pre_snapshot.acl_count);
    assert_eq!(post_snapshot.fts_count, pre_snapshot.fts_count);

    // Restarting console must NOT create a duplicate backup ZIP or duplicate cards.
    rig.stop();
    rig.start();
    let (mig2_code, mig2_body) = rig.http(
        "GET",
        "/api/memory/migration",
        Some(CONSOLE_TOKEN),
        None,
        None,
    );
    assert_eq!(mig2_code, 200);
    assert_eq!(mig2_body["status"]["complete"], true);
    assert_eq!(
        mig2_body["status"]["backupPath"],
        json!(backup_path_str),
        "restart must preserve existing backupPath"
    );
    let mem_backups_after_restart: Vec<_> = fs::read_dir(rig.root.join("backups/memory"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("zip"))
        .collect();
    assert_eq!(
        mem_backups_after_restart.len(),
        1,
        "resumed/restarted run must not create a duplicate pre-migration backup"
    );

    // Stop console and restore from the pre-migration backup via `her-cli backup restore --memory-only`.
    rig.stop();
    let root_str = rig.root.path().to_str().unwrap();
    let preview_out = run_cli(&[
        "backup",
        "restore",
        backup_path_str,
        "--runtime-root",
        root_str,
        "--memory-only",
        "--preview",
    ]);
    assert!(
        preview_out.status.success(),
        "preview failed: {}",
        String::from_utf8_lossy(&preview_out.stderr)
    );
    let preview_line = String::from_utf8_lossy(&preview_out.stdout)
        .lines()
        .last()
        .unwrap()
        .to_string();
    let preview_json: Value = serde_json::from_str(&preview_line).unwrap();
    let confirmation = preview_json["preview"]["confirmation"].as_str().unwrap();

    #[cfg(feature = "parity-clock")]
    {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_her-cli"));
        support::hide_window(&mut cmd);
        let mut child = cmd
            .args([
                "backup",
                "restore",
                backup_path_str,
                "--runtime-root",
                root_str,
                "--memory-only",
                "--confirm",
                confirmation,
            ])
            .env("HER_TEST_RESTORE_CONTROL", "stdio")
            .env("HER_TEST_RESTORE_HEALTH", "pass")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn her-cli backup restore");
        {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(b"continue\ncontinue\n").unwrap();
        }
        let restore_out = child.wait_with_output().unwrap();
        assert!(
            restore_out.status.success(),
            "memory-only restore failed: {}",
            String::from_utf8_lossy(&restore_out.stderr)
        );
        let restored_snapshot = snapshot_db(&rig.db_path());
        assert_eq!(
            restored_snapshot, pre_snapshot,
            "backup restore --memory-only must return the exact prior DB state"
        );
    }
    #[cfg(not(feature = "parity-clock"))]
    {
        // Without parity-clock's CliFixtureControl, verify the previewed backup archive's memory.db
        // matches the exact pre-migration state.
        let mut archive = zip::ZipArchive::new(fs::File::open(&backup_path).unwrap()).unwrap();
        let mut extracted = Vec::new();
        archive
            .by_name("memory.db")
            .unwrap()
            .read_to_end(&mut extracted)
            .unwrap();
        let extracted_path = rig.root.join("data/extracted-pre-migration.db");
        fs::write(&extracted_path, &extracted).unwrap();
        assert_eq!(snapshot_db(&extracted_path), pre_snapshot);
    }
}

#[test]
fn startup_imports_only_identified_traits_and_retries_an_older_social_snapshot() {
    let mut rig = ConsoleRig::new("social-trait-resume");
    let path = rig.root.join("data/social-v2.json");
    let mut source = json!({"conversations":{
        "group:7002":{
            "agentToken":GROUP_AGENT_TOKEN,
            "memberImpressions":{
                "5001":{"traits":["violet",CONSOLE_TOKEN,3],"lastSeenAt":41},
                "shared":{"traits":["unresolved"]}
            },
            "recentMessages":[
                {"sender":"shared","userId":"5001"},
                {"sender":"shared","userId":"5002"}
            ]
        },
        "private:7001":{
            "agentToken":OWNER_AGENT_TOKEN,
            "memberImpressions":{"7001":{"traits":["hazelnut"]}}
        }
    }});
    assert!(!rig.db_path().exists());
    for expected in [2, 3] {
        fs::write(&path, source.to_string()).unwrap();
        rig.start();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let social: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let group = &social["conversations"]["group:7002"];
            if group["memberImpressions"]["5001"]["traits"] == json!([CONSOLE_TOKEN, 3]) {
                assert_eq!(group["memberLastSeenAt"]["5001"], 41);
                assert_eq!(
                    group["memberImpressions"]["shared"]["traits"],
                    json!(["unresolved"])
                );
                assert_eq!(
                    social["conversations"]["private:7001"]["memberImpressions"],
                    json!({})
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "legacy social cleanup did not complete"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        let (status, body) = rig.http(
            "POST",
            "/api/memory/search",
            Some(CONSOLE_TOKEN),
            Some(GROUP_AGENT_TOKEN),
            Some(json!({"key":"group:7002","query":"hazelnut"})),
        );
        assert_eq!(
            status, 200,
            "concurrent search after social import failed: {body}"
        );
        assert!(!body.to_string().contains("hazelnut"));
        rig.stop();
        let db = Connection::open(rig.db_path()).unwrap();
        let count = |sql| db.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap();
        assert_eq!(count("SELECT COUNT(*) FROM memory"), expected);
        assert_eq!(count("SELECT COUNT(*) FROM memory WHERE owner_id='group:7002' AND subject='5001' AND content='violet'"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM memory WHERE owner_id='private:7001' AND subject='7001' AND content='hazelnut'"), 1);
        assert!(!rig.root.join("data/sessions.json").exists());
        assert!(!rig.root.join("data/locks/sessions.lock").exists());
        // Replay the pre-cleanup snapshot with one newly eligible trait.
        source["conversations"]["group:7002"]["memberImpressions"]["5001"]["traits"]
            .as_array_mut()
            .unwrap()
            .push(json!("orchid"));
    }
}

#[test]
fn interrupted_migration_resumes_from_last_id_without_duplicate_cards_or_backup() {
    let mut rig = ConsoleRig::new("migration-resume-e2e");
    let db_path = rig.db_path();
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(include_str!("../../her-memory/spec/memory-schema.sql"))
            .unwrap();
        for i in 1..=100 {
            conn.execute(
                "INSERT INTO memory(owner_type,owner_id,scope,kind,subject,content,tags,source,importance,archived,created_at)
                 VALUES('session','group:7002','group','fact',?1,?2,NULL,'unknown',0.5,0,?3)",
                params![format!("主题{i}"), format!("历史遗留记忆第{i}条"), i as i64 * 100],
            )
            .unwrap();
            let id = conn.last_insert_rowid();
            let seg = her_memory::segment(&format!("主题{i} 历史遗留记忆第{i}条")).join(" ");
            conn.execute(
                "INSERT INTO memory_fts(rowid, seg) VALUES(?1, ?2)",
                params![id, seg],
            )
            .unwrap();
        }
        // Add 20 impression rows mapping to 4 unique (person_id, scope) pairs (5 duplicates each).
        for i in 0..20 {
            let (owner_id, scope, person) = match i % 4 {
                0 => ("group:7002", "group", "5001"),
                1 => ("group:7002", "group", "5002"),
                2 => ("private:7001", "private", "7001"),
                _ => ("group:7002", "group", "5003"),
            };
            conn.execute(
                "INSERT INTO memory(owner_type,owner_id,scope,kind,subject,content,tags,source,importance,archived,created_at)
                 VALUES('session',?1,?2,'impression',?3,?4,NULL,'auto-digest',0.6,0,?5)",
                params![
                    owner_id,
                    scope,
                    person,
                    format!("人物{person}印象笔记{i}"),
                    20_000 + i as i64
                ],
            )
            .unwrap();
            let id = conn.last_insert_rowid();
            let seg = her_memory::segment(&format!("{person} 人物{person}印象笔记{i}")).join(" ");
            conn.execute(
                "INSERT INTO memory_fts(rowid, seg) VALUES(?1, ?2)",
                params![id, seg],
            )
            .unwrap();
        }
        conn.execute("PRAGMA user_version = 1", []).unwrap();
    }

    // Create a single pre-migration backup ZIP before simulating an interrupted batch run.
    let backup_dir = rig.root.join("backups/memory");
    fs::create_dir_all(&backup_dir).unwrap();
    let existing_backup = backup_dir.join("qqbot-2026-01-01T00-00-00.zip");
    fs::write(&existing_backup, b"synthetic-marker-zip").unwrap();
    let existing_backup_str = existing_backup.to_string_lossy().into_owned();

    // Prepare schema to v5 and step ONLY one provenance batch (50 of 120 rows), leaving an interrupted state.
    {
        let conn = her_memory::prepare_connection(Connection::open(&db_path).unwrap()).unwrap();
        let mut migrator = her_memory::MemoryMigrator::new(&conn)
            .unwrap()
            .with_batch_size(50);
        migrator.record_backup_path(&existing_backup_str).unwrap();
        let step1 = migrator.step().unwrap();
        assert_eq!(
            step1,
            her_memory::StepOutcome::Progressed {
                phase: her_memory::MigrationPhase::Provenance,
                processed: 50,
                last_id: 50,
            }
        );
        // Simulate an already-created card before interruption in initial_cards as well.
        let store = her_memory::MemoryStore::from_connection(conn, Some("private:7001".into()));
        let prov_count: i64 = store.migration_status().unwrap().provenance.last_id;
        assert_eq!(prov_count, 50);
    }

    // Start console: background migration resumes from last_id = 50 without creating a second backup.
    rig.start();

    // Verify admin-only POST /api/memory/migration/run rejects agent credentials (403).
    let (agent_run_status, _) = rig.http(
        "POST",
        "/api/memory/migration/run",
        Some(CONSOLE_TOKEN),
        Some(GROUP_AGENT_TOKEN),
        Some(json!({})),
    );
    assert_eq!(agent_run_status, 403);

    // Trigger/await completion cleanly via POST /api/memory/migration/run.
    let (run_status, run_body) = rig.http(
        "POST",
        "/api/memory/migration/run",
        Some(CONSOLE_TOKEN),
        None,
        Some(json!({})),
    );
    assert_eq!(
        run_status, 200,
        "POST /api/memory/migration/run failed: {run_body}"
    );
    assert_eq!(run_body["status"]["complete"], true, "{run_body}");
    assert_eq!(
        run_body["status"]["backupPath"],
        json!(existing_backup_str),
        "resumed migration must preserve existing backupPath"
    );

    let mem_backups: Vec<_> = fs::read_dir(&backup_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("zip"))
        .collect();
    assert_eq!(
        mem_backups.len(),
        1,
        "resumed migration must not create a duplicate backup ZIP"
    );

    // Verify all 120 memory rows survived, all 120 provenance rows exist (no duplicates), and 4 unique cards exist.
    let (people_status, people_body) =
        rig.http("GET", "/api/memory/people", Some(CONSOLE_TOKEN), None, None);
    assert_eq!(people_status, 200);
    assert_eq!(
        people_body["people"].as_array().unwrap().len(),
        4,
        "expected exactly 4 deduplicated person/scope cards: {people_body}"
    );

    rig.stop();
    let conn = Connection::open(&db_path).unwrap();
    let mem_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM memory", [], |r| r.get(0))
        .unwrap();
    let prov_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM memory_provenance", [], |r| r.get(0))
        .unwrap();
    let card_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM impression_cards", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mem_count, 120, "zero rows may be deleted");
    assert_eq!(prov_count, 120, "every row must have provenance");
    assert_eq!(card_count, 4, "zero duplicate impression cards");
}

#[test]
fn v6_database_migrates_to_v7_preserving_tables_and_enables_affinity_http_controls() {
    let mut rig = ConsoleRig::new("migration-v6-v7-e2e");
    let db_path = rig.db_path();
    {
        // Build a v6 database by opening at v7 then rolling back only the v7 DDL to v6.
        let conn = her_memory::prepare_connection(Connection::open(&db_path).unwrap()).unwrap();
        let store = her_memory::MemoryStore::from_connection(conn, Some("private:7001".into()));
        store
            .for_reader("group:7002")
            .save_card_version(&her_memory::DigestCardWrite {
                person_id: "5001",
                scope: "group:7002",
                summary: "喜欢在群里聊咖啡",
                provenance: "inference",
                pending: false,
                source_run: Some("digest:1"),
                evidence: &[her_memory::CardEvidenceInput {
                    conversation: "group:7002".into(),
                    scope: "group".into(),
                    message_seq: Some(1),
                    quote: "今天喝了耶加雪菲".into(),
                    owner_fact: false,
                }],
                superseded_evidence_ids: &[],
                clear_active: false,
            })
            .unwrap();
        store
            .for_reader("group:7002")
            .write_dated_event(&her_memory::NewDatedEvent {
                occurred_at: "2026-10-15",
                saved_at: Some(1_760_000_001_000),
                participants: &["5001".to_string()],
                summary: "讨论手冲咖啡豆",
                sources: &[],
                provenance: "inference",
                source_kind: "digest",
            })
            .unwrap();
        drop(store);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "DROP TABLE IF EXISTS affinity_scope_generations;
             DROP TABLE IF EXISTS person_affinity_updates;
             DROP TABLE IF EXISTS person_affinity;
             PRAGMA user_version = 6;",
        )
        .unwrap();
    }

    rig.start();

    // Agent credential must receive 403 on POST /api/memory/person/affinity.
    let (agent_status, _) = rig.http(
        "POST",
        "/api/memory/person/affinity",
        Some(CONSOLE_TOKEN),
        Some(GROUP_AGENT_TOKEN),
        Some(json!({"person": "5001", "scope": "group:7002", "action": "set", "score": 72})),
    );
    assert_eq!(agent_status, 403);

    // Admin reads initial neutral affinity on GET /api/memory/people and GET /api/memory/person.
    let (status, people) = rig.http("GET", "/api/memory/people", Some(CONSOLE_TOKEN), None, None);
    assert_eq!(status, 200, "{people}");
    assert_eq!(people["people"][0]["affinity"]["score"], 50);
    assert_eq!(people["people"][0]["affinity"]["band"], "普通");

    // Admin sets score to 85 (非常亲近), verifies version conflict 409, pins, and resets.
    let (status, set_res) = rig.http(
        "POST",
        "/api/memory/person/affinity",
        Some(CONSOLE_TOKEN),
        None,
        Some(json!({
            "person": "5001",
            "scope": "group:7002",
            "action": "set",
            "score": 85,
            "expectedVersion": 0
        })),
    );
    assert_eq!(status, 200, "{set_res}");
    assert_eq!(set_res["affinity"]["score"], 85);
    assert_eq!(set_res["affinity"]["band"], "非常亲近");
    assert_eq!(set_res["affinity"]["version"], 1);

    let (conflict_status, _) = rig.http(
        "POST",
        "/api/memory/person/affinity",
        Some(CONSOLE_TOKEN),
        None,
        Some(json!({
            "person": "5001",
            "scope": "group:7002",
            "action": "set",
            "score": 10,
            "expectedVersion": 0
        })),
    );
    assert_eq!(conflict_status, 409);

    let (bad_status, _) = rig.http(
        "POST",
        "/api/memory/person/affinity",
        Some(CONSOLE_TOKEN),
        None,
        Some(json!({
            "person": "5001",
            "scope": "group:7002",
            "action": "set",
            "score": 101
        })),
    );
    assert_eq!(bad_status, 400);

    let (status, pin_res) = rig.http(
        "POST",
        "/api/memory/person/affinity",
        Some(CONSOLE_TOKEN),
        None,
        Some(json!({
            "person": "5001",
            "scope": "group:7002",
            "action": "pin",
            "pinned": true,
            "expectedVersion": 1
        })),
    );
    assert_eq!(status, 200, "{pin_res}");
    assert_eq!(pin_res["affinity"]["pinned"], true);
    assert_eq!(pin_res["affinity"]["version"], 2);

    let (status, reset_res) = rig.http(
        "POST",
        "/api/memory/person/affinity",
        Some(CONSOLE_TOKEN),
        None,
        Some(json!({
            "person": "5001",
            "scope": "group:7002",
            "action": "reset",
            "expectedVersion": 2
        })),
    );
    assert_eq!(status, 200, "{reset_res}");
    assert_eq!(reset_res["affinity"]["score"], 50);
    assert_eq!(reset_res["affinity"]["band"], "普通");
    assert_eq!(reset_res["affinity"]["pinned"], true);
    assert_eq!(reset_res["affinity"]["version"], 3);

    let (status, detail) = rig.http(
        "GET",
        "/api/memory/person?person=5001&scope=group:7002",
        Some(CONSOLE_TOKEN),
        None,
        None,
    );
    assert_eq!(status, 200, "{detail}");
    assert_eq!(detail["affinity"]["score"], 50);
    assert_eq!(detail["affinity"]["band"], "普通");
    assert_eq!(detail["affinity"]["pinned"], true);
    assert_eq!(detail["affinity"]["version"], 3);

    rig.stop();
    let conn = Connection::open(&db_path).unwrap();
    let user_version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(user_version, her_memory::SCHEMA_VERSION);
    let event_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM dated_events", [], |r| r.get(0))
        .unwrap();
    let card_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM impression_cards", [], |r| r.get(0))
        .unwrap();
    assert_eq!(event_count, 1, "v6 dated_events must survive v7 migration");
    assert_eq!(
        card_count, 1,
        "v6 impression_cards must survive v7 migration"
    );
}
