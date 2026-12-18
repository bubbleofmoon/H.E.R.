//! The Digest module: reads stored conversation evidence after its cursor, asks a model through
//! `harness::one_shot` and writes inferences with bridge-set provenance. The nightly job, the
//! backlog check and reserved2 idle rotation all call it.
mod conversation;
mod coverage;
pub(crate) use coverage::work_coverage;
mod extraction;
mod findings;
pub(crate) mod preparation;
mod review;
pub(crate) use extraction::prepare_checkpoint;
mod evidence;
mod hygiene;
#[cfg(test)]
mod tests;

pub(crate) use conversation::{Digest, DigestError, Limits, Outcome};
use conversation::Hold;
/// The digest's default model prompt, used as fallback by `playbook::active_digest_prompt` and
/// checked by `console::tests::model_text_guard_tests`.
pub(crate) use conversation::PROMPT as DIGEST_PROMPT;

use crate::{runtime::{RuntimeArea, RuntimeContext}, task_runs::{Finish, LogStream, RunHandle}, tasks::{TaskDef, TaskId}};
use serde_json::Value;
use std::{sync::atomic::{AtomicBool, Ordering}, time::Instant};

fn failed(reason: &str) -> Finish {
    Finish::Failed {
        exit_code: Some(1),
        reason: reason.into(),
    }
}

fn cancelled() -> Finish {
    Finish::Cancelled {
        reason: "digest cancelled".into(),
    }
}

fn held(context: &RuntimeContext, cancel: &AtomicBool) -> bool {
    let desired = crate::lifecycle::DesiredStore::new(context.data_dir().join("lifecycle"));
    cancel.load(Ordering::SeqCst)
        || !matches!(crate::lifecycle::effective(&desired.read(), crate::parity_clock::now_ms()), crate::lifecycle::Effective::Act { wants, .. } if wants.jobs)
}

/// The job's hold inside the Digest: its cancel flag, or a desired state without jobs (stop, maintenance).
struct JobHold<'a> {
    context: &'a RuntimeContext,
    cancel: &'a AtomicBool,
}

impl Hold for JobHold<'_> {
    fn held(&self) -> bool {
        held(self.context, self.cancel)
    }
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
}

/// Backlog the check task waits for: `contextPct` percent of the social evidence buffer.
fn check_min_messages(cfg: &Value) -> usize {
    let limit = crate::config::social_v2(cfg).context.recent_limit as f64;
    let pct = crate::settings::AUTO_FLUSH_CONTEXT_PCT.integer(cfg) as f64;
    ((limit * pct / 100.0).ceil() as usize).max(1)
}

pub(crate) fn scope_admitted(
    context: &RuntimeContext,
    cfg: &Value,
    mode: crate::config::Mode,
    key: &str,
) -> Result<bool, String> {
    if !crate::social_state::scope_admitted(cfg, mode, key) {
        return Ok(false);
    }
    if mode == crate::config::Mode::Mimic {
        return Ok(crate::config::social_v2_enabled(cfg) && context.read_social_state()?["paused"] != true);
    }
    Ok(true)
}

fn current_scope(context: &RuntimeContext, key: &str) -> Result<(Value, bool), DigestError> {
    let cfg = context.load_config().map_err(|_| DigestError::Evidence)?;
    let mode = crate::social_state::mode_checked(context).map_err(|_| DigestError::Evidence)?;
    let admitted = scope_admitted(context, &cfg, mode, key).map_err(|_| DigestError::Evidence)?;
    Ok((cfg, admitted))
}

pub fn run(context: &RuntimeContext, def: &TaskDef, log: &mut RunHandle, cancel: &AtomicBool) -> Finish {
    let current = match context.refreshed() {
        Ok(context) => context,
        Err(_) => return failed("selected digest runtime unavailable"),
    };
    let context = &current;
    // Once stop is observed, it stays in force for the whole job.
    let stopped = std::cell::Cell::new(false);
    let is_cancelled = || {
        stopped.set(stopped.get() || held(context, cancel));
        stopped.get()
    };
    if is_cancelled() {
        return cancelled();
    }
    let deadline = Instant::now() + def.timeout;
    let cfg = match context.load_config() {
        Ok(v) => v,
        Err(_) => return failed("digest configuration unavailable"),
    };
    if !crate::settings::AUTO_FLUSH_ENABLED.switch(&cfg)
        || crate::settings::LEARNING_MODE.read(&cfg) == "disabled"
    {
        log.log(LogStream::Meta, "digest disabled");
        return Finish::Succeeded;
    }
    // Daily and backlog checks have different task gates but share one progress cursor.
    // Keep this persistent OS gate for the whole run.
    let gate = match context.open_locked_file(RuntimeArea::Data, "locks/memory-digest.lock") {
        Ok(gate) => gate,
        Err(error) if error == "runtime file is already locked" => {
            if is_cancelled() {
                return cancelled();
            }
            log.log(LogStream::Meta, "digest skipped: already running");
            return Finish::Succeeded;
        }
        Err(_) => return failed("digest gate unavailable"),
    };
    if is_cancelled() {
        return cancelled();
    }
    let model = match crate::harness::one_shot::digest_model(context, &cfg) {
        Ok(model) => model,
        Err(error) => return failed(&format!("digest model unavailable: {}", error.0)),
    };
    let digest = Digest::runtime(context, &cfg, model.as_ref());
    let keys = match digest.conversations() {
        Ok(keys) => keys,
        Err(DigestError::Storage) => return failed("digest storage unavailable"),
        Err(_) => return failed("digest evidence unavailable"),
    };
    let mut gate = Some(gate);
    let limits = Limits {
        min_messages: if def.id == TaskId::MemoryDigestCheck { check_min_messages(&cfg) } else { 1 },
        min_interval_ms: crate::settings::AUTO_FLUSH_MIN_INTERVAL.integer(&cfg) * 60_000,
    };
    let max = crate::settings::AUTO_FLUSH_MAX_SESSIONS.integer(&cfg) as usize;
    let (mut written, mut memories, mut quiet, mut failures) = (0usize, 0usize, 0usize, 0usize);
    let hold = JobHold { context, cancel };
    for key in keys {
        if is_cancelled() {
            return cancelled();
        }
        if Instant::now() >= deadline {
            return failed("digest timed out");
        }
        if written >= max {
            break;
        }
        let key_cfg = match current_scope(context, &key) {
            Ok((cfg, true)) => cfg,
            Ok((_, false)) => {
                quiet += 1;
                continue;
            }
            Err(_) => return failed("digest permissions unavailable"),
        };
        let current = match crate::harness::store::verbatim::has_scope(context, &key) {
            Ok(value) => value,
            Err(_) => return failed("digest source unavailable"),
        };
        let result = if current {
            // Current readers serialize each conversation by a durable lease.
            // The separate legacy job gate may be released here.
            drop(gate.take());
            extraction::scheduled(context, &key, &limits, &hold)
        } else {
            match crate::settings::temporary(context, &key_cfg, &key) {
                Ok((true, _)) => continue,
                Err(_) => return failed("digest permissions unavailable"),
                _ => {}
            }
            if gate.is_none() {
                let Ok(lock) =
                    context.open_locked_file(RuntimeArea::Data, "locks/memory-digest.lock")
                else {
                    return failed("digest gate unavailable");
                };
                gate = Some(lock);
            }
            let current_model = if key_cfg == cfg {
                model.clone()
            } else {
                match crate::harness::one_shot::digest_model(context, &key_cfg) {
                    Ok(model) => model,
                    Err(error) => return failed(&format!("digest model unavailable: {}", error.0)),
                }
            };
            Digest::runtime(context, &key_cfg, current_model.as_ref())
                .run_conversation(&key, &limits, &hold)
        };
        match result {
            Ok(Outcome::Quiet) => quiet += 1,
            Ok(Outcome::TokenCapReached) => {
                log.log(LogStream::Meta, "digest stopped: daily token cap reached");
                break;
            }
            Ok(Outcome::Written { memories: count, .. }) => {
                written += 1;
                memories += count;
            }
            Err(DigestError::Cancelled) => {
                if !is_cancelled() && matches!(current_scope(context, &key), Ok((_, false))) {
                    quiet += 1;
                    continue;
                }
                return cancelled();
            }
            Err(error) => {
                failures += 1;
                log.log(LogStream::Meta, &format!("digest failed step={} kind={}", error.step(), error.kind()));
            }
        }
    }
    log.log(LogStream::Meta, &format!("digest written={written} memories={memories} quiet={quiet} failures={failures}"));
    if is_cancelled() {
        return cancelled();
    }
    if failures == 0 {
        Finish::Succeeded
    } else {
        failed("digest conversation failed")
    }
}
