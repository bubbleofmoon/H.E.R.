//! Minimal per-attempt receipt projection for retained usage evidence.

use super::{switch_reader, STORAGE_ERROR};
use crate::runtime::RuntimeContext;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

#[derive(Default)]
pub(crate) struct RequestEvidenceLink {
    pub(crate) attempt_id: String,
    pub(crate) session_id: String,
    pub(crate) hosted: bool,
    pub(crate) possible_charge: bool,
    pub(crate) observed: HashSet<String>,
    pub(crate) unknown_observation: bool,
    start: i64,
    granted: bool,
    settled: bool,
}

/// Read only the preparation lifecycle for retained attempts. The same request
/// may serve Digest, but it has just one Checkpoint outcome and one price.
pub(crate) fn unadopted_preparations(
    context: &RuntimeContext,
    attempt_ids: &[&str],
) -> Result<HashSet<String>, String> {
    let conn = switch_reader(context)?.ok_or(STORAGE_ERROR)?;
    let unavailable = |_| STORAGE_ERROR.to_owned();
    conn.busy_timeout(Duration::from_millis(125))
        .map_err(unavailable)?;
    let mut stmt = conn
        .prepare(
            "SELECT p.id,p.outcome,p.submitted_ms,p.candidate_expires_ms,
                    coalesce(h.lease=p.id AND h.until_ms>?2,0),
                    CASE WHEN p.outcome='ready' AND json_valid(h.candidate)
                         THEN json_extract(h.candidate,'$.checkpoint.extractionId')=p.id END,
                    h.owner_pid,h.owner_start
             FROM checkpoint_attempts p
             LEFT JOIN history_extraction h ON h.conversation=p.conversation
             WHERE p.id IN (SELECT value FROM json_each(?1))",
        )
        .map_err(unavailable)?;
    let selected = serde_json::to_string(attempt_ids).map_err(|_| STORAGE_ERROR.to_owned())?;
    let now = crate::parity_clock::now_ms();
    let mut rows = stmt
        .query(rusqlite::params![selected, now])
        .map_err(unavailable)?;
    let mut unused = HashSet::new();
    let mut remaining: HashSet<_> = attempt_ids.iter().copied().collect();
    let mut owners = HashMap::new();
    while let Some(row) = rows.next().map_err(unavailable)? {
        let id: String = row.get(0).map_err(unavailable)?;
        remaining.remove(id.as_str());
        // Legacy reservations cannot prove a dispatch or a candidate lifetime.
        row.get::<_, i64>(2).map_err(unavailable)?;
        let outcome: String = row.get(1).map_err(unavailable)?;
        let pending_or_used = match outcome.as_str() {
            "adopted" => true,
            "ready" => {
                row.get::<_, i64>(3).map_err(unavailable)? > now
                    && row.get::<_, Option<bool>>(5).map_err(unavailable)? == Some(true)
            }
            "received" | "unknown" => {
                if !row.get::<_, bool>(4).map_err(unavailable)? {
                    false
                } else {
                    let pid: u32 = row.get(6).map_err(unavailable)?;
                    let start: i64 = row.get(7).map_err(unavailable)?;
                    let process = owners
                        .entry(pid)
                        .or_insert_with(|| crate::process_identity::identity_of(pid));
                    process
                        .as_ref()
                        .map_err(|_| STORAGE_ERROR.to_owned())?
                        .as_ref()
                        .is_some_and(|live| live.start == start as u64)
                }
            }
            "failed" | "cancelled" => false,
            _ => return Err(STORAGE_ERROR.to_owned()),
        };
        if !pending_or_used {
            unused.insert(id);
        }
    }
    if !remaining.is_empty() {
        return Err(STORAGE_ERROR.into());
    }
    Ok(unused)
}

fn action_id(id: &str) -> bool {
    id.strip_prefix("search_").is_some_and(|raw| {
        raw.len() == 43
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    })
}

/// Treat only stored events of retained attempts as evidence. The projection
/// never reads conversation content, search queries, source URLs or raw outputs.
pub(crate) fn request_evidence_links(
    context: &RuntimeContext,
    attempt_ids: &[&str],
) -> Result<Vec<RequestEvidenceLink>, String> {
    if attempt_ids.is_empty() {
        return Ok(Vec::new());
    }
    let Some(conn) = switch_reader(context)? else {
        return Ok(Vec::new());
    };
    let unavailable = |_| STORAGE_ERROR.to_owned();
    conn.busy_timeout(Duration::from_millis(125))
        .map_err(unavailable)?;
    let mut stmt = conn
        .prepare(
            "SELECT e.attempt_id, e.session_id, e.seq, e.kind,
            CASE WHEN e.kind='search_observed' AND json_valid(e.payload)
              THEN CASE WHEN json_type(e.payload,'$.id')='text'
                THEN json_extract(e.payload,'$.id') END END,
            CASE WHEN e.kind='search' AND json_valid(e.payload)
              THEN (SELECT json_group_array(
                    CASE WHEN a.type='object'
                      THEN CASE WHEN json_type(a.value,'$.id')='text'
                        THEN json_extract(a.value,'$.id') END END
                  ) FROM json_each(e.payload,'$.actions') a
                  WHERE CASE WHEN a.type='object'
                    THEN json_extract(a.value,'$.status') IN ('completed','no_sources')
                    ELSE 0 END)
              END
         FROM events e
         WHERE e.session_id IN (
                SELECT turns.session_id FROM json_each(?1) wanted
                JOIN model_attempts attempt ON attempt.id=wanted.value
                JOIN turns ON turns.id=attempt.turn_id
           )
           AND e.attempt_id IN (SELECT value FROM json_each(?1))
           AND NOT EXISTS (SELECT 1 FROM events x WHERE x.turn_id=e.turn_id
                AND x.attempt_id=e.attempt_id AND x.kind='model_not_submitted')
           AND e.kind IN ('model_attempt_started','search_granted','search_observed',
                          'search','search_possible_charge','search_uncertain')
         ORDER BY e.seq",
        )
        .map_err(unavailable)?;
    let selected = serde_json::to_string(attempt_ids).map_err(|_| STORAGE_ERROR.to_owned())?;
    let mut rows = stmt.query([selected]).map_err(unavailable)?;
    let mut links = HashMap::new();
    while let Some(row) = rows.next().map_err(unavailable)? {
        let id: String = row.get(0).map_err(unavailable)?;
        let session: String = row.get(1).map_err(unavailable)?;
        let seq: i64 = row.get(2).map_err(unavailable)?;
        let kind: String = row.get(3).map_err(unavailable)?;
        let link = links
            .entry(id.clone())
            .or_insert_with(|| RequestEvidenceLink {
                attempt_id: id,
                session_id: session,
                ..Default::default()
            });
        match kind.as_str() {
            "model_attempt_started" => link.start = seq,
            "search_granted" => {
                link.hosted = true;
                link.granted = true;
            }
            "search_observed" => {
                link.hosted = true;
                match row.get::<_, Option<String>>(4).map_err(unavailable)? {
                    Some(id) if action_id(&id) => {
                        link.observed.insert(id);
                    }
                    _ => link.unknown_observation = true,
                }
            }
            "search" => {
                link.settled = true;
                if let Some(raw) = row.get::<_, Option<String>>(5).map_err(unavailable)? {
                    let ids = serde_json::from_str::<Vec<Option<String>>>(&raw)
                        .map_err(|_| STORAGE_ERROR.to_owned())?;
                    for id in ids {
                        match id {
                            Some(id) if action_id(&id) => {
                                link.hosted = true;
                                link.observed.insert(id);
                            }
                            _ => link.unknown_observation = true,
                        }
                    }
                }
            }
            "search_possible_charge" | "search_uncertain" => {
                link.possible_charge = true;
            }
            _ => (),
        }
    }
    let mut links: Vec<_> = links.into_values().filter(|link| link.start > 0).collect();
    for link in &mut links {
        link.possible_charge |= link.granted && !link.settled;
    }
    links.sort_unstable_by_key(|link| link.start);
    Ok(links)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_evidence_includes_expired_unsettled_leases_and_rejects_missing_ids() {
        let tag = crate::turn_ledger::mint_id("her-preparation-evidence-");
        let base = crate::install_root::development_root(std::env::temp_dir().join(&tag));
        let root = tempfile::Builder::new()
            .prefix(&tag)
            .tempdir_in(base.parent().unwrap())
            .unwrap();
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
        }
        std::fs::write(
            root.path().join("config/config.json"),
            r#"{"consoleToken":"fixture-token"}"#,
        )
        .unwrap();
        std::fs::write(root.path().join("data/social-v2.json"), b"{}").unwrap();
        std::fs::write(
            root.path().join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        ).unwrap();
        let context = RuntimeContext::from_root(root.path()).unwrap();
        let db = rusqlite::Connection::open(root.path().join("data/conversations.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE checkpoint_attempts(id TEXT PRIMARY KEY,conversation TEXT,outcome TEXT,
                submitted_ms INTEGER,candidate_expires_ms INTEGER);
             CREATE TABLE history_extraction(conversation TEXT PRIMARY KEY,lease TEXT,until_ms INTEGER,
                candidate TEXT,owner_pid INTEGER,owner_start INTEGER);
             INSERT INTO checkpoint_attempts VALUES('interrupted','a','unknown',1,NULL),
                                                   ('running','b','unknown',1,NULL),
                                                   ('expired','c','unknown',1,NULL);",
        ).unwrap();
        let owner = crate::process_identity::current_identity().unwrap();
        let start = owner.start as i64;
        let future = crate::parity_clock::now_ms() + 60_000;
        for (conversation, id, deadline, started) in [
            ("a", "interrupted", future, start - 1),
            ("b", "running", future, start),
            ("c", "expired", 1, start),
        ] {
            db.execute(
                "INSERT INTO history_extraction VALUES(?1,?2,?3,NULL,?4,?5)",
                rusqlite::params![conversation, id, deadline, owner.pid, started],
            )
            .unwrap();
        }
        assert_eq!(
            unadopted_preparations(&context, &["interrupted", "running", "expired"]),
            Ok(HashSet::from([
                "interrupted".to_string(),
                "expired".to_string()
            ]))
        );
        assert!(
            unadopted_preparations(&context, &["interrupted", "missing"]).is_err(),
            "unavailable lifecycle coverage must not look like a complete lower count"
        );
    }
}
