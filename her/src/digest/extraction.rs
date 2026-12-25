//! The background admission gate is a short SQLite claim. Once a result is
//! verified, an interrupted memory write can be retried locally, independently
//! of the next foreground adoption.
use super::conversation::{civil_day, Commit, Hold};
use super::findings::{Envelope, Findings, MemorySection, JOINT, MEMORY};
use super::review::{self, Review};
use super::{Digest, DigestError, Limits, Outcome};
use crate::harness::store::{
    extraction::{Binding, Lease, PolicyError, Publication},
    preparation::{foreground, Reservation, Sharing},
    verbatim,
};
use crate::harness::{handover, one_shot, usage};
use crate::runtime::RuntimeContext;
use crate::settings;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

#[derive(Serialize, Deserialize)]
struct Pending {
    id: String,
    binding: Binding,
    review: Review,
    findings: Findings,
    charge: Option<(String, i64)>,
}

struct Job<'a> {
    context: &'a RuntimeContext,
    key: &'a str,
    cfg: &'a Value,
    hold: &'a dyn Hold,
    shared: bool,
    binding: Binding,
    deadline: Instant,
}

fn learning_paused(context: &RuntimeContext) -> bool {
    crate::schedule::system_job_paused(context, "memory-digest")
        || crate::schedule::system_job_paused(context, "memory-digest-check")
}

fn policy_error(err: PolicyError) -> DigestError {
    match err {
        PolicyError::PolicyChanged => DigestError::CancelledAt("cancelled:policy-changed"),
        PolicyError::StoreReplaced => DigestError::CancelledAt("cancelled:store-replaced"),
        PolicyError::Withdrawn => DigestError::CancelledAt("cancelled:authority-withdrawn"),
        PolicyError::Read => DigestError::PolicyRead,
    }
}

fn hold_cancelled(hold: &dyn Hold) -> DigestError {
    DigestError::CancelledAt(if hold.cancelled() {
        "cancelled:hold"
    } else {
        "cancelled:lifecycle-hold"
    })
}

impl Job<'_> {
    fn check(&self) -> Result<(), DigestError> {
        if self.hold.held() {
            return Err(hold_cancelled(self.hold));
        }
        if self.shared && learning_paused(self.context) {
            return Err(DigestError::CancelledAt("cancelled:paused"));
        }
        match foreground(self.context) {
            Ok(false) => {}
            Ok(true) => return Err(DigestError::CancelledAt("cancelled:foreground")),
            Err(_) => return Err(DigestError::Storage),
        }
        if !self
            .binding
            .verify(self.context, self.key)
            .map_err(policy_error)?
        {
            return Err(DigestError::CancelledAt("cancelled:binding-changed"));
        }
        if Instant::now() >= self.deadline {
            return Err(DigestError::Model("timeout"));
        }
        Ok(())
    }

    #[cfg(test)]
    fn probed_preflight(&self) -> Result<Option<crate::harness::store::extraction::Policy>, PolicyError> {
        use crate::faithfulness::PreflightProbe;
        let probe = self.context.scenario.as_ref().and_then(|w| w.upgrade()).and_then(|s| s.preflight_probe);
        match probe {
            Some(PreflightProbe::Contention) => std::thread::scope(|scope| {
                let (ready, started) = std::sync::mpsc::sync_channel(1);
                let (release, done) = std::sync::mpsc::sync_channel::<()>(1);
                let ctx = self.context.clone();
                scope.spawn(move || {
                    let _gate = crate::conversation_state::acquire(&ctx).unwrap();
                    ready.send(()).unwrap();
                    let _ = done.recv();
                });
                started.recv().unwrap();
                let result = self.binding.preflight(self.context, self.key);
                drop(release);
                result
            }),
            Some(PreflightProbe::ChangedBinding) => {
                crate::social_state::ensure_or_rotate(self.context, self.key, true).unwrap();
                self.binding.preflight(self.context, self.key)
            }
            None => self.binding.preflight(self.context, self.key),
        }
    }

    fn commit_policy(&self) -> Result<crate::harness::store::extraction::Policy, DigestError> {
        #[cfg(test)]
        let preflight = self.probed_preflight();
        #[cfg(not(test))]
        let preflight = self.binding.preflight(self.context, self.key);
        let policy = preflight
            .map_err(policy_error)?
            .ok_or(DigestError::CancelledAt("cancelled:binding-changed"))?;
        // A pause or a source edit during any subsequent reads invalidates
        // the same marker checked at publication.
        self.check()?;
        Ok(policy)
    }

    fn store(&self) -> Result<crate::memory::MemoryStore, DigestError> {
        // Never settle an old reservation or create an empty database after
        // a replacement. Check the original file while restore is excluded.
        let gate =
            crate::restore::writer_gate_shared(self.context).map_err(|_| DigestError::Storage)?;
        if !self
            .binding
            .same_store(self.context)
            .map_err(|_| DigestError::Storage)?
        {
            return Err(DigestError::CancelledAt("cancelled:store-replaced"));
        }
        crate::memory::open_store_under_gate(self.context, self.cfg, gate)
            .map_err(|_| DigestError::Storage)
    }

    fn commit(&self, lease: &Lease<'_>, pending: &Pending) -> Result<Outcome, DigestError> {
        if pending.binding != self.binding {
            return Err(DigestError::CancelledAt("cancelled:binding-changed"));
        }
        let review = &pending.review;
        let ids: Vec<_> = review.receipts.iter().map(|r| r.identity.clone()).collect();
        let (committed, visible) = {
            let store = self.store()?;
            if let Some((day, tokens)) = &pending.charge {
                store
                    .settle_digest(day, &pending.id, *tokens)
                    .map_err(|_| DigestError::Storage)?;
            }
            let reader = store.for_reader(self.key);
            let seen = !ids.is_empty()
                && reader
                    .digest_seen(&ids)
                    .map_err(|_| DigestError::Storage)?
                    .into_iter()
                    .all(|known| known);
            let visible = if !seen && pending.findings.has_cards() {
                reader.visible_cards().map_err(|_| DigestError::Storage)?
            } else {
                Vec::new()
            };
            (seen, visible)
        };
        if committed {
            lease.acknowledge().map_err(|_| DigestError::Storage)?;
            return Ok(Outcome::Quiet);
        }
        let policy = self.commit_policy()?;
        let messages = match review.messages(self.context, self.cfg, self.key, &pending.binding) {
            Err(error @ DigestError::Output("source-unavailable")) => {
                lease.acknowledge().map_err(|_| DigestError::Storage)?;
                return Err(error);
            }
            result => result?,
        };
        #[cfg(test)]
        crate::harness::store::extraction::before_commit();
        let parsed = pending.findings.verify(&messages)?;
        let cards = Digest::check_cards(self.context, self.cfg, self.key, visible, true)?;
        let commit = Commit {
            cfg: self.cfg,
            cards,
            space: &review.space,
            expected: review.expected,
            through: review.through,
            replies: review.replies,
            messages: &messages,
            source: format!("digest:{}:{}:{}", self.key, review.space, pending.id),
            coverage: Some(her_memory::DigestCoverage {
                extraction: &pending.id,
                sources: &review.receipts,
                expected_replies: review.from,
            }),
        };
        let store = self.store()?;
        // Opening the store pins restore. Never queue for a memory writer
        // under the social gate. A busy database leaves the packet retryable.
        store
            .conn()
            .busy_timeout(std::time::Duration::ZERO)
            .map_err(|_| DigestError::Storage)?;
        let outcome = commit.apply(&store, self.key, parsed, || {
            let approval = policy
                .under_restore(self.context)
                .map_err(policy_error)?;
            if self.hold.cancelled() {
                return Err(DigestError::CancelledAt("cancelled:hold"));
            }
            if Instant::now() >= self.deadline {
                return Err(DigestError::Model("timeout"));
            }
            Ok(approval)
        })?;
        drop(store);
        lease.acknowledge().map_err(|_| DigestError::Storage)?;
        Ok(outcome)
    }

    fn attempt(
        &self,
        lease: &Lease<'_>,
        limits: &Limits,
        scheduled: bool,
        blocked: Option<Sharing>,
    ) -> Result<(bool, Outcome), DigestError> {
        let context = self.context;
        let key = self.key;
        let cfg = self.cfg;
        let learning = blocked.is_none();
        if let Some(saved) = &lease.pending {
            let pending: Pending =
                serde_json::from_value(saved.clone()).map_err(|_| DigestError::Storage)?;
            if !learning && pending.binding == self.binding {
                return Ok((false, Outcome::Quiet));
            }
            if learning && pending.binding == self.binding {
                return self.commit(lease, &pending).map(|result| (false, result));
            }
            lease.acknowledge().map_err(|_| DigestError::Storage)?;
        }
        if (lease.ready && !scheduled) || throttled(context, cfg)? {
            return Ok((false, Outcome::Quiet));
        }
        let digest_prompt = crate::playbook::active_digest_prompt(context);
        let compatible = digest_prompt == super::DIGEST_PROMPT;
        let plan = if lease.ready || !preparation_enabled(cfg) {
            None
        } else {
            handover::Plan::capture(
                context,
                cfg,
                key,
                &self.binding,
                learning && compatible,
                &|| self.check().is_err(),
            )
            .map_err(|_| DigestError::Evidence)?
        };
        if !scheduled && plan.is_none() {
            return Ok((false, Outcome::Quiet));
        }
        let read = |plan| review::read(context, cfg, key, &self.binding, plan, limits, scheduled);
        let (mut reading, mut reason) = if let Some(reason) = blocked {
            (None, reason)
        } else {
            let (reading, decision) = read(plan.as_ref().filter(|_| compatible))?;
            (
                reading,
                if compatible {
                    decision
                } else {
                    Sharing::CustomPrompt
                },
            )
        };
        let day = civil_day(cfg, crate::parity_clock::now_ms());
        let reserve = |system: &str, input: &str| -> Result<Option<Reservation<'_>>, DigestError> {
            let Ok(tokens) = one_shot::extraction_tokens(cfg, system, input) else {
                return Ok(None);
            };
            self.check()?;
            let cap = settings::PREPARATION_DAILY_TOKEN_CAP.integer(cfg);
            let captured = &plan.as_ref().ok_or(DigestError::Evidence)?.last_turn;
            Reservation::reserve(lease, captured, &day, tokens, cap)
                .map_err(|_| DigestError::Storage)
        };
        let mut reservation = None;
        if let Some(batch) = reading.as_ref().filter(|r| r.joint) {
            reservation = reserve(&format!("{JOINT}\n{MEMORY}"), &batch.input)?;
            if reservation.is_none() {
                // Rebuild from original Digest evidence alone. A failed
                // preparation grant cannot widen the scheduled job's input.
                reading = if scheduled { read(None)?.0 } else { None };
                reason = Sharing::Separate;
            }
        }
        if scheduled && reading.is_none() {
            return Ok((false, Outcome::Quiet));
        }
        if reading
            .as_ref()
            .is_some_and(|r| r.review.anchors.is_empty())
        {
            let Some(batch) = reading else {
                return Err(DigestError::Evidence);
            };
            let pending = Pending {
                id: lease.id.clone(),
                binding: self.binding.clone(),
                review: batch.review,
                findings: Findings::empty(),
                charge: None,
            };
            return self.commit(lease, &pending).map(|result| (false, result));
        }
        let mut prompt = handover::SUMMARY_PROMPT.to_owned();
        let mut input = plan.as_ref().map(|p| p.text.clone()).unwrap_or_default();
        if let Some(batch) = &reading {
            let system = if batch.joint {
                format!("{JOINT}\n{MEMORY}")
            } else if compatible {
                MEMORY.to_owned()
            } else {
                format!("{digest_prompt}\n{MEMORY}")
            };
            let cost = one_shot::extraction_tokens(cfg, &system, &batch.input);
            self.check()?;
            let cap = settings::DIGEST_DAILY_TOKEN_CAP.integer(cfg);
            let fits = match cost {
                Ok(cost) => self
                    .store()?
                    .reserve_digest(&day, &lease.id, cost, cap)
                    .map_err(|_| DigestError::Storage)?,
                Err(error) if !batch.joint => return Err(DigestError::Model(error.0)),
                Err(_) => false,
            };
            if fits {
                prompt = system;
                input = batch.input.clone();
            } else if scheduled {
                return Ok((false, Outcome::TokenCapReached));
            } else {
                drop(reservation.take());
                reading = None;
                reason = Sharing::DigestBudget;
            }
        }
        let joint = reading.as_ref().is_some_and(|r| r.joint);
        let summary = plan.as_ref().filter(|_| reading.is_none() || joint);
        if summary.is_some() && !joint {
            reservation = reserve(&prompt, &input)?;
            if reservation.is_none() {
                return Ok((false, Outcome::TokenCapReached));
            }
        }
        let job = if joint {
            usage::EXTRACTION
        } else if summary.is_some() {
            usage::SUMMARY
        } else {
            usage::DIGEST
        };
        let meter = std::sync::Arc::new(usage::ExtractionMeter::new(
            &lease.id,
            reservation.is_some(),
        ));
        let stop_reason = std::cell::Cell::new(None);
        let dispatch = (|| {
            let model = one_shot::extraction_model(context, cfg, key, job, Some(meter.clone()))
                .map_err(|e| DigestError::Model(e.0))?;
            self.check()?;
            #[cfg(test)]
            if context.test_one_shot(one_shot::Job::Digest).is_some() {
                meter.submit(context).map_err(|_| DigestError::Storage)?;
                meter.mark_sent();
            }
            Ok::<_, DigestError>(model.complete_guarded(
                &prompt,
                &input,
                self.deadline.saturating_duration_since(Instant::now()),
                &|| {
                    if stop_reason.get().is_some() {
                        return true;
                    }
                    let check = self.check().and_then(|()| {
                        if !meter.was_sent() && throttled(context, cfg)? {
                            return Err(DigestError::CancelledAt("cancelled:throttled"));
                        }
                        Ok(())
                    });
                    stop_reason.set(check.err());
                    check.is_err()
                },
            ))
        })();
        if !meter.was_sent() {
            if reading.is_some() {
                self.store()?
                    .release_digest(&day, &lease.id)
                    .map_err(|_| DigestError::Storage)?;
            }
            if let Some(permit) = reservation.as_mut() {
                permit.withdraw().map_err(|_| DigestError::Storage)?;
            }
        }
        // A paid failure starts the same per-conversation cooldown as the
        // legacy Digest. It grants no coverage and never advances a cursor.
        let failed_space = reading.as_ref()
            .filter(|_| meter.was_sent() && limits.min_interval_ms > 0)
            .map(|batch| batch.review.space.clone());
        let result = dispatch?;
        // Missing counters keep their reservation. An explicit measured zero
        // releases it. A refused or truncated answer can still be billable.
        let measured = meter.measured.get().copied().unwrap_or_else(|| {
            result
                .as_ref()
                .ok()
                .and_then(|(_, spent)| (*spent > 0).then_some(*spent as i64))
        });
        let checked = match (&result, stop_reason.get()) {
            (Err(one_shot::ModelError("cancelled")), Some(error)) => Err(error),
            _ => self.check(),
        };
        let cancelled = checked.as_ref().is_err_and(DigestError::is_cancelled)
            || (checked.is_ok() && matches!(result, Err(one_shot::ModelError("cancelled"))));
        let charge = measured
            .filter(|_| reading.is_some() && meter.was_sent())
            .map(|n| (day, n));
        let settle = |failure: Option<&str>| -> Result<(), DigestError> {
            if charge.is_none() && failure.is_none() {
                return Ok(());
            }
            let store = self.store()?;
            if let Some((day, spent)) = &charge {
                store.settle_digest(day, &lease.id, *spent).map_err(|_| DigestError::Storage)?;
            }
            if let Some(space) = failure {
                store.for_reader(key).digest_failed(space).map_err(|_| DigestError::Storage)?;
            }
            Ok(())
        };
        if let Some(permit) = reservation.as_mut().filter(|_| meter.was_sent()) {
            let state = if cancelled {
                "cancelled"
            } else if result.is_err() || checked.is_err() {
                "failed"
            } else {
                "received"
            };
            if permit.settle(measured, state, reason).is_err() {
                settle(None)?;
                return Err(DigestError::Storage);
            }
        }
        if cancelled || checked.is_err() {
            settle(if cancelled { None } else { failed_space.as_deref() })?;
            checked?;
            return Err(DigestError::CancelledAt("cancelled:model-cancelled"));
        }
        let envelope = match result {
            Err(error) => {
                settle(failed_space.as_deref())?;
                return Err(DigestError::Model(error.0));
            }
            Ok((answer, _)) if reading.is_some() => {
                match serde_json::from_str::<Envelope>(answer.trim()) {
                    Ok(result) => result,
                    Err(_) => {
                        settle(failed_space.as_deref())?;
                        return Err(DigestError::Output("malformed-envelope"));
                    }
                }
            }
            Ok((answer, _)) => Envelope {
                summary: Value::String(answer),
                memory: None,
            },
        };
        let mut continuation = summary
            .map(|p| {
                p.candidate(
                    context,
                    cfg,
                    &self.binding,
                    &lease.id,
                    envelope.summary.as_str().unwrap_or(""),
                )
                .map_err(DigestError::Output)
            })
            .transpose();
        let mut memory = reading
            .map(|batch| {
                let Some(MemorySection::Complete(findings)) = envelope.memory else {
                    return Err(DigestError::Output("incomplete-memory"));
                };
                let messages = batch.review.messages(context, cfg, key, &self.binding)?;
                findings.verify(&messages)?;
                Ok::<_, DigestError>(Pending {
                    id: lease.id.clone(),
                    binding: self.binding.clone(),
                    review: batch.review,
                    findings,
                    charge: charge.clone(),
                })
            })
            .transpose();
        let mut packet = memory
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| DigestError::Storage)?;
        if packet
            .as_ref()
            .is_some_and(|text| text.len() > crate::harness::store::extraction::MAX_PACKET_BYTES)
        {
            // A malformed provider result cannot invalidate the independent
            // continuation. No receipt is earned by the withheld finding.
            memory = Err(DigestError::Output("oversized-memory"));
            packet = None;
        }
        if matches!(continuation, Ok(Some(_))) || packet.is_some() {
            let publication = self.commit_policy().and_then(|policy| {
                lease
                    .publish(
                        &self.binding,
                        continuation.as_ref().ok().cloned().flatten(),
                        packet,
                        policy,
                        || self.hold.cancelled() || Instant::now() >= self.deadline,
                    )
                    .map_err(|_| DigestError::Storage)
            });
            match publication {
                Ok(Publication::Complete) => {}
                Ok(Publication::CheckpointRejected(reason)) => {
                    continuation = Err(DigestError::Output(reason));
                }
                Err(error) => {
                    // There is no durable pending result to settle on restart.
                    // An acknowledged provider charge survives a failed publication.
                    settle(None)?;
                    return Err(error);
                }
            }
        }
        let ready = matches!(continuation, Ok(Some(_)));
        if memory.is_err() {
            settle(failed_space.as_deref())?;
        }
        let outcome = match memory {
            Ok(Some(pending)) => self.commit(lease, &pending)?,
            Ok(None) => Outcome::Quiet,
            Err(error) if ready => {
                handover::record(
                    context,
                    key,
                    "digest-pending",
                    crate::run_record::Outcome::Failed,
                    error.kind().into(),
                );
                Outcome::Quiet
            }
            Err(error) => return Err(error),
        };
        if let Err(error) = continuation {
            if !scheduled {
                return Err(error);
            }
            handover::record(
                context,
                key,
                "summary-failed",
                crate::run_record::Outcome::Failed,
                error.kind().into(),
            );
        }
        Ok((ready, outcome))
    }
}

pub(super) fn preparation_block(cfg: &Value) -> Option<&'static str> {
    if !settings::HARNESS_SUMMARIES.switch(cfg) {
        Some("summariesDisabled")
    } else if !settings::PREPARATION_ENABLED.switch(cfg) {
        Some("preparationDisabled")
    } else if settings::PREPARATION_EXCLUSIVE.switch(cfg) {
        Some("exclusive")
    } else if settings::PREPARATION_DAILY_TOKEN_CAP.integer(cfg) == 0 {
        Some("preparationBudget")
    } else {
        None
    }
}

pub(super) fn preparation_enabled(cfg: &Value) -> bool {
    preparation_block(cfg).is_none()
}

pub(super) fn learning_block(cfg: &Value, scheduled: bool) -> Option<Sharing> {
    let mode = settings::LEARNING_MODE.read(cfg);
    if mode == "disabled" {
        Some(Sharing::LearningDisabled)
    } else if !settings::AUTO_FLUSH_ENABLED.switch(cfg)
        || settings::AUTO_FLUSH_MAX_SESSIONS.integer(cfg) == 0
    {
        Some(Sharing::DigestDisabled)
    } else if !scheduled && mode != "shared" {
        Some(Sharing::ScheduledOnly)
    } else {
        None
    }
}

fn throttled(context: &RuntimeContext, cfg: &Value) -> Result<bool, DigestError> {
    let now = crate::parity_clock::now_ms();
    if crate::quota_backoff::is_daily_cap_exceeded(context, cfg, now).exceeded {
        return Ok(true);
    }
    let route = one_shot::digest_walk_of(cfg)
        .and_then(|walk| walk.routes.into_iter().next())
        .ok_or(DigestError::Model("unconfigured"))?;
    let endpoint = settings::resolve_model_endpoint_and_key(context)
        .map_err(|_| DigestError::Storage)?
        .effective_endpoint
        .ok_or(DigestError::Model("unconfigured"))?;
    let pool = crate::quota_backoff::route_pool_key(
        &crate::runtime::model_openai_endpoint(&endpoint),
        &route,
    );
    crate::quota_backoff::check_backed_off(context, cfg, &pool, now)
        .map(|window| window.is_some())
        .map_err(|_| DigestError::Storage)
}

fn run(
    context: &RuntimeContext,
    key: &str,
    hold: &dyn Hold,
    scheduled: Option<&Limits>,
) -> Result<(bool, Outcome), DigestError> {
    if hold.held() {
        return Err(hold_cancelled(hold));
    }
    let cfg = context.load_config().map_err(|_| DigestError::Evidence)?;
    let cfg = &cfg;
    let mode = crate::social_state::mode_checked(context).map_err(|_| DigestError::Evidence)?;
    if !super::scope_admitted(context, cfg, mode, key).map_err(|_| DigestError::Evidence)?
        || (scheduled.is_none() && !preparation_enabled(cfg))
        || foreground(context).map_err(|_| DigestError::Storage)?
    {
        return Ok((false, Outcome::Quiet));
    }
    let blocked = if let Some(reason) = learning_block(cfg, scheduled.is_some()) {
        Some(reason)
    } else if scheduled.is_none() && learning_paused(context) {
        Some(Sharing::DigestPaused)
    } else if settings::temporary(context, cfg, key)
        .map_err(|_| DigestError::Evidence)?
        .0
    {
        Some(Sharing::Temporary)
    } else if !verbatim::has_scope(context, key).map_err(|_| DigestError::Evidence)? {
        Some(Sharing::NoOverlap)
    } else {
        None
    };
    if blocked.is_some() && scheduled.is_some() {
        return Ok((false, Outcome::Quiet));
    }
    let timeout = one_shot::digest_timeout(cfg);
    let deadline = Instant::now() + timeout;
    let Some(lease) = Lease::claim(context, key, timeout).map_err(|_| DigestError::Storage)? else {
        return Ok((false, Outcome::Quiet));
    };
    if blocked.is_none()
        && !crate::memory::db_exists_for_runtime(context).map_err(|_| DigestError::Storage)?
    {
        drop(crate::memory::open_store(context, cfg).map_err(|_| DigestError::Storage)?);
    }
    let binding = Binding::current(context, cfg, key).map_err(|err| match err {
        PolicyError::Read => DigestError::Evidence,
        other => policy_error(other),
    })?;
    // The claim can wait. A newly temporary scope can narrow the original
    // decision, but a later grant cannot expand this attempt.
    let blocked = blocked.or(binding.temporary.then_some(Sharing::Temporary));
    if blocked.is_some() && scheduled.is_some() {
        return Ok((false, Outcome::Quiet));
    }
    let limits = Limits {
        min_messages: 1,
        min_interval_ms: settings::AUTO_FLUSH_MIN_INTERVAL.integer(cfg) * 60_000,
    };
    let job = Job {
        context,
        cfg,
        key,
        hold,
        shared: blocked.is_none() && scheduled.is_none(),
        binding,
        deadline,
    };
    job.attempt(
        &lease,
        scheduled.unwrap_or(&limits),
        scheduled.is_some(),
        blocked,
    )
}

/// Synchronous worker entry point. Run off the reply executor. Returns true
/// only when a fresh candidate became ready for a later admission.
pub(crate) fn prepare_checkpoint(
    context: &RuntimeContext,
    key: &str,
    cancel: &AtomicBool,
) -> Result<bool, DigestError> {
    run(context, key, &super::JobHold { context, cancel }, None)
        .map(|(ready, _)| ready)
        .inspect_err(|err| {
            if !err.is_cancelled() {
                handover::record(
                    context,
                    key,
                    "summary-failed",
                    crate::run_record::Outcome::Failed,
                    err.kind().into(),
                );
            }
        })
}

pub(super) fn scheduled(
    context: &RuntimeContext,
    key: &str,
    limits: &Limits,
    hold: &dyn Hold,
) -> Result<Outcome, DigestError> {
    run(context, key, hold, Some(limits)).map(|(_, outcome)| outcome)
}
