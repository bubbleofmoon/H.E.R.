//! The reply path reads the recent end. The extractor must start at the
//! opposite end, even when most of the conversation was omitted on arrival.
use rusqlite::{params, Connection};

const TAIL_FACTS: usize = 128;
const TAIL_BYTES: usize = 4 * 1024 * 1024;
const PAGE_FACTS: usize = 512;
const PAGE_BYTES: usize = 8 * 1024 * 1024;

type Fact = (i64, String, String, String);

pub(super) enum Window {
    Admission,
    Extraction { after: i64 },
}

impl Window {
    pub(super) fn facts(
        self,
        db: &Connection,
        session: &str,
        through: i64,
    ) -> rusqlite::Result<(Vec<Fact>, bool)> {
        let recent = matches!(self, Self::Admission);
        let (order, limit, mut remaining, start) = match self {
            Self::Admission => ("DESC", TAIL_FACTS, TAIL_BYTES, through),
            Self::Extraction { after } => ("ASC", PAGE_FACTS, PAGE_BYTES, after.max(through)),
        };
        // Inspect size and turn id before bringing a payload across the SQLite
        // boundary. One extra id decides whether the edge round is incomplete.
        let mut query = db.prepare(&format!(
            "SELECT e.seq,e.turn_id,e.kind,length(CAST(e.payload AS BLOB))
             FROM events e JOIN turns t ON e.turn_id=t.id
             WHERE e.session_id=?1 AND e.seq>?2 AND t.state='completed'
               AND e.kind IN ('user','user_reassembled','assistant','tool_result')
             ORDER BY e.seq {order} LIMIT ?3"
        ))?;
        let mut rows = query.query(params![session, start, (limit + 1) as i64])?;
        let mut read = db.prepare_cached("SELECT payload FROM events WHERE seq=?1")?;
        let mut facts: Vec<Fact> = Vec::new();
        let mut gap = false;
        while let Some(row) = rows.next()? {
            let turn: String = row.get(1)?;
            let size = row.get::<_, i64>(3)? as usize;
            if facts.len() == limit || size > remaining {
                while facts.last().is_some_and(|fact| fact.1 == turn) {
                    facts.pop();
                }
                gap = true;
                break;
            }
            let seq = row.get(0)?;
            let payload = read.query_row([seq], |r| r.get(0))?;
            remaining -= size;
            facts.push((seq, turn, row.get(2)?, payload));
        }
        if recent {
            facts.reverse();
        }
        Ok((facts, gap))
    }
}
