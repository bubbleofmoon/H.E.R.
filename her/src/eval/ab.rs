//! Local blind A/B comparison store (`data/eval/ab-sessions.json`) with leaf lock
//! `data/locks/eval-ab.lock`. Zero cloud egress.
//!
//! Leaf lock order:
//! `locks/social-v2.lock` -> `locks/personas.lock` -> `locks/persona-suggestions.lock` -> `locks/evolution-ledger.lock` -> `locks/eval-ab.lock`
//!
//! NEVER acquire any other store lock while holding `locks/eval-ab.lock`, and NEVER hold
//! `locks/eval-ab.lock` across `.await` or I/O to another store.

use super::validate_eval_root;
use crate::guarded_file::{file_link_count, is_link, open_gate, stage, Gate, GateError};
use crate::runtime::{resolve_contained_path, PathIntent};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

const STORE_REL: &str = "eval/ab-sessions.json";
const LOCK_REL: &str = "locks/eval-ab.lock";
const LOCK_WAIT: Duration = Duration::from_secs(5);
const MAX_SESSIONS: usize = 500;

const USAGE: &str = "\
usage: her-cli eval ab list --runtime-root <root> [--json]
       her-cli eval ab create --runtime-root <root> --prompt <text> --a <text> --b <text> [--a-label <label>] [--b-label <label>] [--title <title>] [--seed <u64>] [--json]
       her-cli eval ab vote --runtime-root <root> --session <id> --vote <left|right|tie> [--json]
       her-cli eval ab reveal --runtime-root <root> --session <id> [--json]";

static GATE: Mutex<()> = Mutex::new(());

pub(crate) type Failure = (u16, String);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AbVote {
    Left,
    Right,
    Tie,
}

impl AbVote {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "tie" => Some(Self::Tie),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Tie => "tie",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewAbSession {
    pub title: String,
    pub prompt: String,
    pub candidate_a_label: String,
    pub candidate_a_output: String,
    pub candidate_b_label: String,
    pub candidate_b_output: String,
    pub seed: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbStats {
    pub total_sessions: usize,
    pub voted_sessions: usize,
    pub revealed_sessions: usize,
    pub wins_a: usize,
    pub wins_b: usize,
    pub ties: usize,
    pub unvoted_revealed: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AbSessionStored {
    id: String,
    created_at_ms: i64,
    title: String,
    prompt: String,
    candidate_a_label: String,
    candidate_a_output: String,
    candidate_b_label: String,
    candidate_b_output: String,
    seed: u64,
    left_is_a: bool,
    vote: Option<AbVote>,
    voted_at_ms: Option<i64>,
    revealed: bool,
    revealed_at_ms: Option<i64>,
}

impl AbSessionStored {
    fn winner_if_revealed(&self) -> Option<&'static str> {
        if !self.revealed {
            return None;
        }
        Some(match self.vote {
            Some(AbVote::Left) => {
                if self.left_is_a {
                    "A"
                } else {
                    "B"
                }
            }
            Some(AbVote::Right) => {
                if self.left_is_a {
                    "B"
                } else {
                    "A"
                }
            }
            Some(AbVote::Tie) => "tie",
            None => "unvoted",
        })
    }

    fn public_view(&self) -> Value {
        let (left_text, right_text) = if self.left_is_a {
            (&self.candidate_a_output, &self.candidate_b_output)
        } else {
            (&self.candidate_b_output, &self.candidate_a_output)
        };
        let mut obj = serde_json::Map::new();
        obj.insert("id".into(), json!(self.id));
        obj.insert("createdAtMs".into(), json!(self.created_at_ms));
        obj.insert("title".into(), json!(self.title));
        obj.insert("prompt".into(), json!(self.prompt));
        obj.insert("leftText".into(), json!(left_text));
        obj.insert("rightText".into(), json!(right_text));
        obj.insert("vote".into(), json!(self.vote.map(AbVote::as_str)));
        obj.insert("revealed".into(), json!(self.revealed));
        if self.revealed {
            obj.insert("leftIsA".into(), json!(self.left_is_a));
            obj.insert(
                "leftCandidate".into(),
                json!(if self.left_is_a { "A" } else { "B" }),
            );
            obj.insert(
                "rightCandidate".into(),
                json!(if self.left_is_a { "B" } else { "A" }),
            );
            obj.insert("candidateALabel".into(), json!(self.candidate_a_label));
            obj.insert("candidateBLabel".into(), json!(self.candidate_b_label));
            obj.insert(
                "winner".into(),
                json!(self.winner_if_revealed().unwrap_or("unvoted")),
            );
            obj.insert("revealedAtMs".into(), json!(self.revealed_at_ms));
        }
        Value::Object(obj)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AbDoc {
    format: u64,
    #[serde(rename = "nextId")]
    next_id: u64,
    sessions: Vec<AbSessionStored>,
}

impl Default for AbDoc {
    fn default() -> Self {
        Self {
            format: 1,
            next_id: 1,
            sessions: Vec::new(),
        }
    }
}

fn fail(status: u16, msg: impl Into<String>) -> Failure {
    (status, msg.into())
}

fn now_ms() -> i64 {
    crate::parity_clock::now_ms() as i64
}

fn compute_left_is_a(seed: u64, id: &str, a_out: &str, b_out: &str) -> bool {
    let mut h = Sha256::new();
    h.update(seed.to_le_bytes());
    h.update(id.as_bytes());
    h.update(a_out.as_bytes());
    h.update(b_out.as_bytes());
    let digest = h.finalize();
    (digest[0] & 1) == 0
}

fn compute_stats(sessions: &[AbSessionStored]) -> AbStats {
    let mut voted_sessions = 0usize;
    let mut revealed_sessions = 0usize;
    let mut wins_a = 0usize;
    let mut wins_b = 0usize;
    let mut ties = 0usize;
    let mut unvoted_revealed = 0usize;
    for s in sessions {
        if s.vote.is_some() {
            voted_sessions += 1;
        }
        if let Some(winner) = s.winner_if_revealed() {
            revealed_sessions += 1;
            match winner {
                "A" => wins_a += 1,
                "B" => wins_b += 1,
                "tie" => ties += 1,
                _ => unvoted_revealed += 1,
            }
        }
    }
    AbStats {
        total_sessions: sessions.len(),
        voted_sessions,
        revealed_sessions,
        wins_a,
        wins_b,
        ties,
        unvoted_revealed,
    }
}

fn try_open_eval_lock(root: &Path) -> crate::evolution_ledger::LeafLockOutcome {
    use crate::evolution_ledger::LeafLockOutcome;
    let Ok(target) = resolve_contained_path(root, "data", LOCK_REL, PathIntent::WriteFile) else {
        return LeafLockOutcome::Unavailable(503, "eval ab lock path is unavailable".to_string());
    };
    if resolve_contained_path(root, "data", LOCK_REL, PathIntent::WriteFile).ok().as_ref()
        != Some(&target)
    {
        return LeafLockOutcome::Unavailable(503, "eval ab lock path is unavailable".to_string());
    }
    let file = match open_gate(&target, Gate::Create) {
        Ok(file) => file,
        Err(GateError::Open(_)) => {
            return LeafLockOutcome::Unavailable(503, "eval ab lock could not be opened".to_string())
        }
        Err(_) => {
            return LeafLockOutcome::Unavailable(503, "eval ab lock path is unavailable".to_string())
        }
    };
    match file.try_lock() {
        Ok(()) => {
            let Ok(meta) = file.metadata() else {
                return LeafLockOutcome::Unavailable(
                    503,
                    "eval ab lock metadata unavailable".to_string(),
                );
            };
            if !meta.is_file() || is_link(&meta) || file_link_count(&file).ok() != Some(1) {
                return LeafLockOutcome::Unavailable(503, "eval ab lock path is invalid".to_string());
            }
            LeafLockOutcome::Acquired(file)
        }
        Err(std::fs::TryLockError::WouldBlock) => LeafLockOutcome::Busy,
        Err(_) => LeafLockOutcome::Unavailable(503, "eval ab lock failed".to_string()),
    }
}

fn read_doc(root: &Path) -> Result<AbDoc, Failure> {
    let path = resolve_contained_path(root, "data", STORE_REL, PathIntent::ReadOptionalFile)
        .map_err(|_| fail(503, "eval ab store path is unavailable"))?;
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && !is_link(&meta) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(AbDoc::default()),
        _ => return Err(fail(503, "eval ab store path is unavailable")),
    }
    let text = fs::read_to_string(&path).map_err(|_| fail(503, "eval ab store is unreadable"))?;
    let doc: AbDoc = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(&text))
        .map_err(|_| fail(503, "eval ab store is damaged"))?;
    if doc.format != 1 || doc.next_id == 0 {
        return Err(fail(503, "eval ab store is damaged"));
    }
    Ok(doc)
}

fn write_doc_bytes(root: &Path, bytes: &[u8]) -> Result<(), Failure> {
    let target = resolve_contained_path(root, "data", STORE_REL, PathIntent::WriteFile)
        .map_err(|_| fail(500, "eval ab store path is unavailable"))?;
    let staged = stage(&target, &mut &bytes[..], None)
        .map_err(|_| fail(500, "eval ab store staging failed"))?;
    staged
        .commit(&mut || {
            resolve_contained_path(root, "data", STORE_REL, PathIntent::WriteFile)
                .map(|checked| {
                    if checked == target {
                        Ok(())
                    } else {
                        Err("eval ab store path changed".to_string())
                    }
                })
                .unwrap_or_else(Err)
        })
        .map_err(|_| fail(500, "eval ab store commit failed"))?;
    Ok(())
}

fn mutate<T>(
    root: &Path,
    change: impl FnOnce(&mut AbDoc) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let canonical = validate_eval_root(root).map_err(|e| fail(400, e))?;
    crate::evolution_ledger::mutate_locked_json_with(
        &GATE,
        LOCK_WAIT,
        "eval ab store",
        || try_open_eval_lock(&canonical),
        || read_doc(&canonical),
        |bytes| write_doc_bytes(&canonical, bytes),
        |doc| {
            let out = change(doc)?;
            if doc.sessions.len() > MAX_SESSIONS {
                let excess = doc.sessions.len() - MAX_SESSIONS;
                doc.sessions.drain(0..excess);
            }
            Ok(out)
        },
    )
}

pub(crate) fn list_sessions(root: &Path, session_id: Option<&str>) -> Result<Value, Failure> {
    let canonical = validate_eval_root(root).map_err(|e| fail(400, e))?;
    let _process = GATE.lock().unwrap_or_else(|p| p.into_inner());
    let doc = read_doc(&canonical)?;
    let stats = compute_stats(&doc.sessions);
    let filter_id = session_id.map(str::trim).filter(|s| !s.is_empty());
    let sessions: Vec<Value> = doc
        .sessions
        .iter()
        .filter(|s| filter_id.is_none_or(|wanted| s.id == wanted))
        .map(AbSessionStored::public_view)
        .collect();
    if filter_id.is_some() && sessions.is_empty() {
        return Err(fail(404, "eval ab session not found"));
    }
    Ok(json!({
        "ok": true,
        "sessions": sessions,
        "stats": stats,
    }))
}

pub(crate) fn create_session(root: &Path, input: NewAbSession) -> Result<Value, Failure> {
    if input.prompt.trim().is_empty() {
        return Err(fail(400, "prompt is required"));
    }
    if input.candidate_a_output.trim().is_empty() || input.candidate_b_output.trim().is_empty() {
        return Err(fail(
            400,
            "candidateAOutput and candidateBOutput are required",
        ));
    }
    let session_view = mutate(root, |doc| {
        let id = format!("ab{}", doc.next_id);
        doc.next_id = doc.next_id.saturating_add(1);
        let left_is_a = compute_left_is_a(
            input.seed,
            &id,
            &input.candidate_a_output,
            &input.candidate_b_output,
        );
        let session = AbSessionStored {
            id,
            created_at_ms: now_ms(),
            title: if input.title.trim().is_empty() {
                "blind-ab".to_string()
            } else {
                input.title.trim().to_string()
            },
            prompt: input.prompt,
            candidate_a_label: if input.candidate_a_label.trim().is_empty() {
                "A".to_string()
            } else {
                input.candidate_a_label.trim().to_string()
            },
            candidate_a_output: input.candidate_a_output,
            candidate_b_label: if input.candidate_b_label.trim().is_empty() {
                "B".to_string()
            } else {
                input.candidate_b_label.trim().to_string()
            },
            candidate_b_output: input.candidate_b_output,
            seed: input.seed,
            left_is_a,
            vote: None,
            voted_at_ms: None,
            revealed: false,
            revealed_at_ms: None,
        };
        let view = session.public_view();
        doc.sessions.push(session);
        Ok(view)
    })?;
    Ok(json!({
        "ok": true,
        "session": session_view,
    }))
}

pub(crate) fn vote_session(root: &Path, session_id: &str, vote: AbVote) -> Result<Value, Failure> {
    let target_id = session_id.trim();
    if target_id.is_empty() {
        return Err(fail(400, "sessionId is required"));
    }
    let session_view = mutate(root, |doc| {
        let Some(session) = doc.sessions.iter_mut().find(|s| s.id == target_id) else {
            return Err(fail(404, "eval ab session not found"));
        };
        if session.revealed {
            return Err(fail(409, "cannot vote after session is revealed"));
        }
        session.vote = Some(vote);
        session.voted_at_ms = Some(now_ms());
        Ok(session.public_view())
    })?;
    Ok(json!({
        "ok": true,
        "session": session_view,
    }))
}

pub(crate) fn reveal_session(root: &Path, session_id: &str) -> Result<Value, Failure> {
    let target_id = session_id.trim();
    if target_id.is_empty() {
        return Err(fail(400, "sessionId is required"));
    }
    let (session_view, stats) = mutate(root, |doc| {
        let Some(session) = doc.sessions.iter_mut().find(|s| s.id == target_id) else {
            return Err(fail(404, "eval ab session not found"));
        };
        session.revealed = true;
        session.revealed_at_ms.get_or_insert_with(now_ms);
        let view = session.public_view();
        let stats = compute_stats(&doc.sessions);
        Ok((view, stats))
    })?;
    Ok(json!({
        "ok": true,
        "session": session_view,
        "stats": stats,
    }))
}

fn take_arg(args: &[String], index: &mut usize) -> Option<String> {
    *index += 1;
    args.get(*index)
        .filter(|s| !s.starts_with("--"))
        .cloned()
}

fn print_result(res: Result<Value, Failure>, json_output: bool) -> i32 {
    match res {
        Ok(val) => {
            if json_output {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val)
                        .unwrap_or_else(|_| json!({"ok":true}).to_string())
                );
            } else {
                println!("{}", val);
            }
            0
        }
        Err((status, msg)) => {
            eprintln!("[eval ab] ({status}) {msg}");
            if status >= 500 {
                1
            } else {
                2
            }
        }
    }
}

pub fn run_cli(args: &[String]) -> i32 {
    let Some(action) = args.first().map(String::as_str) else {
        eprintln!("{USAGE}");
        return 2;
    };
    let rest = &args[1..];
    let mut root: Option<PathBuf> = None;
    let mut json_output = false;
    let mut prompt = String::new();
    let mut a_out = String::new();
    let mut b_out = String::new();
    let mut a_label = "A".to_string();
    let mut b_label = "B".to_string();
    let mut title = "blind-ab".to_string();
    let mut seed = 1u64;
    let mut session_id = String::new();
    let mut vote_raw = String::new();

    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--json" => json_output = true,
            "--runtime-root" => {
                let Some(v) = take_arg(rest, &mut i) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                root = Some(PathBuf::from(v));
            }
            "--prompt" => {
                let Some(v) = take_arg(rest, &mut i) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                prompt = v;
            }
            "--a" => {
                let Some(v) = take_arg(rest, &mut i) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                a_out = v;
            }
            "--b" => {
                let Some(v) = take_arg(rest, &mut i) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                b_out = v;
            }
            "--a-label" => {
                let Some(v) = take_arg(rest, &mut i) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                a_label = v;
            }
            "--b-label" => {
                let Some(v) = take_arg(rest, &mut i) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                b_label = v;
            }
            "--title" => {
                let Some(v) = take_arg(rest, &mut i) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                title = v;
            }
            "--seed" => {
                let Some(v) = take_arg(rest, &mut i).and_then(|s| s.parse::<u64>().ok()) else {
                    eprintln!("invalid --seed");
                    return 2;
                };
                seed = v;
            }
            "--session" => {
                let Some(v) = take_arg(rest, &mut i) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                session_id = v;
            }
            "--vote" => {
                let Some(v) = take_arg(rest, &mut i) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                vote_raw = v;
            }
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        }
        i += 1;
    }

    let Some(root_path) = root else {
        eprintln!("{USAGE}");
        return 2;
    };

    match action {
        "list" => print_result(list_sessions(&root_path, None), json_output),
        "create" => print_result(
            create_session(
                &root_path,
                NewAbSession {
                    title,
                    prompt,
                    candidate_a_label: a_label,
                    candidate_a_output: a_out,
                    candidate_b_label: b_label,
                    candidate_b_output: b_out,
                    seed,
                },
            ),
            json_output,
        ),
        "vote" => {
            let Some(vote) = AbVote::parse(&vote_raw) else {
                eprintln!("invalid --vote (expected left|right|tie)");
                return 2;
            };
            print_result(vote_session(&root_path, &session_id, vote), json_output)
        }
        "reveal" => print_result(reveal_session(&root_path, &session_id), json_output),
        _ => {
            eprintln!("{USAGE}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-535-ab-{label}-{}-{}",
            std::process::id(),
            crate::parity_clock::now_ms()
        )));
        fs::create_dir_all(root.join("data")).unwrap();
        root
    }

    #[test]
    fn blind_ab_hides_candidate_mapping_until_reveal_and_computes_stats() {
        let root = temp_root("blinding");
        let created = create_session(
            &root,
            NewAbSession {
                title: "tone-check".into(),
                prompt: "今天天气怎么样".into(),
                candidate_a_label: "baseline-v1".into(),
                candidate_a_output: "今天挺暖和的呀。".into(),
                candidate_b_label: "candidate-v2".into(),
                candidate_b_output: "今天风有点大，记得带外套！".into(),
                seed: 2026,
            },
        )
        .unwrap();

        let session = &created["session"];
        let sid = session["id"].as_str().unwrap().to_string();
        assert_eq!(session["revealed"], false);
        assert!(session.get("leftIsA").is_none(), "must hide leftIsA before reveal");
        assert!(
            session.get("candidateALabel").is_none(),
            "must hide candidateALabel before reveal"
        );
        assert!(
            session.get("candidateBLabel").is_none(),
            "must hide candidateBLabel before reveal"
        );
        assert!(session.get("winner").is_none(), "must hide winner before reveal");

        let left_text = session["leftText"].as_str().unwrap().to_string();
        let right_text = session["rightText"].as_str().unwrap().to_string();
        assert_ne!(left_text, right_text);

        let voted = vote_session(&root, &sid, AbVote::Left).unwrap();
        assert_eq!(voted["session"]["revealed"], false);
        assert_eq!(voted["session"]["vote"], "left");
        assert!(voted["session"].get("leftIsA").is_none());

        let listed = list_sessions(&root, None).unwrap();
        assert_eq!(listed["stats"]["totalSessions"], 1);
        assert_eq!(listed["stats"]["revealedSessions"], 0);
        assert!(listed["sessions"][0].get("leftIsA").is_none());

        let revealed = reveal_session(&root, &sid).unwrap();
        assert_eq!(revealed["session"]["revealed"], true);
        assert_eq!(revealed["session"]["candidateALabel"], "baseline-v1");
        assert_eq!(revealed["session"]["candidateBLabel"], "candidate-v2");
        let expected_winner = if left_text == "今天挺暖和的呀。" {
            "A"
        } else {
            "B"
        };
        assert_eq!(revealed["session"]["winner"], expected_winner);
        if expected_winner == "A" {
            assert_eq!(revealed["stats"]["winsA"], 1);
            assert_eq!(revealed["stats"]["winsB"], 0);
        } else {
            assert_eq!(revealed["stats"]["winsA"], 0);
            assert_eq!(revealed["stats"]["winsB"], 1);
        }

        // Cannot re-vote after reveal.
        let revote = vote_session(&root, &sid, AbVote::Right).unwrap_err();
        assert_eq!(revote.0, 409);

        let _ = fs::remove_dir_all(&root);
    }
}
