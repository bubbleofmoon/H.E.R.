//! Evolution ledger console JSON routes (`GET /api/evolution/ledger`, `GET /api/evolution/summary`).
//! Mounted behind the console front (Host, credential, JSON and Origin checks, audit);
//! storage and bounded read-back live in `evolution_ledger.rs`.

use crate::console_front::{json_response, AdminCaller};
use crate::evolution_ledger::{self, LedgerQuery, LEDGER_MAX_ENTRIES};
use serde_json::json;
use std::collections::HashMap;

const DEFAULT_LIMIT: usize = 50;

pub fn is_route(path: &str) -> bool {
    is_route_for("GET", path)
}

pub fn is_route_for(method: &str, path: &str) -> bool {
    matches!(
        (method, path),
        ("GET", "/api/evolution/ledger") | ("GET", "/api/evolution/summary")
    )
}

fn parse_limit(query: &HashMap<String, String>) -> Result<usize, (u16, String)> {
    let Some(raw) = query.get("limit").map(String::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(DEFAULT_LIMIT);
    };
    let parsed = raw
        .parse::<usize>()
        .map_err(|_| (400, "limit must be a non-negative integer".to_string()))?;
    Ok(parsed.min(LEDGER_MAX_ENTRIES))
}

pub fn route(
    caller: AdminCaller<'_>,
    method: &str,
    path: &str,
    query: &HashMap<String, String>,
    _body: &str,
) -> (u16, &'static str, String) {
    let context = caller.context();
    let result = match (method, path) {
        ("GET", "/api/evolution/ledger") => parse_limit(query).and_then(|limit| {
            let filter = LedgerQuery {
                target_id: query.get("targetId").map(String::as_str),
                problem_tag: query.get("problemTag").map(String::as_str),
                status: query.get("status").map(String::as_str),
                model_route: query.get("modelRoute").map(String::as_str),
                tier: query.get("tier").map(String::as_str),
                limit: Some(limit),
            };
            let (entries, total, rejections) = evolution_ledger::query_entries(context, &filter)?;
            Ok(json!({
                "ok": true,
                "entries": entries,
                "total": total,
                "limit": limit,
                "recentRejections": rejections,
            }))
        }),
        ("GET", "/api/evolution/summary") => evolution_ledger::summarize(context),
        _ => Err((404, "unknown evolution route".to_string())),
    };
    json_response(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console_front::{route_policy, AdminCaller, AgentPolicy};
    use crate::evolution_ledger::{
        compute_edit_fingerprint, record_entry, LedgerStatus, LedgerTier, NewLedgerEntry,
        LEDGER_MAX_ENTRIES,
    };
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
                "her-531-console-{label}-{}-{}",
                std::process::id(),
                crate::parity_clock::now_ms()
            )));
            for dir in ["config", "data", "resources"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            std::fs::write(
                root.join("config/config.json"),
                json!({
                    "consoleToken": "fixture-console-token-531",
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
    fn route_policy_requires_admin_for_evolution_endpoints() {
        for path in ["/api/evolution/ledger", "/api/evolution/summary"] {
            let policy = route_policy("GET", path).expect("evolution route must have policy");
            assert!(
                matches!(policy.agent, AgentPolicy::AdminOnly(_)),
                "evolution route must be AdminOnly: {path}"
            );
            assert!(route_policy("POST", path).is_none());
        }
    }

    #[test]
    fn ledger_and_summary_routes_filter_and_bound_results() {
        let fix = Fixture::new("routes");
        for (idx, (target, tag, status, route_name)) in [
            ("p1", "tone-drift", LedgerStatus::Accepted, "local-planner"),
            ("p1", "safety", LedgerStatus::Rejected, "cloud-main"),
            ("p2", "tone-drift", LedgerStatus::Reverted, "cloud-main"),
        ]
        .into_iter()
        .enumerate()
        {
            let patch = json!({"notes": format!("note-{idx}")});
            record_entry(
                &fix.context,
                NewLedgerEntry {
                    created_at_ms: Some(1000 + idx as i64),
                    round: None,
                    tier: LedgerTier::Tier1Persona,
                    target_kind: "persona".to_string(),
                    target_id: target.to_string(),
                    problem_tag: tag.to_string(),
                    status,
                    edit_summary: format!("notes: note-{idx}"),
                    edit_fingerprint: compute_edit_fingerprint(target, "notes", &patch),
                    rationale: "reason".to_string(),
                    predicted_outcome: "pred".to_string(),
                    observed_outcome: "obs".to_string(),
                    model_route: route_name.to_string(),
                    model_id: format!("model-{route_name}"),
                    version_before: Some(1),
                    version_after: Some(2),
                    suggestion_id: Some(format!("ps{}", idx + 1)),
                    gate_summary: None,
                },
            )
            .unwrap();
        }

        let caller = AdminCaller::new(&fix.context);
        let query = HashMap::from([
            ("targetId".to_string(), "p1".to_string()),
            ("modelRoute".to_string(), "cloud-main".to_string()),
            ("status".to_string(), "rejected".to_string()),
            ("limit".to_string(), "10".to_string()),
        ]);
        let (st, _, body) = route(caller, "GET", "/api/evolution/ledger", &query, "");
        assert_eq!(st, 200, "{body}");
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["total"], 1);
        assert_eq!(parsed["entries"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["entries"][0]["model_route"], "cloud-main");
        assert_eq!(parsed["entries"][0]["problem_tag"], "safety");

        // Excessive limit is clamped to LEDGER_MAX_ENTRIES.
        let (st_cap, _, body_cap) = route(
            caller,
            "GET",
            "/api/evolution/ledger",
            &HashMap::from([("limit".to_string(), "99999".to_string())]),
            "",
        );
        assert_eq!(st_cap, 200, "{body_cap}");
        let cap_parsed: serde_json::Value = serde_json::from_str(&body_cap).unwrap();
        assert_eq!(cap_parsed["limit"], LEDGER_MAX_ENTRIES);

        // Invalid limit returns 400.
        let (st_bad, _, _) = route(
            caller,
            "GET",
            "/api/evolution/ledger",
            &HashMap::from([("limit".to_string(), "abc".to_string())]),
            "",
        );
        assert_eq!(st_bad, 400);

        let (st_sum, _, body_sum) =
            route(caller, "GET", "/api/evolution/summary", &HashMap::new(), "");
        assert_eq!(st_sum, 200, "{body_sum}");
        let sum_parsed: serde_json::Value = serde_json::from_str(&body_sum).unwrap();
        assert_eq!(sum_parsed["ok"], true);
        assert_eq!(sum_parsed["totalEntries"], 3);
        assert_eq!(sum_parsed["byModelRoute"]["cloud-main"], 2);
        assert_eq!(sum_parsed["byModelRoute"]["local-planner"], 1);
    }

    #[test]
    fn evolution_routes_scrub_secrets_and_blacklist_in_ledger_and_summary() {
        let fix = Fixture::new("scrub");
        std::fs::write(
            fix.root.join("config/model-text-blacklist.json"),
            r#"{"strip":["SENSITIVE_CHAT_QUOTE"]}"#,
        )
        .unwrap();
        std::fs::write(fix.root.join("config/harness-api-key"), "secret-key-evolution-531").unwrap();

        let patch = json!({"notes": "SENSITIVE_CHAT_QUOTE"});
        record_entry(
            &fix.context,
            NewLedgerEntry {
                created_at_ms: Some(2000),
                round: None,
                tier: LedgerTier::Tier1Persona,
                target_kind: "persona".to_string(),
                target_id: "p1".to_string(),
                problem_tag: "tag-SENSITIVE_CHAT_QUOTE".to_string(),
                status: LedgerStatus::Rejected,
                edit_summary: "notes: SENSITIVE_CHAT_QUOTE".to_string(),
                edit_fingerprint: compute_edit_fingerprint("p1", "notes", &patch),
                rationale: "secret-key-evolution-531 fixture-console-token-531".to_string(),
                predicted_outcome: "SENSITIVE_CHAT_QUOTE".to_string(),
                observed_outcome: "blocked secret-key-evolution-531".to_string(),
                model_route: "local-planner".to_string(),
                model_id: "m1".to_string(),
                version_before: Some(1),
                version_after: None,
                suggestion_id: Some("ps1".to_string()),
                gate_summary: Some(json!({"detail": "SENSITIVE_CHAT_QUOTE secret-key-evolution-531"})),
            },
        )
        .unwrap();

        let caller = AdminCaller::new(&fix.context);
        let (st_led, _, body_led) = route(caller, "GET", "/api/evolution/ledger", &HashMap::new(), "");
        assert_eq!(st_led, 200);
        let (st_sum, _, body_sum) = route(caller, "GET", "/api/evolution/summary", &HashMap::new(), "");
        assert_eq!(st_sum, 200);

        for body in [&body_led, &body_sum] {
            assert!(!body.contains("SENSITIVE_CHAT_QUOTE"), "chat quote leaked: {body}");
            assert!(!body.contains("secret-key-evolution-531"), "harness key leaked: {body}");
            assert!(!body.contains("fixture-console-token-531"), "console token leaked: {body}");
            assert!(body.contains("【已隐藏】"), "expected redaction marker: {body}");
        }
    }
}
