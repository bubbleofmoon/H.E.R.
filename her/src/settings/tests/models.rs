// Model and cost settings (#150): each is read through the registry by its real reader.
use super::*;

const MODEL_KEYS: [&str; 6] = [
    "harness.model",
    "harness.maxSteps",
    "harness.maxTokens",
    "memory.digest.model",
    "memory.digest.timeoutSecs",
    "webSearch.model",
];
const ROUTES_KEY: &str = "harness.routes";

fn set_setting(context: &RuntimeContext, key: &str, value: Value) -> (u16, Value) {
    admin_request(context, "POST", "/api/settings/set", Some(&json!({"setting": key, "value": value})))
}

/// A fixture runtime whose relay route can be built: the fixture has the `model` dependency, this adds the credential.
fn model_fixture(label: &str) -> (FixtureRoot, RuntimeContext) {
    let (root, context) = settings_fixture(label);
    std::fs::write(root.0.join("config/harness-api-key"), "fixture-harness-credential-150").unwrap();
    (root, context)
}

/// The model id the next harness turn uses (`ModelRoute::from_runtime` on the loader's configuration), or its error.
fn next_turn_model(context: &RuntimeContext) -> Result<String, String> {
    crate::harness::ModelRoute::from_runtime(context, &context.load_config().unwrap())
        .map(|route| route.model_name().to_string())
}

/// The step and token budgets the next harness turn captures.
fn next_turn_budgets(context: &RuntimeContext) -> (usize, u32) {
    crate::harness::Limits::from_config(&context.load_config().unwrap()).budgets()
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
fn model_and_cost_settings_are_live_on_the_next_use() {
    let (root, context) = model_fixture("settings model live");
    // Nothing in the file or the store: the registry's defaults.
    assert_eq!(next_turn_model(&context), Err("harness model is not configured".to_string()));
    assert_eq!(next_turn_budgets(&context), (8, 512_000));
    assert_eq!(next_digest(&context), (None, 120));
    assert_eq!(next_search_model(&context), "deepseek-v4-flash");
    // The file's values while the store holds none.
    write_config(&root, |config| {
        config["harness"] = json!({"model": "file-model", "maxSteps": 3, "maxTokens": 5000});
        config["memory"] = json!({"digest": {"timeoutSecs": 30}});
        config["webSearch"] = json!({"model": "file-search"});
    });
    let config_path = root.0.join("config/config.json");
    let stored_file = std::fs::read(&config_path).unwrap();
    assert_eq!(next_turn_model(&context), Ok("file-model".to_string()));
    assert_eq!(next_turn_budgets(&context), (3, 5000));
    assert_eq!(next_digest(&context), (Some("file-model".to_string()), 30), "the digest falls back to the conversation model");
    assert_eq!(next_search_model(&context), "file-search");

    let changes = [
        ("harness.model", json!("store-model")),
        ("harness.maxSteps", json!(12)),
        ("harness.maxTokens", json!(64_000)),
        ("memory.digest.model", json!("store-digest")),
        ("memory.digest.timeoutSecs", json!(45)),
        ("webSearch.model", json!("store-search")),
    ];
    // The first write seeds every value the file holds, in registry order, as revision 1; the digest model is not in
    // the file, so its change is its first.
    let seeded = ["harness.model", "harness.maxSteps", "harness.maxTokens", "memory.digest.timeoutSecs", "webSearch.model"];
    for (key, value) in &changes {
        let (status, body) = set_setting(&context, key, value.clone());
        assert_eq!(status, 200, "{key}: {body}");
        let revision = if seeded.contains(key) { 2 } else { 1 };
        assert_eq!(body, json!({"ok": true, "setting": key, "value": value, "revision": revision, "changed": true}), "{key}");
    }
    assert_eq!(next_turn_model(&context), Ok("store-model".to_string()));
    assert_eq!(next_turn_budgets(&context), (12, 64_000));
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
    assert_eq!(setting_view(&context, "harness.maxSteps")["kind"], json!({"type": "integer", "min": 1, "max": 64}));
    assert_eq!(setting_view(&context, "harness.maxTokens")["default"], 512_000);
    let request = json!({"setting": "harness.maxTokens", "value": 10_000_000});
    let (status, body) = agent_request(&context, "POST", "/api/settings/set", Some(&request), "fixture-agent-token");
    assert_eq!(status, 403, "{body}");
    assert_eq!(next_turn_budgets(&context), (12, 64_000), "an agent never changes its own budget");
}

#[test]
fn model_and_cost_settings_refuse_invalid_values_and_keep_the_old_value() {
    let (root, context) = model_fixture("settings model refused");
    let accepted = [
        ("harness.model", json!("x".repeat(200)), json!("x".repeat(200))),
        ("harness.model", json!("  padded-model  "), json!("padded-model")),
        ("harness.model", json!("模型".repeat(100)), json!("模型".repeat(100))),
        ("harness.maxSteps", json!(1), json!(1)),
        ("harness.maxSteps", json!(64), json!(64)),
        ("harness.maxTokens", json!(1), json!(1)),
        ("harness.maxTokens", json!(10_000_000), json!(10_000_000)),
        ("memory.digest.timeoutSecs", json!(1), json!(1)),
        ("memory.digest.timeoutSecs", json!(600), json!(600)),
    ];
    for (key, value, stored) in &accepted {
        let (status, body) = set_setting(&context, key, value.clone());
        assert_eq!(status, 200, "{key} {value}: {body}");
        assert_eq!(&body["value"], stored, "{key} {value}: stored trimmed");
    }
    let model = "harness.model must be a model id of 1 to 200 characters without control characters";
    let tokens = format!("harness.maxTokens must be an integer from 1 to {}", 10_000_000);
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
        ("harness.maxSteps", json!(0), "harness.maxSteps must be an integer from 1 to 64"),
        ("harness.maxSteps", json!(65), "harness.maxSteps must be an integer from 1 to 64"),
        ("harness.maxSteps", json!(8.5), "harness.maxSteps must be an integer from 1 to 64"),
        ("harness.maxSteps", json!("8"), "harness.maxSteps must be an integer from 1 to 64"),
        ("harness.maxTokens", json!(0), tokens.as_str()),
        ("harness.maxTokens", json!(10_000_001), tokens.as_str()),
        ("memory.digest.timeoutSecs", json!(0), "memory.digest.timeoutSecs must be an integer from 1 to 600"),
        ("memory.digest.timeoutSecs", json!(601), "memory.digest.timeoutSecs must be an integer from 1 to 600"),
    ];
    for (key, value, error) in &refused {
        let (status, body) = set_setting(&context, key, value.clone());
        assert_eq!(status, 400, "{key} {value}: {body}");
        assert_eq!(body["error"], *error, "{key} {value}");
    }
    assert_eq!(next_turn_model(&context), Ok("模型".repeat(100)), "every refusal keeps the old value");
    assert_eq!(next_turn_budgets(&context), (64, 10_000_000));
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
    for (file_value, clamped) in [(0, 1), (100, 64)] {
        let (root, context) = settings_fixture(&format!("clamped undo {file_value}"));
        write_config(&root, |config| config["harness"] = json!({"maxSteps": file_value}));
        assert_eq!(next_turn_budgets(&context).0, clamped);

        let key = "harness.maxSteps";
        let (status, body) = set_setting(&context, key, json!(12));
        assert_eq!(status, 200, "{body}");
        assert_eq!(next_turn_budgets(&context).0, 12);
        let (entries, _) = history_page(&context, "?setting=harness.maxSteps");
        let (status, body) = admin_request(
            &context,
            "POST",
            "/api/settings/undo",
            Some(&json!({"entry": entries[0]["entry"]})),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            next_turn_budgets(&context).0,
            clamped,
            "undo must restore the clamped file value for {file_value}"
        );
        assert_eq!(stored_config(&root)["harness"]["maxSteps"], json!(file_value));
    }
}

#[test]
fn model_and_cost_readers_take_defaults_and_bounds_from_the_registry() {
    let registered = |key: &str| crate::settings::find(key).unwrap_or_else(|| panic!("{key} is registered"));
    let steps = registered("harness.maxSteps");
    let tokens = registered("harness.maxTokens");
    let timeout = registered("memory.digest.timeoutSecs");
    let harness_model = registered("harness.model");
    registered("memory.digest.model");
    registered("webSearch.model");
    // A `config.json` integer outside the bounds is clamped and any other value reads as the default: each reader's
    // rule before the registry owned it.
    for (value, expected) in [
        (json!(0), 1),
        (json!(1), 1),
        (json!(8), 8),
        (json!(64), 64),
        (json!(65), 64),
        (json!(u64::MAX), 64),
        (json!(-1), 8),
        (json!(5.5), 8),
        (json!("8"), 8),
        (Value::Null, 8),
    ] {
        let cfg = json!({"harness": {"maxSteps": value}});
        assert_eq!(crate::harness::Limits::from_config(&cfg).budgets().0, expected, "maxSteps {value}");
        assert_eq!(steps.integer(&cfg), expected as i64, "maxSteps {value}");
    }
    for (value, expected) in [
        (json!(0), 1),
        (json!(1), 1),
        (json!(512_000), 512_000),
        (json!(10_000_000), 10_000_000),
        (json!(10_000_001), 10_000_000),
        (json!(-5), 512_000),
        (json!("x"), 512_000),
    ] {
        let cfg = json!({"harness": {"maxTokens": value}});
        assert_eq!(crate::harness::Limits::from_config(&cfg).budgets().1, expected, "maxTokens {value}");
        assert_eq!(tokens.integer(&cfg), i64::from(expected), "maxTokens {value}");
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
    assert_eq!(crate::harness::Limits::from_config(&json!({})).budgets(), (8, 512_000));
    assert_eq!(crate::harness::Limits::from_config(&json!({"harness": "x"})).budgets(), (8, 512_000));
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
        ("harness/one_shot.rs", include_str!("../../harness/one_shot.rs")),
        ("aux_search.rs", include_str!("../../aux_search.rs")),
    ];
    let owned = [
        "/harness/model",
        "/harness/routes",
        "/harness/maxSteps",
        "/harness/maxTokens",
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
        {"id": "second", "model": "file-second", "reasoningEffort": "high", "maxOutputTokens": 1, "retry429": false}
    ]);
    let seeded = json!([
        {"id": "first", "model": "file-first", "reasoningEffort": null, "maxOutputTokens": 4096, "retry429": true},
        {"id": "second", "model": "file-second", "reasoningEffort": "high", "maxOutputTokens": 1, "retry429": false}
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

    let (status, reply) = post(&context, "/api/settings/reset", json!({"setting": ROUTES_KEY}));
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
    let (status, reply) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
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
    let (status, reply) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
    assert_eq!((status, &reply["stored"][0]["model"]), (200, &json!("model-[REDACTED]")));
    assert_eq!(stored_config(&root)["harness"]["routes"][0]["model"], format!("model-{credential}"));
}

#[test]
fn stored_model_and_cost_rows_the_registry_refuses_are_not_applied() {
    // Rows written by another release or by hand are checked again when overlaid, and never clamped.
    let (root, context) = model_fixture("settings model old rows");
    let config_path = root.0.join("config/config.json");
    let file_before = std::fs::read(&config_path).unwrap();
    for (key, value) in [("harness.model", json!("store-model")), ("harness.maxSteps", json!(12)), ("memory.digest.timeoutSecs", json!(45))] {
        let (status, body) = set_setting(&context, key, value);
        assert_eq!(status, 200, "{key}: {body}");
    }
    assert_eq!(next_turn_model(&context), Ok("store-model".to_string()));
    // The bootstrap file alone cannot supply the new values.
    std::fs::write(&config_path, &file_before).unwrap();
    let store = StoreProbe::at(&root.0);
    store.set_value("harness.model", &json!("bad\nid").to_string());
    store.set_value("harness.maxSteps", "65");
    store.set_value("memory.digest.timeoutSecs", "not json");
    store.insert_value("harness.maxTokens", "\"4096\"");
    assert_eq!(
        next_turn_model(&context),
        Err("harness model is not configured".to_string()),
        "a stored model id with a control character is not applied"
    );
    assert_eq!(next_turn_budgets(&context), (8, 512_000), "an out-of-range or mistyped stored value is not applied, not clamped");
    assert_eq!(next_digest(&context), (None, 120));
    for key in ["harness.model", "harness.maxSteps", "harness.maxTokens", "memory.digest.timeoutSecs"] {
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
                let (steps, tokens) = next_turn_budgets(&context);
                assert!(steps == 8 && matches!(tokens, 512_000 | 4096), "{steps} {tokens}");
            }
        });
        let writers = [
            scope.spawn(|| apply("harness.model", json!("m-a"))),
            scope.spawn(|| apply("harness.maxTokens", json!(4096))),
            scope.spawn(|| apply("webSearch.model", json!("s-a"))),
        ];
        reader.join().unwrap();
        writers.map(|writer| writer.join().unwrap().unwrap())
    });
    for (index, applied) in applied.iter().enumerate() {
        assert!(applied.changed && applied.revision == 1, "writer {index}");
    }
    assert_eq!(next_turn_model(&context), Ok("m-a".to_string()));
    assert_eq!(next_turn_budgets(&context), (8, 4096));
    assert_eq!(next_search_model(&context), "s-a");
    let mut keys: Vec<String> = audit_rows(&root).iter().map(|row| row["key"].as_str().unwrap().to_string()).collect();
    keys.sort();
    assert_eq!(keys, ["harness.maxTokens", "harness.model", "webSearch.model"]);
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
    assert_eq!(next_turn_budgets(&context), (8, 512_000));
    assert_eq!(next_turn_model(&context), Err("harness model is not configured".to_string()));
    // And extends it: the same schema version, the older row untouched.
    let (status, body) = set_setting(&context, "harness.maxSteps", json!(12));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["revision"], 1);
    assert_eq!(next_turn_budgets(&context), (12, 512_000));
    assert_eq!(next_use_quiet(&context), Some(4500));
    let version = StoreProbe::at(&root.0).user_version();
    assert_eq!(version, 1, "these settings need no new schema");
    // Restoring the older store over it brings back exactly what it held.
    for suffix in ["-wal", "-shm", "-journal"] {
        assert!(!root.0.join(format!("data/settings.db{suffix}")).exists(), "settings.db{suffix} was left");
    }
    std::fs::write(settings_db(&root), &older).unwrap();
    assert_eq!(next_use_quiet(&context), Some(4500));
    assert_eq!(setting_view(&context, "harness.maxSteps")["stored"], Value::Null, "the restored store has no model settings");
    assert_eq!(next_turn_budgets(&context), (8, 512_000), "the absent setting returns to its default");
    let (status, body) = set_setting(&context, "harness.model", json!("after-restore"));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["revision"], 1);
    assert_eq!(next_turn_model(&context), Ok("after-restore".to_string()));
    let rows = audit_rows(&root);
    assert_eq!(rows.len(), 2, "the restored row and the new model: {rows:?}");
    assert_eq!(rows[1]["key"], "harness.model");
    assert_eq!(next_turn_budgets(&context), (8, 512_000));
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
    let (status, reply) = post(&context, "/api/settings/reset", json!({"setting": ROUTES_KEY}));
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
    let (status, reply) = post(
        &ctx_clean,
        "/api/settings/undo",
        json!({"entry": entries_clean[0]["entry"]}),
    );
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
    let (undo_st, undo_reply) = post(
        &disk_ctx,
        "/api/settings/undo",
        json!({"entry": entries_removed[0]["entry"]}),
    );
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
    let (st, reset_reply) = post(&context, "/api/settings/reset", json!({"setting": ROUTES_KEY}));
    assert_eq!(st, 200, "{reset_reply}");
    assert!(
        reset_reply["warnings"]
            .as_array()
            .is_some_and(|w| w.iter().any(|v| v.as_str().is_some_and(|s| s.contains("harness.decision.route")))),
        "expected warning on harness.routes reset: {reset_reply}"
    );
}
