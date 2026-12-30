//! One live-bridge worker. It owns no turn, timer, wake or delivery receipt.
//! Each pass considers a small page in order and pays for at most one job.
use super::{extraction, held, prepare_checkpoint};
use crate::harness::{rotation, store};
use crate::runtime::RuntimeContext;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Default)]
struct Scan {
    cursor: store::preparation::Cursor,
    policy: String,
    // Recently checked completed turn ids and their next possible idle check.
    checked: VecDeque<(String, i64)>,
}

impl Scan {
    fn step(&mut self, context: &RuntimeContext, stop: &AtomicBool) -> Result<(), String> {
        if held(context, stop) || crate::restore::recovery_pending(context) {
            return Ok(());
        }
        let cfg = context.load_config()?;
        if !extraction::preparation_enabled(&cfg)
            || store::preparation::foreground(context)?
            || crate::harness::one_shot::digest_walk_of(&cfg).is_none()
        {
            return Ok(());
        }
        let mode = crate::social_state::mode_stamp_now(context).map_err(|_| "mode unavailable")?;
        let mark = crate::settings::store_mark(context).ok_or("settings unavailable")?;
        let policy = store::extraction::digest(
            serde_json::json!([cfg, mode.mode, mode.revision(), mark]).to_string(),
        );
        if policy != self.policy {
            self.checked.clear();
            self.policy = policy;
        }
        let now = crate::parity_clock::now_ms();
        self.checked.retain(|(_, next)| *next > now);
        for activity in self.cursor.page(context)? {
            if held(context, stop) || store::preparation::foreground(context)? {
                break;
            }
            let key = &activity.key;
            if self.checked.iter().any(|(id, _)| id == &activity.turn)
                || !crate::social_state::participation_admitted(&cfg, mode.mode, key)
                || !crate::social_state::token(context, key)
                    .map_err(|_| "session unavailable")?
                    .is_some_and(|token| {
                        crate::social_state::generation(&token) == activity.generation
                    })
            {
                continue;
            }
            let due = store::last_call(context, key, &activity.generation)?
                .and_then(|last| rotation::due_at(&cfg, &last, activity.ended?))
                .filter(|due| *due > now);
            let next = now.saturating_add(300_000);
            if self.checked.len() == 128 {
                self.checked.pop_front();
            }
            self.checked
                .push_back((activity.turn.clone(), due.map_or(next, |at| at.min(next))));
            if prepare_checkpoint(context, key, stop) == Ok(false) {
                continue;
            }
            // Stop on a submission or failure. The extraction owner records
            // any redacted failure. The next pass starts at the following key.
            self.cursor.resume_after(&activity);
            break;
        }
        Ok(())
    }
}

pub(crate) struct Worker {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Worker {
    pub(crate) fn start(context: RuntimeContext) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let signal = stop.clone();
        let thread = std::thread::Builder::new()
            .name("checkpoint-preparation".into())
            .spawn(move || {
                let mut scan = Scan::default();
                let mut warned = false;
                while !signal.load(Ordering::Acquire) {
                    if scan.step(&context, &signal).is_err() {
                        if !warned {
                            crate::safe_eprintln!("[extraction] checkpoint scheduling unavailable");
                            warned = true;
                        }
                    } else {
                        warned = false;
                    }
                    // An unpark during a request can wake the channel receiver.
                    // Check the stop flag again before sleeping.
                    if !signal.load(Ordering::Acquire) {
                        std::thread::park_timeout(Duration::from_secs(4));
                    }
                }
            });
        if thread.is_err() {
            crate::safe_eprintln!("[extraction] could not start checkpoint worker");
        }
        Self {
            stop,
            thread: thread.ok(),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            if thread.join().is_err() {
                crate::safe_eprintln!("[extraction] checkpoint worker terminated unexpectedly");
            }
        }
    }
}
