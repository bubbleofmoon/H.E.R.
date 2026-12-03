//! Blind A/B evaluation console JSON routes (`/api/eval/ab*`).
//! Mounted behind the console front (`RoutePolicy::admin`); storage lives in `eval/ab.rs`.

use crate::console_front::AdminCaller;
use crate::eval::ab::{
    create_session, list_sessions, reveal_session, vote_session, AbVote, NewAbSession,
};
use crate::eval::validate_local_endpoint;
use serde_json::{json, Value};
use std::collections::HashMap;

const JSON_TYPE: &str = "application/json; charset=utf-8";

pub fn is_route(path: &str) -> bool {
    is_route_for("GET", path) || is_route_for("POST", path)
}

pub fn is_route_for(method: &str, path: &str) -> bool {
    matches!(
        (method, path),
        ("GET", "/api/eval/ab")
            | ("POST", "/api/eval/ab/session")
            | ("POST", "/api/eval/ab/vote")
            | ("POST", "/api/eval/ab/reveal")
    )
}

fn parse_object(body: &str) -> Result<Value, (u16, String)> {
    match serde_json::from_str::<Value>(body) {
        Ok(value) if value.is_object() => Ok(value),
        _ => Err((400, "body must be a JSON object".to_string())),
    }
}

fn string_field<'a>(obj: &'a Value, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or("")
}

pub fn route(
    caller: AdminCaller<'_>,
    method: &str,
    path: &str,
    query: &HashMap<String, String>,
    body: &str,
) -> (u16, &'static str, String) {
    let root = caller.context().runtime_root();
    let result = match (method, path) {
        ("GET", "/api/eval/ab") => {
            list_sessions(root, query.get("sessionId").map(String::as_str))
        }
        ("POST", "/api/eval/ab/session") => parse_object(body).and_then(|obj| {
            for field in ["endpoint", "modelEndpoint", "baseUrl"] {
                if let Some(raw) = obj.get(field).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                    validate_local_endpoint(raw).map_err(|err| (400, err))?;
                }
            }
            let seed = obj.get("seed").and_then(Value::as_u64).unwrap_or(1);
            create_session(
                root,
                NewAbSession {
                    title: string_field(&obj, "title").to_string(),
                    prompt: string_field(&obj, "prompt").to_string(),
                    candidate_a_label: string_field(&obj, "candidateALabel").to_string(),
                    candidate_a_output: string_field(&obj, "candidateAOutput").to_string(),
                    candidate_b_label: string_field(&obj, "candidateBLabel").to_string(),
                    candidate_b_output: string_field(&obj, "candidateBOutput").to_string(),
                    seed,
                },
            )
        }),
        ("POST", "/api/eval/ab/vote") => parse_object(body).and_then(|obj| {
            let sid = string_field(&obj, "sessionId");
            let vote_raw = string_field(&obj, "vote");
            let vote = AbVote::parse(vote_raw)
                .ok_or_else(|| (400, "vote must be left, right, or tie".to_string()))?;
            vote_session(root, sid, vote)
        }),
        ("POST", "/api/eval/ab/reveal") => parse_object(body).and_then(|obj| {
            let sid = string_field(&obj, "sessionId");
            reveal_session(root, sid)
        }),
        _ => Err((404, "unknown eval route".to_string())),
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
    use crate::runtime::RuntimeContext;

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
            let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
                "her-535-console-{label}-{}-{}",
                std::process::id(),
                crate::parity_clock::now_ms()
            )));
            for dir in ["config", "data", "resources"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            std::fs::write(
                root.join("config/config.json"),
                json!({
                    "consoleToken": "fixture-console-token-535",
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
                r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            Self { root, context }
        }
    }

    #[test]
    fn route_policy_requires_admin_for_eval_ab_endpoints() {
        let get_policy = route_policy("GET", "/api/eval/ab").expect("GET /api/eval/ab policy");
        assert!(matches!(get_policy.agent, AgentPolicy::AdminOnly(_)));
        assert!(route_policy("POST", "/api/eval/ab").is_none());

        for path in [
            "/api/eval/ab/session",
            "/api/eval/ab/vote",
            "/api/eval/ab/reveal",
        ] {
            let post_policy = route_policy("POST", path).expect("POST eval ab policy");
            assert!(matches!(post_policy.agent, AgentPolicy::AdminOnly(_)));
            assert_eq!(post_policy.body_limit, BodyLimit::Max1Mb);
            assert!(route_policy("GET", path).is_none());
        }
    }

    #[test]
    fn eval_ab_routes_enforce_blinding_vote_reveal_and_local_only() {
        let fix = Fixture::new("routes");
        let caller = AdminCaller::new(&fix.context);

        let (st_bad_endpoint, _, _) = route(
            caller,
            "POST",
            "/api/eval/ab/session",
            &HashMap::new(),
            &json!({
                "prompt": "test",
                "candidateAOutput": "A",
                "candidateBOutput": "B",
                "endpoint": "https://api.example.com/v1"
            })
            .to_string(),
        );
        assert_eq!(st_bad_endpoint, 400);

        let (st_create, _, body_create) = route(
            caller,
            "POST",
            "/api/eval/ab/session",
            &HashMap::new(),
            &json!({
                "title": "greeting",
                "prompt": "早上好",
                "candidateALabel": "v1",
                "candidateAOutput": "早安！",
                "candidateBLabel": "v2",
                "candidateBOutput": "早呀，今天打算做什么？",
                "seed": 99
            })
            .to_string(),
        );
        assert_eq!(st_create, 200, "{body_create}");
        let created: serde_json::Value = serde_json::from_str(&body_create).unwrap();
        let sid = created["session"]["id"].as_str().unwrap().to_string();
        assert!(created["session"].get("leftIsA").is_none());

        let (st_vote, _, body_vote) = route(
            caller,
            "POST",
            "/api/eval/ab/vote",
            &HashMap::new(),
            &json!({"sessionId": sid, "vote": "right"}).to_string(),
        );
        assert_eq!(st_vote, 200, "{body_vote}");

        let (st_reveal, _, body_reveal) = route(
            caller,
            "POST",
            "/api/eval/ab/reveal",
            &HashMap::new(),
            &json!({"sessionId": sid}).to_string(),
        );
        assert_eq!(st_reveal, 200, "{body_reveal}");
        let revealed: serde_json::Value = serde_json::from_str(&body_reveal).unwrap();
        assert_eq!(revealed["session"]["revealed"], true);
        assert!(revealed["session"]["winner"].is_string());
    }
}
