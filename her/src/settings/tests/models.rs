// Model and cost settings (#150): each is read through the registry by its real reader.
use super::*;

const MODEL_KEYS: [&str; 6] = [
    "harness.model",
    "harness.contextTokens",
    "harness.historyShare",
    "memory.digest.model",
    "memory.digest.timeoutSecs",
    "webSearch.model",
];
const ROUTES_KEY: &str = "harness.routes";

#[test]
fn route_proposal_three_key_save_rereads() {
    let (root, c) = model_fixture("proposal save");
    write_config(&root, |cfg| cfg["harness"] = json!({"model":"fallback","decision":{"route":"main"},"routes":[{"id":"main","model":"first"},{"id":"fallback","model":"fallback"}]}));
    let keys = [ROUTES_KEY, "harness.model", "harness.decision.route"];
    let rev = setting_view(&c, ROUTES_KEY)["routeRevision"].as_str().unwrap().to_string();
    assert!(rev.len() == 64 && rev.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{rev}");
    assert!(keys.iter().all(|k| setting_view(&c, k)["routeRevision"] == json!(rev)), "{rev}");
    let model_marker = "fixture-proposal-model";
    let settings = json!({"harness.routes":[{"id":"main","model":"first","maxOutputTokens":1222,"retry429":false},{"id":"fallback","model":model_marker}],"harness.model":model_marker,"harness.decision.route":"fallback"});
    let (st, pv) = admin_request(&c, "POST", "/api/settings/routes/preview", Some(&json!({"settings": settings.clone(), "expectedRevision": rev})));
    assert_eq!(st, 200, "{pv}");
    assert_eq!((pv["ok"].as_bool(), pv["routeRevision"].as_str(), pv["beforeCount"].as_u64(), pv["afterCount"].as_u64()), (Some(true), Some(rev.as_str()), Some(2), Some(2)), "{pv}");
    assert_eq!((pv["repairInvalidList"].as_bool(), pv["losesLastModel"].as_bool(), pv["decisionMissing"].as_bool(), pv["decisionEffect"].as_str()), (Some(false), Some(false), Some(false), Some("changed-model")), "{pv}");
    assert!(!pv.to_string().contains(model_marker), "{pv}");
    let proof = pv["proposalRevision"].as_str().unwrap().to_string();
    assert!(proof.len() == 64 && proof.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{proof}");
    let before: Vec<_> = keys.iter().map(|k| history_page(&c, &format!("?setting={k}")).0.len()).collect();
    let (st, rp) = admin_request(&c, "POST", "/api/settings/routes/apply", Some(&json!({"settings": settings, "expectedRevision": rev, "proposalRevision": proof, "confirm": true})));
    assert_eq!(st, 200, "{rp}");
    assert_eq!((rp["ok"].as_bool(), rp["proposalRevision"].as_str()), (Some(true), Some(proof.as_str())), "{rp}");
    let ap = rp["applied"].as_array().unwrap();
    assert_eq!(ap.len(), 3, "{rp}");
    for (i, k) in keys.iter().enumerate() {
        let hit: Vec<_> = ap.iter().filter(|e| e["setting"] == *k).collect();
        assert_eq!(hit.len(), 1, "{k}: {rp}");
        assert_eq!((hit[0]["changed"].as_bool(), hit[0]["revision"].is_number()), (Some(true), true), "{k}: {rp}");
        let entries = history_page(&c, &format!("?setting={k}")).0;
        assert_eq!(entries.len(), before[i] + 2, "{k}");
        assert_eq!((&entries[0]["source"], &entries[1]["source"]), (&json!("console"), &json!("migration")));
    }
    assert_eq!(setting_view(&c, "harness.model")["value"], json!(model_marker));
    assert_eq!(setting_view(&c, "harness.decision.route")["value"], json!("fallback"));
    let routes = setting_view(&c, ROUTES_KEY)["value"].clone();
    assert_eq!((routes[0]["id"].clone(), routes[1]["id"].clone(), routes[1]["model"].clone()), (json!("main"), json!("fallback"), json!(model_marker)));
    assert_eq!(next_turn_model(&c).as_deref(), Ok("first"));
    assert_eq!(routes[0]["maxOutputTokens"], 1222);
    assert_eq!(routes[0]["retry429"], false);
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    for k in keys {
        assert_eq!(setting_view(&reopened, k)["value"], setting_view(&c, k)["value"], "{k}");
        assert_ne!(setting_view(&reopened, k)["routeRevision"], json!(rev), "{k}");
    }
}

#[test]
fn route_proposal_rejects_stale_untouched_members_and_tampered_proof() {
    let (root, c) = model_fixture("proposal stale");
    write_config(&root, |cfg| cfg["harness"] = json!({"model":"fallback","decision":{"route":"main"},"routes":[{"id":"main","model":"first"},{"id":"fallback","model":"fallback"}]}));
    let keys = [ROUTES_KEY, "harness.model", "harness.decision.route"];
    let settings = json!({"harness.routes":[{"id":"main","model":"second"},{"id":"fallback","model":"fallback"}]});
    for (member, value) in [("harness.model", json!("later")), ("harness.decision.route", json!("fallback"))] {
        let rev = setting_view(&c, ROUTES_KEY)["routeRevision"].as_str().unwrap().to_string();
        let (st, pv) = admin_request(&c, "POST", "/api/settings/routes/preview", Some(&json!({"settings": settings.clone(), "expectedRevision": rev})));
        assert_eq!(st, 200, "{member}: {pv}");
        let proof = pv["proposalRevision"].as_str().unwrap().to_string();
        let (st, reply) = set_setting(&c, member, value);
        assert_eq!(st, 200, "{member}: {reply}");
        let routes = setting_view(&c, ROUTES_KEY);
        let hist: Vec<_> = keys.iter().map(|k| history_page(&c, &format!("?setting={k}")).0.len()).collect();
        let (st, reply) = admin_request(&c, "POST", "/api/settings/routes/apply", Some(&json!({"settings": settings.clone(), "expectedRevision": rev, "proposalRevision": proof, "confirm": true})));
        assert_eq!(st, 409, "{member}: {reply}");
        assert_eq!(setting_view(&c, ROUTES_KEY), routes, "{member}");
        assert_eq!(keys.iter().map(|k| history_page(&c, &format!("?setting={k}")).0.len()).collect::<Vec<_>>(), hist, "{member}");
    }
    let rev = setting_view(&c, ROUTES_KEY)["routeRevision"].as_str().unwrap().to_string();
    let (st, pv) = admin_request(&c, "POST", "/api/settings/routes/preview", Some(&json!({"settings": settings.clone(), "expectedRevision": rev})));
    assert_eq!(st, 200, "{pv}");
    let proof = pv["proposalRevision"].as_str().unwrap();
    let mut bad: Vec<char> = proof.chars().collect();
    bad[63] = if bad[63] == '0' { '1' } else { '0' };
    let bad: String = bad.into_iter().collect();
    let routes = setting_view(&c, ROUTES_KEY);
    let hist: Vec<_> = keys.iter().map(|k| history_page(&c, &format!("?setting={k}")).0.len()).collect();
    let (st, reply) = admin_request(&c, "POST", "/api/settings/routes/apply", Some(&json!({"settings": settings, "expectedRevision": rev, "proposalRevision": bad, "confirm": true})));
    assert_eq!(st, 409, "{reply}");
    assert_eq!(setting_view(&c, ROUTES_KEY), routes);
    assert_eq!(keys.iter().map(|k| history_page(&c, &format!("?setting={k}")).0.len()).collect::<Vec<_>>(), hist);
}

#[test]
fn route_proposal_rejects_unauthorized_uneditable_empty_and_malformed() {
    let (root, c) = model_fixture("proposal auth");
    write_config(&root, |cfg| cfg["harness"] = json!({"model":"fallback","decision":{"route":"main"},"routes":[{"id":"main","model":"first"}]}));
    let rev = setting_view(&c, ROUTES_KEY)["routeRevision"].as_str().unwrap().to_string();
    let settings = json!({"harness.routes":[{"id":"main","model":"second"}]});
    let before = setting_view(&c, ROUTES_KEY);
    let hist = history_page(&c, "?setting=harness.routes").0.len();
    let (st, reply) = agent_request(&c, "POST", "/api/settings/routes/preview", Some(&json!({"settings": settings.clone(), "expectedRevision": rev})), "fixture-agent-token");
    assert_eq!(st, 403, "{reply}");
    for body in [json!({}), json!({"settings": {}, "expectedRevision": rev}), json!({"settings": [], "expectedRevision": rev}), json!({"settings": {"harness.routes": "bad"}, "expectedRevision": rev}), json!({"settings": {"harness.contextTokens": 100}, "expectedRevision": rev}), json!({"settings": {"harness.unknown": "x"}, "expectedRevision": rev})] {
        let (st, reply) = admin_request(&c, "POST", "/api/settings/routes/preview", Some(&body));
        assert_eq!(st, 400, "{body}: {reply}");
    }
    let (st, pv) = admin_request(&c, "POST", "/api/settings/routes/preview", Some(&json!({"settings": settings.clone(), "expectedRevision": rev})));
    assert_eq!(st, 200, "{pv}");
    let proof = pv["proposalRevision"].as_str().unwrap();
    let (st, reply) = agent_request(&c, "POST", "/api/settings/routes/apply", Some(&json!({"settings": settings, "expectedRevision": rev, "proposalRevision": proof, "confirm": true})), "fixture-agent-token");
    assert_eq!(st, 403, "{reply}");
    assert_eq!(setting_view(&c, ROUTES_KEY), before);
    assert_eq!(history_page(&c, "?setting=harness.routes").0.len(), hist);
}

#[test]
fn route_proposal_preserves_inherited_values_and_skips_noop_audits() {
    let (root, c) = model_fixture("proposal inherited");
    write_config(&root, |cfg| cfg["harness"] = json!({"model":"config-model","decision":{"route":"main"},"routes":[{"id":"main","model":"first"}]}));
    let keys = [ROUTES_KEY, "harness.model", "harness.decision.route"];
    let inherited: Vec<_> = keys.iter().map(|k| setting_view(&c, k)).collect();
    assert!(inherited.iter().all(|v| v["stored"] == Value::Null));
    let (st, reply) = set_setting(&c, "harness.decision.route", json!("main"));
    assert_eq!(st, 200, "{reply}");
    let before: Vec<_> = keys.iter().map(|k| setting_view(&c, k)).collect();
    assert_eq!(before.iter().map(|v| v["value"].clone()).collect::<Vec<_>>(), inherited.iter().map(|v| v["value"].clone()).collect::<Vec<_>>(), "warming changed effective route values");
    assert_eq!(before[1]["stored"], json!("config-model"), "{:?}", before[1]);
    let rev = before[0]["routeRevision"].as_str().unwrap().to_string();
    let settings = json!({"harness.model":"config-model"});
    let hist = history_page(&c, "?setting=harness.model").0.len();
    assert!(hist > 0, "migration audit should already exist");
    let (st, pv) = admin_request(&c, "POST", "/api/settings/routes/preview", Some(&json!({"settings": settings.clone(), "expectedRevision": rev})));
    assert_eq!(st, 200, "{pv}");
    assert_eq!((pv["decisionMissing"].as_bool(), pv["decisionEffect"].as_str()), (Some(false), Some("unchanged")), "{pv}");
    let proof = pv["proposalRevision"].as_str().unwrap();
    let (st, rp) = admin_request(&c, "POST", "/api/settings/routes/apply", Some(&json!({"settings": settings, "expectedRevision": rev, "proposalRevision": proof, "confirm": true})));
    assert_eq!(st, 200, "{rp}");
    assert_eq!(rp["applied"].as_array().unwrap().len(), 1, "{rp}");
    assert_eq!((rp["applied"][0]["setting"].as_str(), rp["applied"][0]["changed"].as_bool()), (Some("harness.model"), Some(false)), "{rp}");
    assert_eq!(history_page(&c, "?setting=harness.model").0.len(), hist);
    assert_eq!(keys.iter().map(|k| setting_view(&c, k)).collect::<Vec<_>>(), before);
}

#[test]
fn route_proposal_rolls_back_failed_transaction() {
    let (root, c) = model_fixture("proposal rollback");
    write_config(&root, |cfg| cfg["harness"] = json!({"model":"fallback","decision":{"route":"fallback"},"routes":[{"id":"main","model":"first"},{"id":"fallback","model":"fallback"}]}));
    assert_eq!(set_setting(&c, "harness.model", json!("seed")).0, 200);
    let keys = [ROUTES_KEY, "harness.model", "harness.decision.route"];
    let rev = setting_view(&c, ROUTES_KEY)["routeRevision"].as_str().unwrap().to_string();
    let settings = json!({"harness.routes":[{"id":"main","model":"second"},{"id":"fallback","model":"fallback"}],"harness.model":"second","harness.decision.route":"main"});
    let (st, pv) = admin_request(&c, "POST", "/api/settings/routes/preview", Some(&json!({"settings": settings.clone(), "expectedRevision": rev})));
    assert_eq!(st, 200, "{pv}");
    let proof = pv["proposalRevision"].as_str().unwrap();
    let before: Vec<_> = keys.iter().map(|k| setting_view(&c, k)).collect();
    let hist: Vec<_> = keys.iter().map(|k| history_page(&c, &format!("?setting={k}")).0.len()).collect();
    crate::settings::FAIL_BEFORE_AUDIT.with(|fail| fail.set(true));
    let (st, reply) = admin_request(&c, "POST", "/api/settings/routes/apply", Some(&json!({"settings": settings, "expectedRevision": rev, "proposalRevision": proof, "confirm": true})));
    crate::settings::FAIL_BEFORE_AUDIT.with(|fail| fail.set(false));
    assert!((500..600).contains(&st), "{st}: {reply}");
    assert_eq!(keys.iter().map(|k| setting_view(&c, k)).collect::<Vec<_>>(), before, "{reply}");
    assert_eq!(keys.iter().map(|k| history_page(&c, &format!("?setting={k}")).0.len()).collect::<Vec<_>>(), hist, "{reply}");
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(keys.iter().map(|k| setting_view(&reopened, k)).collect::<Vec<_>>(), before);
}

fn set_setting(context: &RuntimeContext, key: &str, value: Value) -> (u16, Value) {
    admin_request(context, "POST", "/api/settings/set", Some(&json!({"setting": key, "value": value})))
}

/// A fixture runtime whose relay route can be built: the fixture has the `model` dependency, this adds the credential.
fn model_fixture(label: &str) -> (FixtureRoot, RuntimeContext) {
    let (root, context) = settings_fixture(label);
    std::fs::write(root.0.join("config/harness-api-key"), "fixture-harness-credential-150").unwrap();
    (root, context)
}

fn confirmed_route_reset(context: &RuntimeContext) -> (Value, u16, Value) {
    let (status, preview) = admin_request(context, "POST", "/api/settings/routes/reset-preview", Some(&json!({})));
    assert_eq!(status, 200, "{preview}");
    let (status, reply) = admin_request(
        context,
        "POST",
        "/api/settings/reset",
        Some(&json!({"setting": ROUTES_KEY, "confirm": true, "expectedRevision": preview["routeRevision"].clone()})),
    );
    (preview, status, reply)
}

fn latest_entry(context: &RuntimeContext, key: &str) -> Value {
    let (entries, _) = history_page(context, &format!("?setting={key}"));
    entries[0]["entry"].clone()
}
fn set_ok(context: &RuntimeContext, key: &str, value: Value) {
    let (status, reply) = set_setting(context, key, value);
    assert_eq!(status, 200, "{reply}");
}
fn route_preview_ok(context: &RuntimeContext, entry: &Value) -> Value {
    let (status, preview) = admin_request(context, "POST", "/api/settings/routes/undo-preview", Some(&json!({"entry": entry})));
    assert_eq!(status, 200, "{preview}");
    let rev = preview["routeRevision"].as_str().expect("route revision");
    assert!(rev.len() == 64 && rev.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    preview
}
fn route_undo(context: &RuntimeContext, entry: &Value, rev: Value) -> (u16, Value) {
    admin_request(context, "POST", "/api/settings/undo", Some(&json!({"entry": entry, "confirm": true, "expectedRevision": rev})))
}
#[test]
fn route_list_undo_preview_guards_absent_and_explicit_null() {
    let routes = json!([{"id": "alpha", "model": "m-alpha"}]);
    for (label, had_null) in [("absent", false), ("null", true)] {
        let (root, context) = model_fixture(&format!("undo list {label}"));
        write_config(&root, |config| config["harness"] = json!({"model":"fallback"}));
        if had_null {
            set_ok(&context, ROUTES_KEY, json!([{"id":"seed","model":"before-reset"}]));
            assert_eq!(confirmed_route_reset(&context).1, 200);
        }
        set_ok(&context, ROUTES_KEY, routes.clone());
        let entry = latest_entry(&context, ROUTES_KEY);
        let preview = route_preview_ok(&context, &entry);
        assert_eq!((&preview["ok"], &preview["setting"], &preview["entry"]), (&json!(true), &json!(ROUTES_KEY), &entry), "{label}: {preview}");
        assert_eq!((&preview["beforeCount"], &preview["afterCount"], &preview["repairInvalidList"], &preview["losesLastModel"]), (&json!(1), &json!(1), &json!(false), &json!(false)), "{label}: {preview}");
        let rev = preview["routeRevision"].clone();
        let (status, reply) = route_undo(&context, &entry, rev.clone());
        assert_eq!(status, 200, "{label}: {reply}");
        assert_eq!(reply["stored"], Value::Null, "{label}: {reply}");
        assert_eq!(setting_view(&context, ROUTES_KEY)["value"], Value::Null);
        let (entries, _) = history_page(&context, &format!("?setting={ROUTES_KEY}"));
        assert_eq!(entries[0]["newStoredNone"], had_null, "{label}: {entries:?}");
        assert_eq!((&entries[0]["source"], &entries[0]["old"], &entries[0]["new"]), (&json!("undo"), &crate::settings::HARNESS_ROUTES.normalize(&routes).unwrap(), &Value::Null), "{label}: {entries:?}");
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert_eq!(next_turn_model(&reopened).as_deref(), Ok("fallback"), "{label}");
        assert_eq!(history_page(&reopened, &format!("?setting={ROUTES_KEY}")).0.len(), entries.len(), "{label}");
        let (status, reply) = route_undo(&reopened, &entry, rev);
        assert!((400..500).contains(&status), "{label}: repeated undo: {reply}");
    }
}
#[test]
fn route_model_undo_preview_guards_absent_and_explicit_null() {
    for (label, had_null) in [("absent", false), ("null", true)] {
        let (root, context) = model_fixture(&format!("undo model {label}"));
        write_config(&root, |config| config["harness"] = json!({
            "routes": [{"id":"alpha", "model":"m-alpha"}], "decision":{"route":"alpha"}
        }));
        if had_null {
            set_ok(&context, "harness.model", json!("before-reset"));
            assert_eq!(post(&context, "/api/settings/reset", json!({"setting":"harness.model"})).0, 200);
        }
        set_ok(&context, "harness.model", json!("replacement"));
        let entry = latest_entry(&context, "harness.model");
        let preview = route_preview_ok(&context, &entry);
        assert_eq!((&preview["setting"], &preview["entry"], &preview["decisionEffect"]), (&json!("harness.model"), &entry, &json!("unchanged")), "{label}: {preview}");
        assert_eq!((&preview["beforeCount"], &preview["afterCount"], &preview["repairInvalidList"], &preview["losesLastModel"]), (&json!(1), &json!(1), &json!(false), &json!(false)), "{label}: {preview}");
        let (status, reply) = route_undo(&context, &entry, preview["routeRevision"].clone());
        assert_eq!(status, 200, "{label}: {reply}");
        let (entries, _) = history_page(&context, "?setting=harness.model");
        assert_eq!(entries[0]["newStoredNone"], had_null, "{label}: {entries:?}");
        assert_eq!((&entries[0]["source"], &entries[0]["old"], &entries[0]["new"]), (&json!("undo"), &json!("replacement"), &Value::Null), "{label}: {entries:?}");
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert_eq!(next_turn_model(&reopened).as_deref(), Ok("m-alpha"), "{label}");
    }
}
#[test]
fn route_decision_undo_preview_changes_selected_option_and_guards() {
    let (root, context) = model_fixture("undo decision");
    write_config(&root, |config| {
        config["harness"] = json!({"routes": [{"id": "alpha", "model": "m-alpha"}, {"id": "beta", "model": "m-beta"}], "decision": {"route": "alpha"}});
    });
    set_ok(&context, "harness.decision.route", json!("beta"));
    let entry = latest_entry(&context, "harness.decision.route");
    let preview = route_preview_ok(&context, &entry);
    assert_eq!((&preview["setting"], &preview["entry"], &preview["decisionEffect"]), (&json!("harness.decision.route"), &entry, &json!("changed-model")), "{preview}");
    assert_eq!((&preview["beforeCount"], &preview["afterCount"], &preview["repairInvalidList"], &preview["losesLastModel"]), (&json!(2), &json!(2), &json!(false), &json!(false)), "{preview}");
    let (status, reply) = route_undo(&context, &entry, preview["routeRevision"].clone());
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["stored"], json!("alpha"), "{reply}");
    let (entries, _) = history_page(&context, "?setting=harness.decision.route");
    assert_eq!((&entries[0]["source"], &entries[0]["old"], &entries[0]["new"]), (&json!("undo"), &json!("beta"), &json!("alpha")), "{entries:?}");
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!((setting_view(&reopened, "harness.decision.route")["stored"].clone(), next_turn_model(&reopened).as_deref()), (json!("alpha"), Ok("m-alpha")));
}
#[test]
fn route_undo_refuses_stale_changed_missing_and_ineligible_actions() {
    let (_root, context) = model_fixture("undo refusals");
    let next = crate::settings::HARNESS_ROUTES.normalize(&json!([{"id": "other", "model": "m-other"}])).unwrap();
    set_ok(&context, ROUTES_KEY, next.clone());
    let entry = latest_entry(&context, ROUTES_KEY);
    let rev = route_preview_ok(&context, &entry)["routeRevision"].clone();
    set_ok(&context, "harness.model", json!("independent"));
    let (status, reply) = route_undo(&context, &entry, rev);
    assert_eq!(status, 409, "stale: {reply}");
    assert_eq!((setting_view(&context, ROUTES_KEY)["stored"].clone(), setting_view(&context, "harness.model")["stored"].clone()), (next.clone(), json!("independent")));
    let rev = route_preview_ok(&context, &entry)["routeRevision"].clone();
    let model_entry = latest_entry(&context, "harness.model");
    let (status, reply) = route_undo(&context, &model_entry, rev);
    assert_eq!(status, 409, "changed entry: {reply}");
    assert_eq!((setting_view(&context, ROUTES_KEY)["stored"].clone(), setting_view(&context, "harness.model")["stored"].clone()), (next, json!("independent")));
    set_ok(&context, ROUTES_KEY, json!([{"id": "third", "model": "m-third"}]));
    let newer = latest_entry(&context, ROUTES_KEY);
    let (status, reply) = admin_request(&context, "POST", "/api/settings/routes/undo-preview", Some(&json!({"entry": entry})));
    assert!((400..500).contains(&status), "superseded: {reply}");
    let rev = route_preview_ok(&context, &newer)["routeRevision"].clone();
    let (status, reply) = admin_request(&context, "POST", "/api/settings/undo", Some(&json!({"entry": newer, "expectedRevision": rev})));
    assert_eq!(status, 400, "missing confirm: {reply}");
    assert_eq!(setting_view(&context, ROUTES_KEY)["stored"][0]["model"], json!("m-third"));
    for bad in [json!(0), json!(-1), json!(999_999)] {
        let (status, reply) = admin_request(&context, "POST", "/api/settings/routes/undo-preview", Some(&json!({"entry": bad})));
        assert!((400..500).contains(&status), "invalid entry: {reply}");
    }
    let before = setting_view(&context, "harness.contextTokens")["value"].clone();
    set_ok(&context, "harness.contextTokens", json!({"third":12345}));
    let other = latest_entry(&context, "harness.contextTokens");
    let (status, reply) = admin_request(&context, "POST", "/api/settings/routes/undo-preview", Some(&json!({"entry": other})));
    assert!((400..500).contains(&status), "ineligible preview: {reply}");
    let (status, reply) = admin_request(&context, "POST", "/api/settings/undo", Some(&json!({"entry": other})));
    assert_eq!(status, 200, "generic undo: {reply}");
    assert_eq!(setting_view(&context, "harness.contextTokens")["value"], before);
}
#[test]
fn route_undo_preview_requires_admin_authority() {
    let (_root, context) = model_fixture("undo auth");
    set_ok(&context, ROUTES_KEY, json!([{"id": "alpha", "model": "m-alpha"}]));
    let entry = latest_entry(&context, ROUTES_KEY);
    let (status, reply) = agent_request(&context, "POST", "/api/settings/routes/undo-preview", Some(&json!({"entry": entry})), "fixture-agent-token");
    assert_eq!(status, 403, "preview requires admin: {reply}");
}

#[test]
fn route_reset_preview_compares_effective_chains_and_repairs_invalid_list() {
    let secret = "fixture-route-reset-secret-746";
    let cases = [
        ("invalid", Some(json!([{"id":"main","model":format!("m-{secret}"),"retry429":"bad","extra":secret}])), Some("fallback"), true, 1, "restored", false),
        ("absent", None, Some("fallback"), false, 1, "unchanged", false),
        ("changed", Some(json!([{"id":"fallback","model":"explicit"}])), Some("fallback"), false, 1, "changed-model", false),
        ("lost", Some(json!([{"id":"fallback","model":"explicit"}])), None, false, 0, "lost", true),
    ];
    for (label, routes, model, repair, after_count, effect, loses_last) in cases {
        let (root, context) = model_fixture(&format!("route reset {label}"));
        write_config(&root, |config| {
            let mut harness = json!({"decision":{"route":"fallback"}});
            if let Some(routes) = &routes { harness["routes"] = routes.clone(); }
            if let Some(model) = model { harness["model"] = json!(model); }
            config["harness"] = harness;
        });
        let model_view = setting_view(&context, "harness.model")["value"].clone();
        let decision_view = setting_view(&context, "harness.decision.route")["value"].clone();
        let (preview, status, reply) = confirmed_route_reset(&context);
        assert_eq!(status, 200, "{label}: {reply}");
        assert_eq!((preview["ok"].as_bool(), preview["setting"].as_str()), (Some(true), Some(ROUTES_KEY)), "{label}: {preview}");
        let rev = preview["routeRevision"].as_str().unwrap();
        assert!(rev.len() == 64 && rev.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{label}: {rev}");
        assert!(preview["beforeCount"].is_u64() && preview["afterCount"] == json!(after_count), "{label}: {preview}");
        assert_eq!(preview["repairInvalidList"], json!(repair), "{label}: {preview}");
        assert_eq!(preview["decisionEffect"].as_str(), Some(effect), "{label}: {preview}");
        assert_eq!(preview["losesLastModel"], json!(loses_last), "{label}: {preview}");
        assert!(!preview.to_string().contains(secret), "{label}: leaked secret: {preview}");
        let context = RuntimeContext::from_root(&root.0).unwrap();
        assert_eq!(setting_view(&context, ROUTES_KEY)["stored"], Value::Null, "{label}: list not cleared");
        assert_eq!((setting_view(&context, "harness.model")["value"].clone(), setting_view(&context, "harness.decision.route")["value"].clone()), (model_view, decision_view), "{label}: reset changed other members");
        if let Some(model) = model { assert_eq!(next_turn_model(&context).as_deref(), Ok(model), "{label}"); }
    }
}

#[test]
fn route_reset_preview_is_admin_only_and_confirm_requires_proof() {
    let (root, context) = model_fixture("route reset proof");
    write_config(&root, |config| { config["harness"] = json!({"model":"fallback","routes":[{"id":"main","model":"first"}]}); });
    let view = setting_view(&context, ROUTES_KEY);
    let history = history_page(&context, "?setting=harness.routes").0.len();
    let (status, reply) = agent_request(&context, "POST", "/api/settings/routes/reset-preview", Some(&json!({})), "fixture-agent-token");
    assert_eq!(status, 403, "{reply}");
    let (status, preview) = admin_request(&context, "POST", "/api/settings/routes/reset-preview", Some(&json!({})));
    assert_eq!(status, 200, "{preview}");
    assert_eq!((setting_view(&context, ROUTES_KEY), history_page(&context, "?setting=harness.routes").0.len()), (view.clone(), history), "preview must not mutate or audit");
    let rev = preview["routeRevision"].as_str().unwrap();
    let (status, reply) = agent_request(&context, "POST", "/api/settings/reset", Some(&json!({"setting":ROUTES_KEY,"confirm":true,"expectedRevision":rev})), "fixture-agent-token");
    assert_eq!(status, 403, "{reply}");
    for body in [json!({"setting": ROUTES_KEY}), json!({"setting": ROUTES_KEY, "confirm": true}), json!({"setting": ROUTES_KEY, "confirm": false, "expectedRevision": rev}), json!({"setting": ROUTES_KEY, "expectedRevision": rev})] {
        let (status, reply) = admin_request(&context, "POST", "/api/settings/reset", Some(&body));
        assert_eq!(status, 400, "{body}: {reply}");
    }
    assert_eq!((setting_view(&context, ROUTES_KEY), history_page(&context, "?setting=harness.routes").0.len()), (view, history), "rejected resets must not mutate or audit");
}

#[test]
fn route_reset_rejects_stale_revisions_for_every_route_member() {
    let cases: Vec<(&str, Vec<(&str, Option<Value>)>)> = vec![
        ("routes", vec![(ROUTES_KEY, Some(json!([{"id":"other","model":"other"}])))]),
        ("model", vec![("harness.model", Some(json!("other-fallback")))]),
        ("decision", vec![("harness.decision.route", Some(json!("main")))]),
        ("null-aba", vec![("harness.decision.route", Some(json!("main"))), ("harness.decision.route", None)]),
        ("aba", vec![("harness.model", Some(json!("other-fallback"))), ("harness.model", Some(json!("fallback")))]),
    ];
    for (index, (label, writes)) in cases.into_iter().enumerate() {
        let (root, context) = model_fixture(&format!("route stale {index}"));
        write_config(&root, |config| { config["harness"] = json!({"model":"fallback","routes":[{"id":"main","model":"first"}]}); });
        let (status, preview) = admin_request(&context, "POST", "/api/settings/routes/reset-preview", Some(&json!({})));
        assert_eq!(status, 200, "{label}: {preview}");
        for (key, value) in writes {
            let (status, reply) = match value {
                Some(value) => set_setting(&context, key, value),
                None => {
                    let revision = setting_view(&context, key)["editRevision"].clone();
                    admin_request(&context, "POST", "/api/settings/reset", Some(&json!({"setting": key, "expectedRevision": revision})))
                }
            };
            assert_eq!(status, 200, "{label}: {key}: {reply}");
        }
        let view = setting_view(&context, ROUTES_KEY);
        let history = history_page(&context, "?setting=harness.routes").0.len();
        let (status, reply) = admin_request(&context, "POST", "/api/settings/reset", Some(&json!({"setting": ROUTES_KEY, "confirm": true, "expectedRevision": preview["routeRevision"].clone()})));
        assert_eq!(status, 409, "{label}: {reply}");
        assert_eq!(setting_view(&context, ROUTES_KEY), view, "{label}: stale reset mutated state");
        assert_eq!(history_page(&context, "?setting=harness.routes").0.len(), history, "{label}: stale reset audited");
    }
}

#[test]
fn route_reset_rejects_stale_revision_before_store_creation() {
    let (root, context) = model_fixture("route stale config");
    write_config(&root, |config| { config["harness"] = json!({"model":"fallback","routes":[{"id":"main","model":"first"}]}); });
    let (status, preview) = admin_request(&context, "POST", "/api/settings/routes/reset-preview", Some(&json!({})));
    assert_eq!(status, 200, "{preview}");
    write_config(&root, |config| config["harness"]["routes"][0]["model"] = json!("raw-edited"));
    let (status, reply) = admin_request(&context, "POST", "/api/settings/reset", Some(&json!({"setting": ROUTES_KEY, "confirm": true, "expectedRevision": preview["routeRevision"].clone()})));
    assert_eq!(status, 409, "{reply}");
    assert_eq!(stored_config(&root)["harness"]["routes"][0]["model"], "raw-edited");
    let context = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(next_turn_model(&context).as_deref(), Ok("raw-edited"));
}

#[test]
fn route_reset_fails_closed_on_corrupted_store() {
    let (root, context) = model_fixture("route corrupt store");
    write_config(&root, |config| { config["harness"] = json!({"model":"fallback","routes":[{"id":"main","model":"first"}]}); });
    std::fs::write(settings_db(&root), b"unreadable store").unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/settings/routes/reset-preview", Some(&json!({})));
    assert_eq!(status, 503, "{reply}");
    let (status, reply) = admin_request(&context, "POST", "/api/settings/reset", Some(&json!({"setting": ROUTES_KEY, "confirm": true, "expectedRevision": "0".repeat(64)})));
    assert_eq!(status, 503, "{reply}");
    assert_eq!(stored_config(&root)["harness"]["routes"][0]["model"], "first");
}

#[test]
fn search_policy_settings_expose_presence_and_validity_without_raw_values() {
    let (root, context) = model_fixture("search policy settings");
    let preview = || {
        let (status, reply) = admin_request(&context, "GET", "/api/settings", None);
        assert_eq!(status, 200, "{reply}");
        reply["searchPolicy"].clone()
    };
    assert_eq!(
        preview(),
        json!({
            "mode": "route", "automation": "off", "provider": "auto",
            "providerOrder": "default", "explicitModel": false,
            "endpointRestricted": false, "maxUsesConfigured": false
        })
    );
    write_config(&root, |cfg| {
        cfg["webSearch"] = json!({
            "providerOrder": ["deepseek", "bing"], "provider": "responses",
            "maxUses": 2, "baseURL": "https://example.invalid/private", "model": "configured-model"
        });
    });
    assert_eq!(
        preview(),
        json!({
            "mode": "route", "automation": "off", "provider": "responses",
            "providerOrder": "explicit", "explicitModel": true,
            "endpointRestricted": true, "maxUsesConfigured": true
        })
    );
    write_config(&root, |cfg| {
        cfg["webSearch"] = json!({
            "mode": null, "automation": "invalid", "provider": "invalid",
            "providerOrder": ["deepseek", "deepseek"], "model": " ",
            "tavilyBaseURL": "", "maxUses": null
        });
    });
    assert_eq!(
        preview(),
        json!({
            "mode": null, "automation": null, "provider": null,
            "providerOrder": "invalid", "explicitModel": false,
            "endpointRestricted": true, "maxUsesConfigured": false
        })
    );
}

fn work_coverage(context: &RuntimeContext) -> Value {
    let (status, reply) = admin_request(context, "GET", "/api/settings/models", None);
    assert_eq!(status, 200, "{reply}");
    reply["workCoverage"].clone()
}

#[test]
fn work_coverage_never_initializes_or_repairs_missing_or_legacy_evidence() {
    let (root, context) = model_fixture("work coverage legacy");
    write_config(&root, |cfg| {
        cfg["memory"]["learning"]["mode"] = json!("shared")
    });
    let data = root.0.join("data");
    let legacy = data.join("playbooks.json");
    std::fs::write(
        &legacy,
        r#"{"format":1,"nextId":1,"nextAuditId":1,"proposals":[],"refusalAudit":[]}"#,
    )
    .unwrap();
    let unavailable = json!({
        "sharing":"unavailable", "lastPreparation":null, "pendingPackets":null,
        "digest":null, "joint":null
    });
    assert_eq!(work_coverage(&context), unavailable);
    assert!(legacy.exists());
    for name in ["evolution.db", "memory.db", "conversations.db"] {
        assert!(!data.join(name).exists(), "read created {name}");
    }

    drop(crate::memory::open_ready_for_runtime(&context).unwrap());
    let db = crate::harness::store::open_write_connection(&context).unwrap();
    db.execute_batch(
        "CREATE TABLE checkpoint_attempts(id TEXT PRIMARY KEY, outcome TEXT, submitted_ms INTEGER);
         INSERT INTO checkpoint_attempts VALUES('private-attempt','ready',4);",
    )
    .unwrap();
    drop(db);
    let before =
        ["conversations.db", "memory.db"].map(|name| std::fs::read(data.join(name)).unwrap());
    assert_eq!(work_coverage(&context), unavailable);
    for (name, saved) in ["conversations.db", "memory.db"].into_iter().zip(before) {
        assert_eq!(
            std::fs::read(data.join(name)).unwrap(),
            saved,
            "{name} changed on read"
        );
    }
    std::fs::write(&legacy, "unreadable fixture").unwrap();
    std::fs::write(data.join("memory.db"), "invalid fixture").unwrap();
    assert_eq!(work_coverage(&context), unavailable);
    assert_eq!(
        std::fs::read_to_string(data.join("memory.db")).unwrap(),
        "invalid fixture"
    );
}

#[test]
fn work_coverage_counts_only_confirmed_digest_receipts_after_reopen() {
    use her_memory::{DigestCoverage, DigestReceipt};

    let (root, context) = model_fixture("work coverage");
    let store = crate::memory::open_store(&context, &context.load_config().unwrap()).unwrap();
    let extraction = "private-attempt";
    assert!(store.reserve_digest("day", extraction, 5, 10).unwrap());
    let sources = [
        DigestReceipt {
            identity: "private-source".into(),
            original: Some(42),
            position: 1,
            reply_ms: None,
            gap: None,
        },
        DigestReceipt {
            identity: "private-reply".into(),
            original: None,
            position: 42,
            reply_ms: Some(10),
            gap: None,
        },
        DigestReceipt {
            identity: "private-gap".into(),
            original: None,
            position: 25,
            reply_ms: None,
            gap: Some("projection-unavailable".into()),
        },
    ];
    // An explicitly empty result still covers the original. Neither the
    // cursor nor a reply with the same sequence indicates further coverage.
    let coverage = DigestCoverage {
        extraction,
        sources: &sources,
        expected_replies: (0, 0),
    };
    assert!(store
        .for_reader("group:912")
        .write_covered_digest(
            "inbound",
            0,
            25,
            (10, 42),
            &[],
            &[],
            &[],
            &[],
            Some(&coverage),
        )
        .unwrap()
        .is_some());
    drop(store);

    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    let work = work_coverage(&reopened);
    assert_eq!(
        work["digest"],
        json!({"originals": 1, "replies": 1, "gaps": 1})
    );
    assert!(!work.to_string().contains("private-"));
    assert!(!work.to_string().contains("group:912"));
}

/// The model id the next harness turn uses (`ModelRoute::from_runtime` on the loader's configuration), or its error.
fn next_turn_model(context: &RuntimeContext) -> Result<String, String> {
    crate::harness::ModelRoute::from_runtime(context, &context.load_config().unwrap())
        .map(|route| route.model_name().to_string())
}

/// The context window and share the next request on the primary route reads.
fn next_history_limits(context: &RuntimeContext) -> (u64, f64) {
    let cfg = context.load_config().unwrap();
    (crate::harness::budget::window(&cfg, "primary"), crate::harness::budget::share(&cfg))
}

/// The model id and the request timeout, in seconds, of the next digest run.
fn next_digest(context: &RuntimeContext) -> (Option<String>, u64) {
    let cfg = context.load_config().unwrap();
    (
        crate::harness::one_shot::digest_model_id(&cfg),
        crate::harness::one_shot::digest_timeout(&cfg).as_secs(),
    )
}

/// The model the next web search asks (`aux_mcp` reads the loader's document).
fn next_search_model(context: &RuntimeContext) -> String {
    crate::aux_search::load_search_config(&context.load_config_document().unwrap()).model
}

#[test]
fn retired_harness_turn_limits_are_not_migrated_or_offered_for_editing() {
    let (root, context) = settings_fixture("retired turn limits");
    write_config(&root, |cfg| {
        cfg["harness"] = json!({
            "maxSteps": 1, "maxTokens": 64_000, "imageInput": false,
            "contextTokens": {"primary": 32_000}, "historyShare": 0.5,
            "routes": [{"id": "primary", "model": "fixture-model", "maxOutputTokens": 2048}]
        });
    });
    assert!(context.migrate_settings_from_config_json().unwrap());
    let store = StoreProbe::at(&root.0);
    let (status, body) = admin_request(&context, "GET", "/api/settings", None);
    assert_eq!(status, 200, "{body}");
    for key in ["harness.maxTokens", "harness.maxSteps"] {
        assert_eq!(store.value(key), None, "{key} must not be seeded");
        assert!(store.audit_rows().iter().all(|row| row["key"] != key));
        assert!(body["settings"].as_array().unwrap().iter().all(|entry| entry["key"] != key));
        assert_eq!(set_setting(&context, key, json!(10)).0, 400);
        assert_eq!(post(&context, "/api/settings/reset", json!({"setting": key})).0, 400);
        assert_eq!(store.value(key), None);
    }
    let cfg = context.load_config().unwrap();
    assert_eq!(crate::harness::budget::window(&cfg, "primary"), 32_000);
    assert_eq!(crate::harness::budget::share(&cfg), 0.5);
    assert_eq!(crate::harness::routes::chain(&cfg).unwrap()[0].max_output_tokens, 2048);
    assert_eq!(cfg["harness"]["imageInput"], false);
}

#[test]
fn retired_harness_turn_limits_in_an_existing_store_are_inert_and_keep_their_audit() {
    let (root, context) = settings_fixture("retired turn history");
    assert_eq!(set_setting(&context, "memory.digest.timeoutSecs", json!(45)).0, 200);
    let store = StoreProbe::at(&root.0);
    for key in ["harness.maxTokens", "harness.maxSteps"] {
        store.insert_value(key, "1");
        store.insert_audit(&[AuditRow::test(key, Some("8".into()), Some("1".into()), key)]);
    }
    let before = store.audit_rows();

    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    let cfg = reopened.load_config().unwrap();
    assert!(cfg.pointer("/harness/maxTokens").is_none(), "a retired token limit must not overlay the configuration");
    assert!(cfg.pointer("/harness/maxSteps").is_none(), "a retired step limit must not overlay the configuration");
    assert_eq!(next_digest(&reopened).1, 45);
    assert_eq!(set_setting(&reopened, "memory.digest.timeoutSecs", json!(60)).0, 200);
    assert_eq!(next_digest(&reopened).1, 60);
    let (entries, _) = history_page(&reopened, "");
    // The token-suffix redaction rule still applies to retired keys.
    for (key, before_value, after_value) in [
        ("harness.maxTokens", json!("(hidden)"), json!("(hidden)")),
        ("harness.maxSteps", json!(8), json!(1)),
    ] {
        let old = entries.iter().find(|row| row["setting"] == key).unwrap();
        assert_eq!(old["old"], before_value);
        assert_eq!(old["new"], after_value);
        assert_eq!(post(&reopened, "/api/settings/undo", json!({"entry": old["entry"]})).0, 409);
        assert_eq!(store.value(key).as_deref(), Some("1"));
    }
    assert!(store.audit_rows().starts_with(&before), "all original audit rows must survive unchanged");
}

#[test]
fn model_settings_revision_guards_save_and_reset_atomically() {
    let (root, context) = model_fixture("model settings revision");
    write_config(&root, |config| {
        config["harness"] = json!({"model": "bootstrap-model"});
    });
    let read = || setting_view(&context, "harness.model");
    let save = |model: &str, revision: &str| {
        admin_request(
            &context,
            "POST",
            "/api/settings/set",
            Some(&json!({"setting":"harness.model","value":model,"expectedRevision":revision})),
        )
    };
    let reset = |revision: &str| {
        admin_request(
            &context,
            "POST",
            "/api/settings/reset",
            Some(&json!({"setting":"harness.model","expectedRevision":revision})),
        )
    };
    let first = read()["editRevision"].as_str().unwrap().to_owned();
    let gate = std::sync::Barrier::new(2);
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| {
            gate.wait();
            save("tab-one", &first)
        });
        gate.wait();
        let b = save("tab-two", &first);
        (a.join().unwrap(), b)
    });
    let (winner, loser, winning_model) = if a.0 == 200 {
        (a, b, "tab-one")
    } else {
        (b, a, "tab-two")
    };
    assert_eq!(winner.0, 200, "{winner:?}");
    assert_eq!(loser.0, 409, "{loser:?}");
    assert_eq!(loser.1["code"], "settingsRevisionConflict");
    assert_eq!(read()["value"], winning_model);
    assert_eq!(
        reset(&first).0,
        409,
        "a stale reset must keep the other draft"
    );
    assert_eq!(read()["value"], winning_model);
    assert_eq!(
        audit_rows(&root)
            .iter()
            .filter(|row| row["key"] == "harness.model")
            .count(),
        2
    );

    let current = read()["editRevision"].as_str().unwrap().to_owned();
    assert_ne!(current, first);
    assert_eq!(
        set_setting(&context, "webSearch.model", json!("fixture-search")).0,
        200
    );
    let (status, unchanged) = save(winning_model, &current);
    assert_eq!(status, 200, "{unchanged}");
    assert_eq!(unchanged["changed"], false);
    assert_eq!(read()["editRevision"], current);
    let (status, reset) = reset(&current);
    assert_eq!(status, 200, "{reset}");
    assert_eq!(read()["value"], Value::Null);
    assert_eq!(save(winning_model, &current).0, 409);
}

#[test]
fn model_settings_revision_tracks_undo_without_a_stored_row() {
    let (_root, context) = model_fixture("model settings revision undo");
    let key = "harness.model";
    let read = || setting_view(&context, key);
    let before = read()["editRevision"].as_str().unwrap().to_owned();
    assert_eq!(set_setting(&context, key, json!("first-model")).0, 200);
    let (_status, history) = admin_request(&context, "GET", "/api/settings/history", None);
    let id = history["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["setting"] == key)
        .unwrap()["entry"]
        .clone();
    let preview = route_preview_ok(&context, &id);
    assert_eq!(route_undo(&context, &id, preview["routeRevision"].clone()).0, 200);
    let after = read();
    assert!(after["stored"].is_null());
    assert_ne!(after["editRevision"], before);
    let (status, _) = admin_request(
        &context,
        "POST",
        "/api/settings/set",
        Some(&json!({"setting":key,"value":"stale-model","expectedRevision":before})),
    );
    assert_eq!(status, 409);
    assert!(read()["value"].is_null());
}

#[test]
fn model_and_cost_settings_are_live_on_the_next_use() {
    let (root, context) = model_fixture("settings model live");
    // Nothing in the file or the store: the registry's defaults.
    assert_eq!(next_turn_model(&context), Err("harness model is not configured".to_string()));
    assert_eq!(next_history_limits(&context), (64_000, 0.82));
    assert_eq!(next_digest(&context), (None, 120));
    assert_eq!(next_search_model(&context), "deepseek-v4-flash");
    // The file's values while the store holds none.
    write_config(&root, |config| {
        config["harness"] = json!({"model": "file-model", "contextTokens": {"primary": 32_000}, "historyShare": 0.5});
        config["memory"] = json!({"digest": {"timeoutSecs": 30}});
        config["webSearch"] = json!({"model": "file-search"});
    });
    let config_path = root.0.join("config/config.json");
    let stored_file = std::fs::read(&config_path).unwrap();
    assert_eq!(next_turn_model(&context), Ok("file-model".to_string()));
    assert_eq!(next_history_limits(&context), (32_000, 0.5));
    assert_eq!(next_digest(&context), (Some("file-model".to_string()), 30), "the digest falls back to the conversation model");
    assert_eq!(next_search_model(&context), "file-search");

    let changes = [
        ("harness.model", json!("store-model")),
        ("harness.contextTokens", json!({"primary": 80_000})),
        ("harness.historyShare", json!(0.75)),
        ("memory.digest.model", json!("store-digest")),
        ("memory.digest.timeoutSecs", json!(45)),
        ("webSearch.model", json!("store-search")),
    ];
    // The first write seeds every value the file holds, in registry order, as revision 1; the digest model is not in
    // the file, so its change is its first.
    let seeded = ["harness.model", "harness.contextTokens", "harness.historyShare", "memory.digest.timeoutSecs", "webSearch.model"];
    for (key, value) in &changes {
        let (status, body) = set_setting(&context, key, value.clone());
        assert_eq!(status, 200, "{key}: {body}");
        let revision = if seeded.contains(key) { 2 } else { 1 };
        assert_eq!(body, json!({"ok": true, "setting": key, "value": value, "revision": revision, "changed": true}), "{key}");
    }
    assert_eq!(next_turn_model(&context), Ok("store-model".to_string()));
    assert_eq!(next_history_limits(&context), (80_000, 0.75));
    assert_eq!(next_digest(&context), (Some("store-digest".to_string()), 45));
    assert_eq!(next_search_model(&context), "store-search");
    assert_eq!(std::fs::read(&config_path).unwrap(), stored_file);
    assert!(!pre_settings_copy(&root).exists());
    let rows = audit_rows(&root);
    assert_eq!(rows.len(), seeded.len() + changes.len(), "{rows:?}");
    for (row, key) in rows.iter().zip(seeded) {
        assert_eq!((row["key"].as_str(), row["source"].as_str(), row["actor"].as_str()), (Some(key), Some("migration"), Some("system")));
    }
    for (row, (key, value)) in rows[seeded.len()..].iter().zip(&changes) {
        assert_eq!(
            (row["key"].as_str(), row["source"].as_str(), row["scope"].as_str()),
            (Some(*key), Some("console"), Some("global"))
        );
        assert_eq!(row["new"], json!(value.to_string()), "{key}");
    }
    for key in MODEL_KEYS {
        let view = setting_view(&context, key);
        assert_eq!((view["group"].as_str(), view["applies"].as_str()), (Some("model and cost"), Some("live")), "{key}");
        assert_eq!(view["stored"], view["value"], "{key}: the next use reads the stored value");
    }
    assert_eq!(setting_view(&context, "harness.model")["kind"], json!({"type": "model id", "maxChars": 200}));
    assert_eq!(setting_view(&context, "harness.model")["default"], Value::Null);
    assert_eq!(setting_view(&context, "webSearch.model")["default"], "deepseek-v4-flash");
    assert_eq!(setting_view(&context, "memory.digest.timeoutSecs")["kind"], json!({"type": "integer", "min": 1, "max": 600}));
    assert_eq!(setting_view(&context, "harness.historyShare")["default"], 0.82);
    let request = json!({"setting": "harness.contextTokens", "value": {"primary": 10_000_000}});
    let (status, body) = agent_request(&context, "POST", "/api/settings/set", Some(&request), "fixture-agent-token");
    assert_eq!(status, 403, "{body}");
    assert_eq!(next_history_limits(&context), (80_000, 0.75), "an agent never changes its own budget");
}

#[test]
fn model_and_cost_settings_refuse_invalid_values_and_keep_the_old_value() {
    let (root, context) = model_fixture("settings model refused");
    let accepted = [
        ("harness.model", json!("x".repeat(200)), json!("x".repeat(200))),
        ("harness.model", json!("  padded-model  "), json!("padded-model")),
        ("harness.model", json!("模型".repeat(100)), json!("模型".repeat(100))),
        ("harness.decision.timeoutMs", json!(1000), json!(1000)),
        ("harness.decision.timeoutMs", json!(15_000), json!(15_000)),
        ("harness.contextTokens", json!({"primary": 1000}), json!({"primary": 1000})),
        ("harness.contextTokens", json!({"primary": 10_000_000}), json!({"primary": 10_000_000})),
        ("memory.digest.timeoutSecs", json!(1), json!(1)),
        ("memory.digest.timeoutSecs", json!(600), json!(600)),
    ];
    for (key, value, stored) in &accepted {
        let (status, body) = set_setting(&context, key, value.clone());
        assert_eq!(status, 200, "{key} {value}: {body}");
        assert_eq!(&body["value"], stored, "{key} {value}: stored trimmed");
    }
    let model = "harness.model must be a model id of 1 to 200 characters without control characters";
    let tokens = format!("harness.contextTokens must be a JSON object mapping route ids to integers from 1000 to {}", 10_000_000);
    let decision_timeout = "harness.decision.timeoutMs must be an integer from 1000 to 15000";
    let refused = [
        ("harness.model", json!(""), model),
        ("harness.model", json!("   "), model),
        ("harness.model", json!("x".repeat(201)), model),
        ("harness.model", json!("模".repeat(201)), model),
        ("harness.model", json!("line\nbreak"), model),
        ("harness.model", json!("bell\u{7}"), model),
        ("harness.model", json!(7), model),
        ("harness.model", Value::Null, model),
        ("harness.model", json!(true), model),
        ("harness.model", json!(["m"]), model),
        ("harness.model", json!({"id": "m"}), model),
        ("webSearch.model", json!(""), "webSearch.model must be a model id of 1 to 200 characters without control characters"),
        (
            "memory.digest.model",
            json!("tab\tinside"),
            "memory.digest.model must be a model id of 1 to 200 characters without control characters",
        ),
        ("harness.decision.timeoutMs", json!(999), decision_timeout),
        ("harness.decision.timeoutMs", json!(15_001), decision_timeout),
        ("harness.decision.timeoutMs", json!(2500.5), decision_timeout),
        ("harness.decision.timeoutMs", json!("2500"), decision_timeout),
        ("harness.contextTokens", json!({"primary": 999}), tokens.as_str()),
        ("harness.contextTokens", json!({"primary": 10_000_001}), tokens.as_str()),
        ("memory.digest.timeoutSecs", json!(0), "memory.digest.timeoutSecs must be an integer from 1 to 600"),
        ("memory.digest.timeoutSecs", json!(601), "memory.digest.timeoutSecs must be an integer from 1 to 600"),
    ];
    for (key, value, error) in &refused {
        let (status, body) = set_setting(&context, key, value.clone());
        assert_eq!(status, 400, "{key} {value}: {body}");
        assert_eq!(body["error"], *error, "{key} {value}");
    }
    assert_eq!(next_turn_model(&context), Ok("模型".repeat(100)), "every refusal keeps the old value");
    assert_eq!(next_history_limits(&context), (10_000_000, 0.82));
    assert_eq!(crate::harness::decision::timeout_from_config(&context.load_config().unwrap()).as_millis(), 15_000);
    assert_eq!(next_digest(&context), (Some("模型".repeat(100)), 600));
    assert_eq!(next_search_model(&context), "deepseek-v4-flash");
    assert_eq!(audit_rows(&root).len(), accepted.len(), "a refusal writes no audit row");
}

#[test]
fn settings_followups_digest_timeout_hint_describes_the_route_walk() {
    let (_root, context) = settings_fixture("digest route timeout hint");
    let view = setting_view(&context, "memory.digest.timeoutSecs");
    let hint = view["hint"].as_str().unwrap();
    assert!(
        hint.contains("Total seconds") && hint.contains("walk the model route chain"),
        "the digest timeout hint must describe the total route walk: {hint}"
    );
}

#[test]
fn settings_followups_undo_restores_the_clamped_file_value() {
    for (file_value, clamped) in [(0, 1), (601, 600)] {
        let (root, context) = settings_fixture(&format!("clamped undo {file_value}"));
        write_config(&root, |config| config["memory"] = json!({"digest": {"timeoutSecs": file_value}}));
        assert_eq!(next_digest(&context).1, clamped);

        let key = "memory.digest.timeoutSecs";
        let (status, body) = set_setting(&context, key, json!(12));
        assert_eq!(status, 200, "{body}");
        assert_eq!(next_digest(&context).1, 12);
        let (entries, _) = history_page(&context, "?setting=memory.digest.timeoutSecs");
        let (status, body) = admin_request(
            &context,
            "POST",
            "/api/settings/undo",
            Some(&json!({"entry": entries[0]["entry"]})),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            next_digest(&context).1,
            clamped,
            "undo must restore the clamped file value for {file_value}"
        );
        assert_eq!(stored_config(&root)["memory"]["digest"]["timeoutSecs"], json!(file_value));
    }
}

#[test]
fn model_and_cost_readers_take_defaults_and_bounds_from_the_registry() {
    let registered = |key: &str| crate::settings::find(key).unwrap_or_else(|| panic!("{key} is registered"));
    let decision = registered("harness.decision.timeoutMs");
    let timeout = registered("memory.digest.timeoutSecs");
    let harness_model = registered("harness.model");
    registered("memory.digest.model");
    registered("webSearch.model");
    // A `config.json` integer outside the bounds is clamped and any other value reads as the default: each reader's
    // rule before the registry owned it.
    for (value, expected) in [
        (json!(0), 1000),
        (json!(1000), 1000),
        (json!(5000), 5000),
        (json!(15_000), 15_000),
        (json!(15_001), 15_000),
        (json!(u64::MAX), 15_000),
        (json!(-1), 5000),
        (json!(2500.5), 5000),
        (json!("2500"), 5000),
        (Value::Null, 5000),
    ] {
        let cfg = json!({"harness": {"decision": {"timeoutMs": value}}});
        assert_eq!(crate::harness::decision::timeout_from_config(&cfg).as_millis(), expected, "timeoutMs {value}");
        assert_eq!(decision.integer(&cfg), expected as i64, "timeoutMs {value}");
    }
    for (value, expected) in
        [(json!(0), 1), (json!(1), 1), (json!(600), 600), (json!(601), 600), (json!(-1), 120), (json!(2.5), 120)]
    {
        let cfg = json!({"memory": {"digest": {"timeoutSecs": value}}});
        assert_eq!(
            crate::harness::one_shot::digest_timeout(&cfg).as_secs(),
            expected,
            "timeoutSecs {value}"
        );
        assert_eq!(timeout.integer(&cfg), expected as i64, "timeoutSecs {value}");
    }
    assert_eq!(crate::harness::decision::timeout_from_config(&json!({})).as_millis(), 5000);
    assert_eq!(crate::harness::decision::timeout_from_config(&json!({"harness": "x"})).as_millis(), 5000);
    assert_eq!(crate::harness::one_shot::digest_timeout(&json!({})).as_secs(), 120);
    // A model id is trimmed; empty, not text, too long or with a control character reads as not configured.
    for (value, expected) in [
        (json!(" m1 "), Some("m1")),
        (json!(""), None),
        (json!("  "), None),
        (json!(5), None),
        (json!("a\nb"), None),
        (json!("x".repeat(201)), None),
    ] {
        let cfg = json!({"harness": {"model": value}});
        assert_eq!(harness_model.text(&cfg).as_deref(), expected, "harness.model {value}");
        assert_eq!(
            crate::harness::one_shot::digest_model_id(&cfg).as_deref(),
            expected,
            "digest fallback {value}"
        );
    }
    let digest = |model: Value| {
        crate::harness::one_shot::digest_model_id(&json!({
            "memory": {"digest": {"model": model}},
            "harness": {"model": "h"}
        }))
    };
    assert_eq!(digest(json!(" d ")).as_deref(), Some("d"));
    assert_eq!(digest(json!("")).as_deref(), Some("h"), "an empty digest model uses the conversation model");
    assert_eq!(digest(json!("a\u{1}b")).as_deref(), Some("h"));
    assert_eq!(crate::harness::one_shot::digest_model_id(&json!({})), None);
    let search = |config: Value| crate::aux_search::load_search_config(&config).model;
    assert_eq!(search(json!({})), "deepseek-v4-flash");
    assert_eq!(search(json!({"webSearch": {"model": " m "}})), "m");
    assert_eq!(search(json!({"webSearch": []})), "deepseek-v4-flash");
    assert_eq!(search(json!({"webSearch": {"model": "a\u{1}b"}})), "deepseek-v4-flash");
    assert_eq!(search(json!({"webSearch": {"model": "x".repeat(201)}})), "deepseek-v4-flash");
    // The route a turn builds carries the trimmed id; a blank id is not configured.
    let (_root, context) = model_fixture("settings model reader");
    let turn_model = |model: &str| {
        crate::harness::ModelRoute::from_runtime(&context, &json!({"harness": {"model": model}}))
            .map(|built| built.model_name().to_string())
    };
    assert_eq!(turn_model(" padded "), Ok("padded".to_string()));
    assert_eq!(turn_model("  "), Err("harness model is not configured".to_string()));
}

#[test]
fn model_and_cost_settings_have_no_reader_default() {
    // Each reader reads its setting through the registry (`settings/registry/model.rs`), never by its own pointer or
    // default.
    let readers = [
        ("harness.rs", include_str!("../../harness.rs")),
        ("harness/routes.rs", include_str!("../../harness/routes.rs")),
        ("harness/budget.rs", include_str!("../../harness/budget.rs")),
        ("harness/decision.rs", include_str!("../../harness/decision.rs")),
        ("harness/one_shot.rs", include_str!("../../harness/one_shot.rs")),
        ("aux_search.rs", include_str!("../../aux_search.rs")),
    ];
    let owned = [
        "/harness/model",
        "/harness/routes",
        "/harness/contextTokens",
        "/harness/historyShare",
        "/harness/decision/timeoutMs",
        "/memory/digest/model",
        "/memory/digest/timeoutSecs",
        "/webSearch/model",
        "deepseek-v4-flash",
    ];
    for (file, source) in readers {
        for needle in owned {
            assert!(!source.contains(needle), "{file} reads {needle} itself; read it through settings::registry()");
        }
    }
    let registry = include_str!("../registry/model.rs");
    for needle in owned {
        assert!(registry.contains(needle), "settings/registry/model.rs owns {needle}");
    }
}

#[test]
fn harness_route_list_uses_store_on_next_read_and_keeps_ordered_history() {
    let (root, context) = model_fixture("route list upgrade");
    assert_eq!(set_quiet(&context, json!(4500)).0, 200, "start with an existing settings store");
    let file_routes = json!([
        {"id": "first", "model": " file-first ", "note": "ignored"},
        {"id": "second", "model": "file-second", "protocol": "responses", "search": "off", "reasoningEffort": "high", "maxInputTokens": 32000, "maxOutputTokens": 1, "retry429": false}
    ]);
    let seeded = json!([
        {"id": "first", "model": "file-first", "reasoningEffort": null, "maxOutputTokens": 4096, "retry429": true},
        {"id": "second", "model": "file-second", "protocol": "responses", "search": "off", "reasoningEffort": "high", "maxInputTokens": 32000, "maxOutputTokens": 1, "retry429": false}
    ]);
    write_config(&root, |config| config["harness"] = json!({"model": "fallback", "routes": file_routes.clone()}));
    assert_eq!(next_turn_model(&context).as_deref(), Ok("file-first"));
    assert_eq!(setting_view(&context, ROUTES_KEY)["stored"], Value::Null, "reading alone is not a migration");
    let (status, reply) = set_setting(&context, ROUTES_KEY, seeded.clone());
    assert_eq!((status, &reply["revision"], &reply["changed"]), (200, &json!(1), &json!(false)), "{reply}");
    assert_eq!(stored_config(&root)["harness"]["routes"], file_routes, "seeding keeps the equivalent legacy spelling");
    assert_eq!(StoreProbe::at(&root.0).user_version(), 1, "a global route list uses the existing schema");

    let reversed = json!([seeded[1], seeded[0]]);
    let (status, reply) = set_setting(&context, ROUTES_KEY, reversed.clone());
    assert_eq!((status, &reply["revision"], &reply["value"]), (200, &json!(2), &reversed), "{reply}");
    assert_eq!(stored_config(&root)["harness"]["routes"], file_routes, "explicit edits leave bootstrap untouched");
    write_config(&root, |config| config["harness"]["routes"] = file_routes);
    let view = setting_view(&context, ROUTES_KEY);
    assert_eq!(view["kind"], json!({"type": "route list", "minItems": 1, "maxItems": 8}));
    assert_eq!((&view["stored"], &view["value"], &view["default"]), (&reversed, &reversed, &Value::Null));
    assert_eq!(next_turn_model(&context).as_deref(), Ok("file-second"));
    assert_eq!(next_digest(&context).0.as_deref(), Some("file-second"));
    let (status, models) = admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!(status, 200, "{models}");
    assert_eq!(models["routes"][0]["protocol"], "responses");
    assert_eq!(models["routes"][0]["search"], "off");
    assert_eq!(models["routes"][0]["maxInputTokens"], 32_000);
    assert!(models["routes"][1]["maxInputTokens"].is_null());
    assert!(models["turnLimits"].is_object());
    assert!(models["workCoverage"].is_object());

    let (_, status, reply) = confirmed_route_reset(&context);
    assert_eq!((status, &reply["value"]), (200, &Value::Null), "{reply}");
    assert!(reply.get("mirrorError").is_none());
    assert_eq!(stored_config(&root)["harness"]["routes"][0]["id"], "first", "the file still holds the old list");
    let context = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(next_turn_model(&context).as_deref(), Ok("fallback"), "a restart reads the committed reset");
    context.migrate_settings_from_config_json().unwrap();
    assert!(stored_config(&root).pointer("/harness/routes").is_none(), "stored null wins over the legacy list");

    let (entries, _) = history_page(&context, "?setting=harness.routes");
    assert_eq!(entries.len(), 3, "{entries:?}");
    assert_eq!((&entries[2]["source"], &entries[2]["new"]), (&json!("migration"), &seeded));
    assert_eq!((&entries[1]["source"], &entries[1]["old"], &entries[1]["new"]), (&json!("console"), &seeded, &reversed));
    assert_eq!((&entries[0]["source"], &entries[0]["old"], &entries[0]["new"]), (&json!("reset"), &reversed, &Value::Null));
    let preview = route_preview_ok(&context, &entries[0]["entry"]);
    let (status, reply) = route_undo(&context, &entries[0]["entry"], preview["routeRevision"].clone());
    assert_eq!((status, &reply["stored"]), (200, &reversed), "{reply}");
    assert!(stored_config(&root).pointer("/harness/routes").is_none());
    assert_eq!(next_turn_model(&context).as_deref(), Ok("file-second"));
    let (entries, _) = history_page(&context, "?setting=harness.routes");
    assert_eq!((&entries[0]["source"], &entries[0]["new"]), (&json!("undo"), &reversed));
}

#[test]
fn harness_route_list_refuses_invalid_inputs_without_echoing_them() {
    let (root, context) = model_fixture("invalid route list");
    let invalid = json!([{"id": "first", "model": "model-a"}, {"id": "second", "model": "model-b", "retry429": "bad-input"}]);
    write_config(&root, |config| {
        config["harness"] = json!({"model": "fallback", "routes": invalid.clone()});
    });
    let error = "harness route 2 is invalid (retry429)";
    assert_eq!(next_turn_model(&context), Err(error.to_string()), "an invalid file list cannot fall back");
    let (status, reply) = admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!((status, &reply["error"], &reply["routes"]), (200, &json!(error), &json!([])));
    assert!(reply["conversations"].as_array().is_some_and(|rows| !rows.is_empty()));
    let before = std::fs::read(root.0.join("config/config.json")).unwrap();
    let bounds = "harness routes must be a list of 1 to 8 routes";
    for (value, expected) in [
        (invalid, error),
        (json!([{"id": "a", "model": "first"}, {"id": "a", "model": "second"}]), "harness route 2 is invalid (id)"),
        (json!([{"id": "a", "model": "first", "maxInputTokens": 0}]), "harness route 1 is invalid (maxInputTokens)"),
        (json!([{"id": "a", "model": "first", "search": "native"}]), "harness route 1 is invalid (native search requires responses)"),
        (json!([]), bounds),
        (Value::Null, bounds),
        (json!({"id": "a", "model": "first"}), bounds),
    ] {
        let (status, reply) = set_setting(&context, ROUTES_KEY, value);
        assert_eq!(status, 400, "{reply}");
        assert_eq!(reply["error"], expected, "route validation reports a position and field or the list bounds");
    }
    let request = json!({"setting": ROUTES_KEY, "value": [{"id": "agent", "model": "model-a"}]});
    let (status, reply) = agent_request(&context, "POST", "/api/settings/set", Some(&request), "fixture-agent-token");
    assert_eq!(status, 403, "{reply}");
    assert!(!settings_db(&root).exists());
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), before);
    assert_eq!(set_quiet(&context, json!(4500)).0, 200);
    assert!(history_page(&context, "?setting=harness.routes").0.is_empty(), "an invalid file list is not seeded");
    let valid = json!([{"id": "new", "model": "model-new"}]);
    write_config(&root, |config| config["harness"]["routes"] = valid);
    StoreProbe::at(&root.0).insert_value(ROUTES_KEY, "[]");
    assert_eq!(next_turn_model(&context).as_deref(), Ok("model-new"), "an invalid stored list does not replace the file");
}

#[test]
fn harness_route_list_masks_credentials_in_settings_responses() {
    let (root, context) = settings_fixture("route list credential masking");
    let credential = "fixture-model-credential";
    std::fs::write(root.0.join("config/harness-api-key"), credential).unwrap();
    let routes = json!([{"id": format!("route-{credential}"), "model": format!("model-{credential}")}]);
    write_config(&root, |config| config["harness"] = json!({"routes": routes}));
    assert_eq!(set_quiet(&context, json!(4500)).0, 200, "seed the list");
    let view = setting_view(&context, ROUTES_KEY);
    assert_eq!(view["stored"][0]["id"], "route-[REDACTED]", "the stored route list masks the credential");
    assert_eq!(view["value"][0]["model"], "model-[REDACTED]");
    assert_eq!(view["redacted"], true);
    assert!(!view.to_string().contains(credential));
    let edit = json!([{"id": "new", "model": format!("new-{credential}")}]);
    let (status, reply) = set_setting(&context, ROUTES_KEY, edit);
    assert_eq!((status, &reply["value"][0]["model"]), (200, &json!("new-[REDACTED]")));
    let (entries, _) = history_page(&context, "?setting=harness.routes");
    assert_eq!(entries[0]["old"][0]["model"], "model-[REDACTED]");
    assert_eq!(entries[0]["new"][0]["model"], "new-[REDACTED]");
    assert!(!json!(entries).to_string().contains(credential));
    let preview = route_preview_ok(&context, &entries[0]["entry"]);
    let (status, reply) = route_undo(&context, &entries[0]["entry"], preview["routeRevision"].clone());
    assert_eq!((status, &reply["stored"][0]["model"]), (200, &json!("model-[REDACTED]")));
    assert_eq!(stored_config(&root)["harness"]["routes"][0]["model"], format!("model-{credential}"));
}

#[test]
fn stored_model_and_cost_rows_the_registry_refuses_are_not_applied() {
    // Rows written by another release or by hand are checked again when overlaid, and never clamped.
    let (root, context) = model_fixture("settings model old rows");
    let config_path = root.0.join("config/config.json");
    let file_before = std::fs::read(&config_path).unwrap();
    for (key, value) in [("harness.model", json!("store-model")), ("harness.decision.timeoutMs", json!(2500)), ("memory.digest.timeoutSecs", json!(45))] {
        let (status, body) = set_setting(&context, key, value);
        assert_eq!(status, 200, "{key}: {body}");
    }
    assert_eq!(next_turn_model(&context), Ok("store-model".to_string()));
    // The bootstrap file alone cannot supply the new values.
    std::fs::write(&config_path, &file_before).unwrap();
    let store = StoreProbe::at(&root.0);
    store.set_value("harness.model", &json!("bad\nid").to_string());
    store.set_value("harness.decision.timeoutMs", "15001");
    store.set_value("memory.digest.timeoutSecs", "not json");
    store.insert_value("harness.historyShare", "\"0.5\"");
    assert_eq!(
        next_turn_model(&context),
        Err("harness model is not configured".to_string()),
        "a stored model id with a control character is not applied"
    );
    assert_eq!(crate::harness::decision::timeout_from_config(&context.load_config().unwrap()).as_millis(), 5000,
        "an invalid stored timeout must fall back to the default");
    assert_eq!(next_history_limits(&context), (64_000, 0.82), "a mistyped history share is ignored");
    assert_eq!(next_digest(&context), (None, 120));
    for key in ["harness.model", "harness.decision.timeoutMs", "harness.historyShare", "memory.digest.timeoutSecs"] {
        assert_eq!(setting_view(&context, key)["stored"], Value::Null, "{key}");
    }
    assert_eq!(setting_view(&context, "harness.model")["value"], Value::Null, "not configured");
    let (status, body) = set_setting(&context, "harness.model", json!("fixed-model"));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["revision"], 2);
    assert_eq!(next_turn_model(&context), Ok("fixed-model".to_string()));
    assert_eq!(audit_rows(&root).last().unwrap()["old"], json!("bad\nid").to_string(), "the audit keeps what was stored");
}

#[test]
fn model_id_length_counts_characters_not_utf16_units() {
    // The limit is 200 characters (`settings/kinds/model_id.rs` `model_id`), not UTF-16 units: a character outside the
    // BMP is two units.
    let (_root, context) = model_fixture("settings model length");
    let astral = |count: usize| "\u{1F600}".repeat(count);
    let (status, body) = set_setting(&context, "harness.model", json!(astral(101)));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["value"], json!(astral(101)), "101 characters (202 UTF-16 units) are accepted");
    assert_eq!(next_turn_model(&context), Ok(astral(101)));
    let (status, body) = set_setting(&context, "harness.model", json!(astral(201)));
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        body["error"],
        "harness.model must be a model id of 1 to 200 characters without control characters"
    );
    assert_eq!(next_turn_model(&context), Ok(astral(101)), "a refused id keeps the old value");
}

#[test]
fn model_and_cost_settings_written_at_once_all_commit() {
    let (root, context) = model_fixture("settings model concurrent");
    let apply = |key: &str, value: Value| crate::settings::apply(&context, key, &value, "administrator", "console");
    let applied = std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            for _ in 0..20 {
                let (window, share) = next_history_limits(&context);
                assert!(matches!(window, 64_000 | 4096), "{window}");
                assert_eq!(share, 0.82);
            }
        });
        let writers = [
            scope.spawn(|| apply("harness.model", json!("m-a"))),
            scope.spawn(|| apply("harness.contextTokens", json!({"primary": 4096}))),
            scope.spawn(|| apply("webSearch.model", json!("s-a"))),
        ];
        reader.join().unwrap();
        writers.map(|writer| writer.join().unwrap().unwrap())
    });
    for (index, applied) in applied.iter().enumerate() {
        assert!(applied.changed && applied.revision == 1, "writer {index}");
    }
    assert_eq!(next_turn_model(&context), Ok("m-a".to_string()));
    assert_eq!(next_history_limits(&context), (4096, 0.82));
    assert_eq!(next_search_model(&context), "s-a");
    let mut keys: Vec<String> = audit_rows(&root).iter().map(|row| row["key"].as_str().unwrap().to_string()).collect();
    keys.sort();
    assert_eq!(keys, ["harness.contextTokens", "harness.model", "webSearch.model"]);
}

#[test]
fn model_setting_cut_off_before_its_audit_row_leaves_the_old_model() {
    let (root, context) = model_fixture("settings model rollback");
    let (status, body) = set_setting(&context, "harness.model", json!("first-model"));
    assert_eq!(status, 200, "{body}");
    crate::settings::FAIL_BEFORE_AUDIT.with(|fail| fail.set(true));
    let (status, body) = set_setting(&context, "harness.model", json!("second-model"));
    assert_eq!(status, 503, "{body}");
    assert_eq!(next_turn_model(&context), Ok("first-model".to_string()), "the next turn uses the last committed model");
    assert_eq!(audit_rows(&root).len(), 1, "and no audit row");
    let (status, body) = set_setting(&context, "harness.model", json!("second-model"));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["revision"], 2);
}

#[test]
fn a_store_from_before_the_model_settings_is_read_and_extended() {
    // A store an earlier release wrote holds older keys only; a full restore brings such a store back byte for byte.
    let (root, context) = model_fixture("settings model older store");
    let (status, body) = set_quiet(&context, json!(4500));
    assert_eq!(status, 200, "{body}");
    for suffix in ["-wal", "-shm", "-journal"] {
        assert!(!root.0.join(format!("data/settings.db{suffix}")).exists(), "settings.db{suffix} was left");
    }
    let older = std::fs::read(settings_db(&root)).unwrap();
    // This release reads it: the older key applies, the new keys read the file or their defaults.
    assert_eq!(next_use_quiet(&context), Some(4500));
    assert_eq!(next_history_limits(&context), (64_000, 0.82));
    assert_eq!(next_turn_model(&context), Err("harness model is not configured".to_string()));
    // And extends it: the same schema version, the older row untouched.
    let (status, body) = set_setting(&context, "harness.contextTokens", json!({"primary": 32_000}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["revision"], 1);
    assert_eq!(next_history_limits(&context), (32_000, 0.82));
    assert_eq!(next_use_quiet(&context), Some(4500));
    let version = StoreProbe::at(&root.0).user_version();
    assert_eq!(version, 1, "these settings need no new schema");
    // Restoring the older store over it brings back exactly what it held.
    for suffix in ["-wal", "-shm", "-journal"] {
        assert!(!root.0.join(format!("data/settings.db{suffix}")).exists(), "settings.db{suffix} was left");
    }
    std::fs::write(settings_db(&root), &older).unwrap();
    assert_eq!(next_use_quiet(&context), Some(4500));
    assert_eq!(setting_view(&context, "harness.contextTokens")["stored"], Value::Null, "the restored store has no model settings");
    assert_eq!(next_history_limits(&context), (64_000, 0.82), "the absent setting returns to its default");
    let (status, body) = set_setting(&context, "harness.model", json!("after-restore"));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["revision"], 1);
    assert_eq!(next_turn_model(&context), Ok("after-restore".to_string()));
    let rows = audit_rows(&root);
    assert_eq!(rows.len(), 2, "the restored row and the new model: {rows:?}");
    assert_eq!(rows[1]["key"], "harness.model");
    assert_eq!(next_history_limits(&context), (64_000, 0.82));
}

#[test]
fn ticket443_harness_api_base_url_normalization_fallback_reset_and_undo() {
    let (root, context) = model_fixture("ticket443 api base url");
    let default_endpoint = context.dependency_url("model").unwrap().trim_end_matches('/').to_string();

    let view = setting_view(&context, "harness.apiBaseUrl");
    assert_eq!(view["value"], Value::Null, "unset apiBaseUrl must report value=null: {view}");
    assert_eq!(view["default"], Value::Null);
    assert_eq!(view["stored"], Value::Null);
    assert_eq!(view["kind"], json!({"type": "model endpoint", "maxChars": 2048}));
    assert_eq!(
        view["fallback"],
        json!({"source": "dependencies.json", "value": default_endpoint}),
        "unset apiBaseUrl must expose dependencies.json fallback: {view}"
    );

    let (status, models_view) = admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!(status, 200, "{models_view}");
    assert_eq!(models_view["effectiveModelEndpoint"], json!(default_endpoint));
    assert_eq!(models_view["effectiveModelEndpointSource"], json!("dependencies.json"));

    let (status, reply) = set_setting(&context, "harness.apiBaseUrl", json!("https://api.example.com/compatible-mode/v1/"));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["value"], json!("https://api.example.com/compatible-mode/v1"));

    let (status, models_view) = admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!(status, 200, "{models_view}");
    assert_eq!(models_view["effectiveModelEndpoint"], json!("https://api.example.com/compatible-mode/v1"));
    assert_eq!(models_view["effectiveModelEndpointSource"], json!("settings"));

    let (status, reply) = set_setting(&context, "harness.apiBaseUrl", json!("http://127.0.0.1:8317/"));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["value"], json!("http://127.0.0.1:8317"));

    let (status, reply) = set_setting(&context, "harness.apiBaseUrl", json!("https://api.example.com"));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["value"], json!("https://api.example.com"));

    let long_url = format!("https://api.example.com/{}", "a".repeat(2040));
    for invalid in [
        json!(""),
        json!(" https://api.example.com/v1"),
        json!("https://api.example.com/v1 "),
        json!("https://api.example.com/a b"),
        json!("https://api.example.com\\v1"),
        json!("https://user@api.example.com/v1"),
        json!("https://api.example.com/v1?k=1"),
        json!("https://api.example.com/v1#frag"),
        json!("https://api.example.com/../v1"),
        json!("https://api.example.com//v1"),
        json!("https://api.example.com/%2fv1"),
        json!("https://0.0.0.0/v1"),
        json!("https://api.example.com:0/v1"),
        json!("http://api.example.com/v1"),
        json!(long_url),
        Value::Null,
        json!(123),
    ] {
        let (status, err_reply) = set_setting(&context, "harness.apiBaseUrl", invalid.clone());
        assert_eq!(status, 400, "invalid url must be refused: {invalid} -> {err_reply}");
    }

    let (status, reset_reply) = post(&context, "/api/settings/reset", json!({"setting": "harness.apiBaseUrl"}));
    assert_eq!(status, 200, "{reset_reply}");
    assert_eq!(reset_reply["value"], Value::Null);
    let after_reset = setting_view(&context, "harness.apiBaseUrl");
    assert_eq!(after_reset["value"], Value::Null);
    assert_eq!(after_reset["fallback"], json!({"source": "dependencies.json", "value": default_endpoint}));
    let (status, models_view) = admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!(status, 200, "{models_view}");
    assert_eq!(models_view["effectiveModelEndpoint"], json!(default_endpoint));
    assert_eq!(models_view["effectiveModelEndpointSource"], json!("dependencies.json"));

    let (entries, _) = history_page(&context, "?setting=harness.apiBaseUrl");
    let (status, undo_reply) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
    assert_eq!(status, 200, "{undo_reply}");
    assert_eq!(undo_reply["stored"], json!("https://api.example.com"));
    assert!(stored_config(&root).pointer("/harness/apiBaseUrl").is_none());
}

#[test]
fn harness_route_list_view_fails_closed_and_redacts_invalid_non_null_routes() {
    let (root, context) = settings_fixture("invalid route list view");
    let credential = "fixture-invalid-route-tok";
    std::fs::write(root.0.join("config/harness-api-key"), credential).unwrap();

    // Case 1: invalid array element with leaked credential in extra field + invalid retry429.
    let invalid_array = json!([
        {"id": "first", "model": format!("m-{credential}"), "retry429": "bad", "extra": credential}
    ]);
    write_config(&root, |config| {
        config["harness"] = json!({"model": "fallback", "routes": invalid_array.clone()});
    });
    let loaded = context.load_config().unwrap();
    assert_ne!(
        crate::settings::HARNESS_ROUTES.read(&loaded),
        Value::Null,
        "invalid non-null harness.routes must not read as null fallback"
    );
    let view = setting_view(&context, ROUTES_KEY);
    assert_ne!(view["value"], Value::Null, "settings view must not show invalid routes as null: {view}");
    assert_eq!(view["redacted"], json!(true), "{view}");
    assert!(!view.to_string().contains(credential), "settings view must redact credentials: {view}");

    // Case 2: invalid non-array object holding a credential in both key and value.
    let invalid_obj = json!({format!("key-{credential}"): format!("val-{credential}")});
    write_config(&root, |config| {
        config["harness"]["routes"] = invalid_obj;
    });
    let view_obj = setting_view(&context, ROUTES_KEY);
    assert_ne!(view_obj["value"], Value::Null, "invalid object routes must not read as null: {view_obj}");
    assert_eq!(view_obj["redacted"], json!(true), "{view_obj}");
    assert!(!view_obj.to_string().contains(credential), "object routes must redact credentials: {view_obj}");

    // Seed must still reject invalid routes when another setting is saved.
    assert_eq!(set_quiet(&context, json!(4500)).0, 200);
    assert!(history_page(&context, "?setting=harness.routes").0.is_empty(), "invalid routes must not seed");
}

#[test]
fn harness_route_list_undo_preserves_fail_closed_over_unseeded_invalid_file_value() {
    // Part A: When config.json originally held an invalid (never seeded) harness.routes,
    // undoing the first valid set must refuse with 409 rather than deleting /harness/routes
    // and silently falling back to harness.model.
    let (root, context) = model_fixture("undo over unseeded invalid routes");
    let invalid = json!([{"id": "first", "model": "model-a", "retry429": "bad-input"}]);
    write_config(&root, |config| {
        config["harness"] = json!({"model": "fallback", "routes": invalid});
    });
    assert!(next_turn_model(&context).is_err(), "invalid file routes must fail closed");

    let valid = json!([{"id": "valid", "model": "model-valid"}]);
    let (status, reply) = set_setting(&context, ROUTES_KEY, valid.clone());
    assert_eq!(status, 200, "{reply}");
    let (entries, _) = history_page(&context, "?setting=harness.routes");
    assert_eq!(entries.len(), 1, "invalid file routes must not seed: {entries:?}");
    assert!(entries[0]["old"].is_null());

    let (status, reply) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
    assert_eq!(status, 409, "undo over unseeded invalid routes must refuse: {reply}");
    assert_ne!(
        next_turn_model(&context).as_deref(),
        Ok("fallback"),
        "undo must never silently fall back to harness.model"
    );
    assert_eq!(next_turn_model(&context).as_deref(), Ok("model-valid"));
    assert_eq!(stored_config(&root)["harness"]["routes"], invalid);

    // Explicit reset intentionally clears routes to fall back to harness.model.
    let (_, status, reply) = confirmed_route_reset(&context);
    assert_eq!((status, &reply["value"]), (200, &Value::Null), "{reply}");
    assert_eq!(next_turn_model(&context).as_deref(), Ok("fallback"));

    // Part B: When config.json originally had NO harness.routes, undoing the first set still succeeds.
    let (root_clean, ctx_clean) = model_fixture("undo over absent routes");
    write_config(&root_clean, |config| {
        config["harness"] = json!({"model": "fallback"});
    });
    let (status, reply) = set_setting(&ctx_clean, ROUTES_KEY, valid);
    assert_eq!(status, 200, "{reply}");
    let (entries_clean, _) = history_page(&ctx_clean, "?setting=harness.routes");
    let entry = &entries_clean[0]["entry"];
    let preview = route_preview_ok(&ctx_clean, entry);
    let (status, reply) = route_undo(&ctx_clean, entry, preview["routeRevision"].clone());
    assert_eq!(status, 200, "undo over absent routes must still restore fallback: {reply}");
    assert_eq!(next_turn_model(&ctx_clean).as_deref(), Ok("fallback"));
    assert!(stored_config(&root_clean)["harness"].get("routes").is_none());
}

#[test]
fn settings_startup_masks_a_disk_key_rotated_before_the_first_explicit_write() {
    let (root, context) = settings_fixture("route history immediately after migration");
    let old = "fixture-rotation-key";
    let path = root.0.join("config/harness-api-key");
    std::fs::write(&path, old).unwrap();
    write_config(&root, |cfg| cfg["harness"] = json!({"routes":[{"id": "a", "model":format!("model-{old}")}]}));
    context.migrate_settings_from_config_json().unwrap();
    assert!(!json!(audit_rows(&root)).to_string().contains(old), "migration stored the disk key");
    std::fs::write(path, "fixture-replacement-key").unwrap();
    context.migrate_settings_from_config_json().unwrap();
    let (rows, _) = history_page(&context, "?setting=harness.routes");
    assert!(rows.is_empty(), "a credential-bearing route must not migrate");
    assert!(stored_config(&root).pointer("/harness/routes").is_some());
    let view = setting_view(&context, ROUTES_KEY);
    assert_eq!(view["value"][0]["model"], "model-[REDACTED]");
    assert!(!view.to_string().contains(old), "the old disk key was exposed");
}

#[test]
fn harness_route_list_history_redacts_rotated_credentials() {
    // Part A: Disk credential (`config/harness-api-key`) rotated to a new key (and later removed).
    let (disk_root, disk_ctx) = settings_fixture("route history disk key rotation");
    let old_disk = "fixture-old-disk-tok-277";
    let new_disk = "fixture-new-disk-tok-277";
    std::fs::write(disk_root.0.join("config/harness-api-key"), old_disk).unwrap();
    let initial_routes = json!([
        {"id": format!("r-{old_disk}"), "model": format!("m-{old_disk}")}
    ]);
    write_config(&disk_root, |cfg| cfg["harness"] = json!({"routes": initial_routes}));
    assert_eq!(set_quiet(&disk_ctx, json!(4500)).0, 200, "seed routes while old_disk is active");
    let updated_routes = json!([
        {"id": "clean-route", "model": "clean-model"}
    ]);
    assert_eq!(set_setting(&disk_ctx, ROUTES_KEY, updated_routes).0, 200);

    // Rotate config/harness-api-key on disk to new_disk.
    std::fs::write(disk_root.0.join("config/harness-api-key"), new_disk).unwrap();
    let (entries, _) = history_page(&disk_ctx, "?setting=harness.routes");
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert!(
        !json!(entries).to_string().contains(old_disk),
        "history must redact rotated disk key: {entries:?}"
    );
    assert_eq!(entries[0]["old"][0]["model"], "m-[REDACTED]");
    assert_eq!(entries[1]["new"][0]["id"], "r-[REDACTED]");

    // Removing config/harness-api-key completely must still keep the historical key masked.
    std::fs::remove_file(disk_root.0.join("config/harness-api-key")).unwrap();
    let (entries_removed, _) = history_page(&disk_ctx, "?setting=harness.routes");
    assert!(
        !json!(entries_removed).to_string().contains(old_disk),
        "history must still redact removed disk key: {entries_removed:?}"
    );
    let entry = &entries_removed[0]["entry"];
    let preview = route_preview_ok(&disk_ctx, entry);
    assert!(!preview.to_string().contains(old_disk));
    let (undo_st, undo_reply) = route_undo(&disk_ctx, entry, preview["routeRevision"].clone());
    assert_eq!(undo_st, 200, "{undo_reply}");
    assert!(
        !undo_reply.to_string().contains(old_disk),
        "undo reply must redact historical rotated disk key: {undo_reply}"
    );

    // Part B: DB secret (`harness.apiKey`) rotated to a new key and then reset.
    let (db_root, db_ctx) = settings_fixture("route history db key rotation");
    let old_db = "fixture-old-db-tok-277";
    let new_db = "fixture-new-db-tok-277";
    let routes_with_db_key = json!([
        {"id": format!("r-{old_db}"), "model": format!("m-{old_db}")}
    ]);
    let (st, reply) = set_setting(&db_ctx, ROUTES_KEY, routes_with_db_key);
    assert_eq!(st, 200, "{reply}");
    let (st, reply) = set_setting(&db_ctx, "harness.apiKey", json!(old_db));
    assert_eq!(st, 200, "{reply}");
    let (st, reply) = set_setting(&db_ctx, "harness.apiKey", json!(new_db));
    assert_eq!(st, 200, "{reply}");
    let (st, reply) = post(&db_ctx, "/api/settings/reset", json!({"setting": "harness.apiKey"}));
    assert_eq!(st, 200, "{reply}");

    let (db_entries, _) = history_page(&db_ctx, "?setting=harness.routes");
    assert!(
        !json!(db_entries).to_string().contains(old_db),
        "history must redact rotated and reset DB key: {db_entries:?}"
    );
    let view = setting_view(&db_ctx, ROUTES_KEY);
    assert!(
        !view.to_string().contains(old_db),
        "settings view must redact rotated DB key: {view}"
    );
    let (m_st, models_reply) = admin_request(&db_ctx, "GET", "/api/settings/models", None);
    assert_eq!(m_st, 200, "{models_reply}");
    assert!(
        !models_reply.to_string().contains(old_db),
        "models API must redact rotated DB key: {models_reply}"
    );
    let raw_db = std::fs::read(db_root.0.join("data/settings.db")).unwrap();
    assert!(
        !raw_db.windows(old_db.len()).any(|w| w == old_db.as_bytes()),
        "raw settings.db must retain zero bytes of rotated DB secret"
    );
}

#[test]
fn models_decision_route_collision_uses_authoritative_route_index() {
    let (root, context) = model_fixture("models decision collision");
    std::fs::write(root.0.join("config/harness-api-key"), "fixture-route-key-a").unwrap();
    write_config(&root, |config| {
        config["harness"] = json!({
            "routes": [
                {"id": "fixture-route-key-b", "model": "fixture-main"},
                {"id": "fixture-route-key-a", "model": "fixture-small"}
            ],
            "decision": {"route": "fixture-route-key-a"}
        });
    });

    assert_eq!(set_quiet(&context, json!(4500)).0, 200);
    std::fs::write(root.0.join("config/harness-api-key"), "fixture-route-key-b").unwrap();

    let (status, reply) = admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["routes"][0]["id"], "[REDACTED]");
    assert_eq!(reply["routes"][1]["id"], "[REDACTED]");
    assert!(!reply.to_string().contains("fixture-route-key-"));
    assert_eq!(reply["chainState"], "ready");
    assert_eq!(reply["decisionState"], "matched");
    assert_eq!(reply["decisionRouteIndex"], json!(1), "{reply}");
    assert_eq!(reply["firstRouteIndex"], json!(0), "{reply}");
}

#[test]
fn models_chain_and_decision_states_contract() {
    let (root, context) = model_fixture("models chain decision states");
    let models = || {
        let (status, reply) = admin_request(&context, "GET", "/api/settings/models", None);
        assert_eq!(status, 200, "{reply}");
        reply
    };

    write_config(&root, |config| config["harness"] = json!({"model": "fixture-default"}));
    let reply = models();
    assert_eq!(reply["chainState"], "ready");
    assert_eq!(reply["decisionState"], "off");
    assert_eq!(reply["decisionRouteIndex"], Value::Null);
    assert_eq!(reply["firstRouteIndex"], json!(0));

    write_config(&root, |cfg| cfg["harness"] = json!({"model":"fallback","decision":{"route":"fallback"}}));
    let reply = models();
    assert_eq!(reply["decisionState"], "matched");
    assert_eq!(reply["decisionRouteIndex"], 0);

    write_config(&root, |config| {
        config["harness"] = json!({
            "routes": [{"id": "only", "model": "fixture-default"}],
            "decision": {"route": "gone"}
        });
    });
    let reply = models();
    assert_eq!(reply["chainState"], "ready");
    assert_eq!(reply["decisionState"], "missing");
    assert_eq!(reply["decisionRouteIndex"], Value::Null);
    assert_eq!(reply["firstRouteIndex"], json!(0));

    write_config(&root, |config| config["harness"] = json!({}));
    let reply = models();
    assert_eq!(reply["chainState"], "missing-model");
    assert_eq!(reply["decisionState"], "off");
    assert_eq!(reply["firstRouteIndex"], Value::Null);

    write_config(&root, |config| config["harness"] = json!({"decision": {"route": "gone"}}));
    let reply = models();
    assert_eq!(reply["chainState"], "missing-model");
    assert_eq!(reply["decisionState"], "missing");
    assert_eq!(reply["decisionRouteIndex"], Value::Null);
    assert_eq!(reply["firstRouteIndex"], Value::Null);

    write_config(&root, |config| {
        config["harness"] = json!({
            "model": "fixture-default",
            "routes": [{"id": "bad", "model": "m", "retry429": "bad"}],
            "decision": {"route": "bad"}
        });
    });
    let reply = models();
    assert_eq!(reply["chainState"], "invalid-list");
    assert_eq!(reply["decisionState"], "unavailable");
    assert_eq!(reply["decisionRouteIndex"], Value::Null);
    assert_eq!(reply["firstRouteIndex"], Value::Null);
}

#[test]
fn models_states_unavailable_when_settings_store_is_unreadable() {
    let (root, context) = model_fixture("models store unavailable");
    write_config(&root, |cfg| cfg["harness"] = json!({"model":"fallback","decision":{"route":"fallback"}}));
    std::fs::write(settings_db(&root), b"invalid store").unwrap();

    let (status, reply) = admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!(status, 503, "{reply}");
    assert!(reply.get("routes").is_none());
    assert!(reply.get("decisionRoute").is_none());
    assert_eq!(reply["decisionRouteIndex"], Value::Null);
    assert_eq!(reply["firstRouteIndex"], Value::Null);
}

#[test]
fn decision_route_settings_and_route_deletion_warnings() {
    let (_root, context) = model_fixture("settings decision route");

    // Defaults and schema metadata
    let route_view = setting_view(&context, "harness.decision.route");
    assert_eq!(route_view["group"], "model and cost");
    assert_eq!(route_view["applies"], "live");
    assert_eq!(route_view["default"], Value::Null);
    assert_eq!(route_view["kind"], json!({"type": "route id", "maxChars": 64}));

    let timeout_view = setting_view(&context, "harness.decision.timeoutMs");
    assert_eq!(timeout_view["group"], "model and cost");
    assert_eq!(timeout_view["applies"], "live");
    assert_eq!(timeout_view["default"], 5000);
    assert_eq!(timeout_view["kind"], json!({"type": "integer", "min": 1000, "max": 15000}));

    // Agent token is forbidden
    let (st, _) = agent_request(
        &context,
        "POST",
        "/api/settings/set",
        Some(&json!({"setting": "harness.decision.route", "value": "fast"})),
        "fixture-agent-token",
    );
    assert_eq!(st, 403);
    let (st, _) = agent_request(
        &context,
        "POST",
        "/api/settings/set",
        Some(&json!({"setting": "harness.decision.timeoutMs", "value": 3000})),
        "fixture-agent-token",
    );
    assert_eq!(st, 403);

    // Invalid inputs refused
    for bad in [json!(""), json!("default"), json!("bad/id"), json!("a b")] {
        let (st, _) = set_setting(&context, "harness.decision.route", bad);
        assert_eq!(st, 400);
    }
    for bad in [json!(999), json!(15_001), json!(true), json!("5000")] {
        let (st, _) = set_setting(&context, "harness.decision.timeoutMs", bad);
        assert_eq!(st, 400);
    }

    // Configure chain and decision route
    let (st, reply) = set_setting(
        &context,
        ROUTES_KEY,
        json!([
            {"id": "main", "model": "openai/gpt-4o"},
            {"id": "fast", "model": "openai/gpt-4o-mini"}
        ]),
    );
    assert_eq!(st, 200, "{reply}");
    let (st, reply) = set_setting(&context, "harness.decision.route", json!("fast"));
    assert_eq!(st, 200, "{reply}");
    let (st, reply) = set_setting(&context, "harness.decision.timeoutMs", json!(2500));
    assert_eq!(st, 200, "{reply}");

    let (m_st, models_reply) = admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!(m_st, 200, "{models_reply}");
    assert_eq!(models_reply["decisionRoute"], json!("fast"));
    assert_eq!(models_reply["decisionRouteInChain"], json!(true));
    assert_eq!(models_reply["decisionRouteWarning"], Value::Null);

    // Removing the referenced decision route warns both in set response and /api/settings/models
    let (st, reply) = set_setting(
        &context,
        ROUTES_KEY,
        json!([{"id": "main", "model": "openai/gpt-4o"}]),
    );
    assert_eq!(st, 200, "{reply}");
    let warnings = reply["warnings"].as_array().expect("warnings array expected");
    assert!(
        warnings.iter().any(|w| w.as_str().is_some_and(|s| s.contains("harness.decision.route") && s.contains("fast"))),
        "expected decision route deletion warning: {reply}"
    );

    let (m_st, models_reply) = admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!(m_st, 200, "{models_reply}");
    assert_eq!(models_reply["decisionRoute"], json!("fast"));
    assert_eq!(models_reply["decisionRouteInChain"], json!(false));
    assert!(
        models_reply["decisionRouteWarning"]
            .as_str()
            .is_some_and(|s| s.contains("fast")),
        "expected out-of-chain decisionRouteWarning: {models_reply}"
    );

    // Resetting harness.routes also warns if decisionRoute was in the chain
    let (st, _) = set_setting(
        &context,
        ROUTES_KEY,
        json!([{"id": "fast", "model": "openai/gpt-4o-mini"}]),
    );
    assert_eq!(st, 200);
    let (_, st, reset_reply) = confirmed_route_reset(&context);
    assert_eq!(st, 200, "{reset_reply}");
    assert!(
        reset_reply["warnings"]
            .as_array()
            .is_some_and(|w| w.iter().any(|v| v.as_str().is_some_and(|s| s.contains("harness.decision.route")))),
        "expected warning on harness.routes reset: {reset_reply}"
    );
}
