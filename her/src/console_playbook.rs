//! Playbook proposal console JSON routes (`GET /api/playbooks/proposals`,
//! `POST /api/playbooks/{propose,approve,reject,rollback}`).
//! Mounted behind the console front (`AdminCaller`: Host, credential, JSON and Origin checks,
//! 1 MiB body limit on POSTs); storage, gating, and activation live in `playbook.rs`.

use crate::console_front::AdminCaller;
use serde_json::{json, Value};
use std::collections::HashMap;

const JSON_TYPE: &str = "application/json; charset=utf-8";

pub fn is_route(path: &str) -> bool {
    is_route_for("GET", path) || is_route_for("POST", path)
}

pub fn is_route_for(method: &str, path: &str) -> bool {
    matches!(
        (method, path),
        ("GET", "/api/playbooks/proposals")
            | ("POST", "/api/playbooks/propose")
            | ("POST", "/api/playbooks/approve")
            | ("POST", "/api/playbooks/reject")
            | ("POST", "/api/playbooks/rollback")
    )
}

pub fn route(
    caller: AdminCaller<'_>,
    method: &str,
    path: &str,
    query: &HashMap<String, String>,
    body: &str,
) -> (u16, &'static str, String) {
    let context = caller.context();
    let object = || -> Result<Value, (u16, String)> {
        match serde_json::from_str::<Value>(body) {
            Ok(value) if value.is_object() => Ok(value),
            _ => Err((400, "body must be a JSON object".to_string())),
        }
    };
    let result = match (method, path) {
        ("GET", "/api/playbooks/proposals") => crate::playbook::list(
            context,
            query.get("target").map(String::as_str),
            query.get("status").map(String::as_str),
        ),
        ("POST", "/api/playbooks/propose") => {
            object().and_then(|b| crate::playbook::propose(context, &b))
        }
        ("POST", "/api/playbooks/approve") => {
            object().and_then(|b| crate::playbook::approve(caller, &b))
        }
        ("POST", "/api/playbooks/reject") => {
            object().and_then(|b| crate::playbook::reject(context, &b))
        }
        ("POST", "/api/playbooks/rollback") => {
            object().and_then(|b| crate::playbook::rollback(caller, &b))
        }
        _ => Err((404, "unknown playbook route".to_string())),
    };
    match result {
        Ok(value) => (200, JSON_TYPE, value.to_string()),
        Err((status, message)) => failure(status, &message),
    }
}

fn failure(status: u16, message: &str) -> (u16, &'static str, String) {
    (status, JSON_TYPE, json!({"ok": false, "error": message}).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console_front::{route_policy, AdminCaller, AgentPolicy, BodyLimit};
    use crate::harness::one_shot::{install_test_model, Job, ModelError, OneShot};
    use crate::runtime::RuntimeContext;
    use std::sync::Arc;

    struct Fixture {
        root: std::path::PathBuf,
        context: RuntimeContext,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
                "her-534-console-{label}-{}-{}-{n}",
                std::process::id(),
                crate::parity_clock::now_ms()
            )));
            for dir in ["config", "data", "resources"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            std::fs::write(
                root.join("config/config.json"),
                json!({
                    "consoleToken": "fixture-console-token-534",
                    "ownerQQ": 8808,
                    "allow": {"groups": [420042], "private": [8808]},
                    "harness": {
                        "routes": [{"id": "local-planner", "model": "local-qwen"}]
                    }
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

    struct OkOfflineModel;
    impl OneShot for OkOfflineModel {
        fn complete(&self, _system: &str, _input: &str) -> Result<String, ModelError> {
            Ok(json!({
                "approved": true,
                "reason": "safe Tier 2 adjustment",
                "problemTag": "tone",
                "predictedOutcome": "natural tone"
            })
            .to_string())
        }
    }

    #[test]
    fn route_policy_requires_admin_and_body_limit_for_playbook_endpoints() {
        let get_policy =
            route_policy("GET", "/api/playbooks/proposals").expect("GET proposals policy");
        assert!(matches!(get_policy.agent, AgentPolicy::AdminOnly(_)));
        assert_eq!(get_policy.body_limit, BodyLimit::None);
        assert!(route_policy("POST", "/api/playbooks/proposals").is_none());

        for post_path in [
            "/api/playbooks/propose",
            "/api/playbooks/approve",
            "/api/playbooks/reject",
            "/api/playbooks/rollback",
        ] {
            let policy = route_policy("POST", post_path).expect("POST playbook policy");
            assert!(matches!(policy.agent, AgentPolicy::AdminOnly(_)));
            assert_eq!(policy.body_limit, BodyLimit::Max1Mb);
            assert!(route_policy("GET", post_path).is_none());
        }
    }

    #[test]
    fn playbook_console_routes_propose_approve_rollback_and_reject() {
        let fix = Fixture::new("routes");
        install_test_model(&fix.context, Job::PlaybookOffline, Arc::new(OkOfflineModel));
        let caller = AdminCaller::new(&fix.context);

        let (st_bad, _, _) = route(caller, "POST", "/api/playbooks/propose", &HashMap::new(), "[]");
        assert_eq!(st_bad, 400);

        let (st_prop, _, body_prop) = route(
            caller,
            "POST",
            "/api/playbooks/propose",
            &HashMap::new(),
            &json!({
                "target": "prompt.notAClerk",
                "proposedText": "保持日常聊天感，不做客服式回复。",
                "rationale": "natural chat tone",
                "inputOrigin": "real_eval_set"
            })
            .to_string(),
        );
        assert_eq!(st_prop, 200, "{body_prop}");
        let prop_val: Value = serde_json::from_str(&body_prop).unwrap();
        let id = prop_val["proposal"]["id"].as_str().unwrap().to_string();
        assert_eq!(prop_val["proposal"]["status"], "pending");

        let (st_list, _, body_list) = route(
            caller,
            "GET",
            "/api/playbooks/proposals",
            &HashMap::from([("status".to_string(), "pending".to_string())]),
            "",
        );
        assert_eq!(st_list, 200, "{body_list}");
        let list_val: Value = serde_json::from_str(&body_list).unwrap();
        assert_eq!(list_val["proposals"].as_array().unwrap().len(), 1);

        let (st_app, _, body_app) = route(
            caller,
            "POST",
            "/api/playbooks/approve",
            &HashMap::new(),
            &json!({"id": id}).to_string(),
        );
        assert_eq!(st_app, 200, "{body_app}");
        assert_eq!(
            serde_json::from_str::<Value>(&body_app).unwrap()["proposal"]["status"],
            "approved"
        );

        let (st_rb, _, body_rb) = route(
            caller,
            "POST",
            "/api/playbooks/rollback",
            &HashMap::new(),
            &json!({"id": id}).to_string(),
        );
        assert_eq!(st_rb, 200, "{body_rb}");
        assert_eq!(
            serde_json::from_str::<Value>(&body_rb).unwrap()["proposal"]["status"],
            "rolled_back"
        );

        let (st_prop2, _, body_prop2) = route(
            caller,
            "POST",
            "/api/playbooks/propose",
            &HashMap::new(),
            &json!({
                "target": "prompt.proactive",
                "proposedText": "只和熟人自然开启日常话题。",
                "rationale": "scoped proactive tone",
                "inputOrigin": "real_eval_set"
            })
            .to_string(),
        );
        assert_eq!(st_prop2, 200, "{body_prop2}");
        let id2 = serde_json::from_str::<Value>(&body_prop2).unwrap()["proposal"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (st_rej, _, body_rej) = route(
            caller,
            "POST",
            "/api/playbooks/reject",
            &HashMap::new(),
            &json!({"id": id2, "reason": "not needed"}).to_string(),
        );
        assert_eq!(st_rej, 200, "{body_rej}");
        assert_eq!(
            serde_json::from_str::<Value>(&body_rej).unwrap()["proposal"]["status"],
            "rejected"
        );
    }
}
