//! Admin-only console JSON routes for Async worker `Hand` `Skill` library
//! (`GET /api/skills`, `POST /api/skills/{probe,approve,reject,rollback}`).
//! Mounted behind the console front (`AdminCaller`: Host, credential, JSON and Origin checks,
//! 1 MiB body limit on POSTs); storage, gating, and activation live in `hand_skills.rs`.

use crate::console_front::{json_response, parse_json_object, AdminCaller};
use crate::hand_skills::{
    self, CandidateKind, ExecutionContext, ProbeCase, ProposeProbeRequest, SandboxKind,
    SkillScript, MAX_PROBES_PER_ROUND,
};
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn is_route(path: &str) -> bool {
    is_route_for("GET", path) || is_route_for("POST", path)
}

pub fn is_route_for(method: &str, path: &str) -> bool {
    matches!(
        (method, path),
        ("GET", "/api/skills")
            | ("POST", "/api/skills/probe")
            | ("POST", "/api/skills/approve")
            | ("POST", "/api/skills/reject")
            | ("POST", "/api/skills/rollback")
    )
}

fn parse_sandbox_kind(raw: &str) -> Result<SandboxKind, (u16, String)> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "linux_worker_vm" | "linuxworkervm" => Ok(SandboxKind::LinuxWorkerVm),
        "phone_workflow" | "phoneworkflow" => Ok(SandboxKind::PhoneWorkflow),
        _ => Err((
            400,
            "sandboxKind must be 'linux_worker_vm' or 'phone_workflow'".to_string(),
        )),
    }
}

fn parse_execution_context(obj: &Value) -> Result<ExecutionContext, (u16, String)> {
    let Some(raw) = obj.get("executionContext") else {
        return Err((400, "executionContext is required".to_string()));
    };
    if let Some(s) = raw.as_str() {
        return match s.trim().to_ascii_lowercase().as_str() {
            "live_qq_turn" | "liveqqturn" => Ok(ExecutionContext::LiveQqTurn),
            _ => Err((
                400,
                "string executionContext must be 'live_qq_turn'".to_string(),
            )),
        };
    }
    let Some(map) = raw.as_object() else {
        return Err((400, "executionContext must be an object or string".to_string()));
    };
    let kind = map
        .get("kind")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match kind.as_str() {
        "live_qq_turn" | "liveqqturn" => Ok(ExecutionContext::LiveQqTurn),
        "async_worker_hand" | "asyncworkerhand" => {
            let task_id = map
                .get("taskId")
                .or_else(|| map.get("task_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "AsyncWorkerHand requires non-empty taskId".to_string()))?;
            let sandbox_raw = map
                .get("sandboxKind")
                .or_else(|| map.get("sandbox_kind"))
                .and_then(Value::as_str)
                .ok_or_else(|| (400, "AsyncWorkerHand requires sandboxKind".to_string()))?;
            let sandbox_kind = parse_sandbox_kind(sandbox_raw)?;
            Ok(ExecutionContext::AsyncWorkerHand {
                task_id: task_id.to_string(),
                sandbox_kind,
            })
        }
        _ => Err((
            400,
            "executionContext.kind must be 'live_qq_turn' or 'async_worker_hand'".to_string(),
        )),
    }
}

fn parse_candidate_kind(obj: &Value) -> Result<CandidateKind, (u16, String)> {
    let Some(raw) = obj.get("candidateKind") else {
        return Ok(CandidateKind::Domain);
    };
    let Some(s) = raw.as_str() else {
        return Err((400, "candidateKind must be a string".to_string()));
    };
    match s.trim().to_ascii_lowercase().as_str() {
        "invariant" => Ok(CandidateKind::Invariant),
        "domain" => Ok(CandidateKind::Domain),
        _ => Err((
            400,
            "candidateKind must be 'invariant' or 'domain'".to_string(),
        )),
    }
}

fn parse_probe_request(obj: &Value) -> Result<ProposeProbeRequest, (u16, String)> {
    let execution_context = parse_execution_context(obj)?;
    let skill_id = obj
        .get("skillId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let candidate_kind = parse_candidate_kind(obj)?;
    let max_probes = match obj.get("maxProbes") {
        None | Some(Value::Null) => MAX_PROBES_PER_ROUND,
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| (400, "maxProbes must be a non-negative integer".to_string()))?,
    };
    let summary = obj
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let rationale = obj
        .get("rationale")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let problem_tag = obj
        .get("problemTag")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let skill_md = obj
        .get("skillMd")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let experience_md = obj
        .get("experienceMd")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let scripts = match obj.get("scripts") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| (400, "each script requires a string name".to_string()))?
                    .to_string();
                let content = item
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| (400, "each script requires string content".to_string()))?
                    .to_string();
                out.push(SkillScript { name, content });
            }
            out
        }
        Some(_) => return Err((400, "scripts must be an array".to_string())),
    };

    let probe_cases = match obj.get("probeCases") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let case: ProbeCase = serde_json::from_value(item.clone())
                    .map_err(|_| (400, "invalid probeCases entry".to_string()))?;
                out.push(case);
            }
            out
        }
        Some(_) => return Err((400, "probeCases must be an array".to_string())),
    };

    let probe_endpoint = obj
        .get("probeEndpoint")
        .and_then(Value::as_str)
        .map(str::to_string);
    let model_route = obj
        .get("modelRoute")
        .and_then(Value::as_str)
        .unwrap_or("local-worker")
        .to_string();
    let model_id = obj
        .get("modelId")
        .and_then(Value::as_str)
        .unwrap_or("worker-model")
        .to_string();

    Ok(ProposeProbeRequest {
        execution_context,
        skill_id,
        candidate_kind,
        max_probes,
        summary,
        rationale,
        problem_tag,
        skill_md,
        experience_md,
        scripts,
        probe_cases,
        probe_endpoint,
        model_route,
        model_id,
    })
}

fn require_skill_id(obj: &Value) -> Result<String, (u16, String)> {
    obj.get("skillId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| (400, "skillId is required".to_string()))
}

pub fn route(
    caller: AdminCaller<'_>,
    method: &str,
    path: &str,
    query: &HashMap<String, String>,
    body: &str,
) -> (u16, &'static str, String) {
    let context = caller.context();
    let result = match (method, path) {
        ("GET", "/api/skills") => {
            let cfg = context
                .load_config_document()
                .unwrap_or_else(|_| json!({}));
            let redacted_cfg = crate::model_view::with_blacklist(context, &cfg);
            hand_skills::list(
                context,
                &redacted_cfg,
                query.get("status").map(String::as_str),
                query.get("kind").map(String::as_str),
            )
        }
        ("POST", "/api/skills/probe") => parse_json_object(body)
            .and_then(|b| parse_probe_request(&b))
            .and_then(|req| hand_skills::propose_probe_compose(context, req))
            .map(|skill| json!({ "ok": true, "skill": skill })),
        ("POST", "/api/skills/approve") => parse_json_object(body)
            .and_then(|b| require_skill_id(&b))
            .and_then(|id| hand_skills::approve(context, &id))
            .map(|skill| json!({ "ok": true, "skill": skill })),
        ("POST", "/api/skills/reject") => parse_json_object(body)
            .and_then(|b| {
                let id = require_skill_id(&b)?;
                let reason = b
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Ok((id, reason))
            })
            .and_then(|(id, reason)| hand_skills::reject(context, &id, reason.as_deref()))
            .map(|skill| json!({ "ok": true, "skill": skill })),
        ("POST", "/api/skills/rollback") => parse_json_object(body)
            .and_then(|b| require_skill_id(&b))
            .and_then(|id| hand_skills::rollback(context, &id))
            .map(|skill| json!({ "ok": true, "skill": skill })),
        _ => Err((404, "unknown hand skill route".to_string())),
    };
    json_response(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console_front::{route_policy, AdminCaller, AgentPolicy, BodyLimit};
    use crate::runtime::RuntimeContext;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture {
        root: PathBuf,
        context: RuntimeContext,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
                "her-536-console-{label}-{}-{}-{n}",
                std::process::id(),
                crate::parity_clock::now_ms()
            )));
            for dir in ["config", "data", "resources"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            std::fs::write(
                root.join("config/config.json"),
                json!({
                    "consoleToken": "fixture-console-token-536",
                    "ownerQQ": 8808,
                    "allow": {"groups": [420042], "private": [8808]}
                })
                .to_string(),
            )
            .unwrap();
            std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
            std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
            std::fs::write(
                root.join("dependencies.json"),
                r#"{"model":"http://127.0.0.1:11434","onebot":"http://127.0.0.1:1"}"#,
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            Self { root, context }
        }
    }

    #[test]
    fn route_policy_requires_admin_and_body_limit_for_skill_endpoints() {
        let get_policy = route_policy("GET", "/api/skills").expect("GET /api/skills policy");
        assert!(matches!(get_policy.agent, AgentPolicy::AdminOnly(_)));
        assert_eq!(get_policy.body_limit, BodyLimit::None);
        assert!(route_policy("POST", "/api/skills").is_none());

        for post_path in [
            "/api/skills/probe",
            "/api/skills/approve",
            "/api/skills/reject",
            "/api/skills/rollback",
        ] {
            let policy = route_policy("POST", post_path).expect("POST skill policy");
            assert!(matches!(policy.agent, AgentPolicy::AdminOnly(_)));
            assert_eq!(policy.body_limit, BodyLimit::Max1Mb);
            assert!(route_policy("GET", post_path).is_none());
        }
    }

    #[test]
    fn skill_console_routes_probe_list_approve_reject_and_rollback() {
        let fix = Fixture::new("routes");
        let caller = AdminCaller::new(&fix.context);

        let (st_bad, _, _) = route(caller, "POST", "/api/skills/probe", &HashMap::new(), "[]");
        assert_eq!(st_bad, 400);

        let (st_live, _, body_live) = route(
            caller,
            "POST",
            "/api/skills/probe",
            &HashMap::new(),
            &json!({
                "executionContext": { "kind": "live_qq_turn" },
                "skillId": "blocked-live",
                "candidateKind": "invariant",
                "maxProbes": 2,
                "summary": "Should be refused in LiveQqTurn"
            })
            .to_string(),
        );
        assert_eq!(st_live, 403, "{body_live}");

        let (st_probe, _, body_probe) = route(
            caller,
            "POST",
            "/api/skills/probe",
            &HashMap::new(),
            &json!({
                "executionContext": {
                    "kind": "async_worker_hand",
                    "taskId": "task-linux-1",
                    "sandboxKind": "linux_worker_vm"
                },
                "skillId": "vm-check",
                "candidateKind": "invariant",
                "maxProbes": 2,
                "summary": "Check git status cleanly",
                "rationale": "Prevent dirty state",
                "skillMd": "# VM Check\nRun scripts/check.sh",
                "experienceMd": "## Findings\nClean status check works.",
                "scripts": [{ "name": "check.sh", "content": "#!/bin/sh\ngit status --short\n" }],
                "probeCases": [{
                    "caseId": "c1",
                    "prompt": "clean repo",
                    "expectedSignal": "ok",
                    "baselinePassed": false,
                    "candidatePassed": true,
                    "observation": "detected clean status"
                }]
            })
            .to_string(),
        );
        assert_eq!(st_probe, 200, "{body_probe}");
        let probe_val: Value = serde_json::from_str(&body_probe).unwrap();
        assert_eq!(probe_val["skill"]["status"], "pending");

        let (st_list0, _, body_list0) =
            route(caller, "GET", "/api/skills", &HashMap::new(), "");
        assert_eq!(st_list0, 200, "{body_list0}");
        let list0: Value = serde_json::from_str(&body_list0).unwrap();
        assert_eq!(list0["activeCount"], 0);
        assert_eq!(list0["activeSkillIndex"], "");

        let (st_app, _, body_app) = route(
            caller,
            "POST",
            "/api/skills/approve",
            &HashMap::new(),
            &json!({ "skillId": "vm-check" }).to_string(),
        );
        assert_eq!(st_app, 200, "{body_app}");
        assert_eq!(
            serde_json::from_str::<Value>(&body_app).unwrap()["skill"]["status"],
            "approved"
        );

        let (st_rb, _, body_rb) = route(
            caller,
            "POST",
            "/api/skills/rollback",
            &HashMap::new(),
            &json!({ "skillId": "vm-check" }).to_string(),
        );
        assert_eq!(st_rb, 200, "{body_rb}");
        assert_eq!(
            serde_json::from_str::<Value>(&body_rb).unwrap()["skill"]["status"],
            "rolled_back"
        );

        let (st_probe2, _, body_probe2) = route(
            caller,
            "POST",
            "/api/skills/probe",
            &HashMap::new(),
            &json!({
                "executionContext": {
                    "kind": "async_worker_hand",
                    "taskId": "task-phone-2",
                    "sandboxKind": "phone_workflow"
                },
                "skillId": "phone-scroll",
                "candidateKind": "domain",
                "maxProbes": 1,
                "summary": "Scroll safely on phone",
                "skillMd": "# Phone Scroll\nSwipe carefully.",
                "experienceMd": "## Findings\nAvoid edge swipe.",
                "probeCases": [{
                    "caseId": "p1",
                    "prompt": "scroll feed",
                    "expectedSignal": "ok",
                    "baselinePassed": false,
                    "candidatePassed": true,
                    "observation": "avoids edge swipe"
                }]
            })
            .to_string(),
        );
        assert_eq!(st_probe2, 200, "{body_probe2}");

        let (st_rej, _, body_rej) = route(
            caller,
            "POST",
            "/api/skills/reject",
            &HashMap::new(),
            &json!({ "skillId": "phone-scroll", "reason": "not needed" }).to_string(),
        );
        assert_eq!(st_rej, 200, "{body_rej}");
        assert_eq!(
            serde_json::from_str::<Value>(&body_rej).unwrap()["skill"]["status"],
            "rejected"
        );
    }
}
