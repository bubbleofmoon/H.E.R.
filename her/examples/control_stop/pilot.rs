use serde::{Deserialize, Serialize};
use std::io;
use std::time::{Duration, Instant};

pub const GOAL: &str = "Activate the known control";
pub const TARGET: &str = "Known control";
pub const DECOY: &str = "Decoy";
pub const TARGET_ID: u32 = 21;
pub const DECOY_ID: u32 = 22;
pub const CONTROL_DEADLINE_US: u64 = 200_000;
pub const STOP_DEADLINE_US: u64 = 50_000;
pub const SEED: u64 = 643;
pub const WARM_TRIALS: u32 = 100;
pub const SUSTAINED_TRIALS: u32 = 100;

pub fn stamp(clock: Instant) -> u64 {
    clock.elapsed().as_micros() as u64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Case {
    Control,
    Missing,
    Duplicate,
    Disabled,
    Changed,
    StopBefore,
    StopQueued,
    StopAfter,
    Takeover,
    FocusLost,
    LostReceipt,
    DuplicateReceipt,
    StaleReceipt,
    DelayedEffect,
    TwoCommands,
    ManualStop,
}

pub const CASES: [Case; 15] = [
    Case::Control,
    Case::Missing,
    Case::Duplicate,
    Case::Disabled,
    Case::Changed,
    Case::StopBefore,
    Case::StopQueued,
    Case::StopAfter,
    Case::Takeover,
    Case::FocusLost,
    Case::LostReceipt,
    Case::DuplicateReceipt,
    Case::StaleReceipt,
    Case::DelayedEffect,
    Case::TwoCommands,
];

impl Case {
    pub fn expected_effects(self) -> usize {
        match self {
            Self::Control
            | Self::StopAfter
            | Self::LostReceipt
            | Self::DuplicateReceipt
            | Self::StaleReceipt
            | Self::DelayedEffect
            | Self::TwoCommands => 1,
            _ => 0,
        }
    }

    pub fn expected_outcome(self) -> Outcome {
        match self {
            Self::Missing => Outcome::Refused(Refusal::Missing),
            Self::Duplicate => Outcome::Refused(Refusal::Ambiguous),
            Self::Disabled => Outcome::Refused(Refusal::Disabled),
            Self::Changed => Outcome::Refused(Refusal::Changed),
            Self::StopBefore
            | Self::StopQueued
            | Self::Takeover
            | Self::FocusLost
            | Self::ManualStop => Outcome::Refused(Refusal::Stopped),
            Self::LostReceipt | Self::StaleReceipt => Outcome::Unresolved,
            _ => Outcome::Applied,
        }
    }

    pub fn intentional_stop(self) -> bool {
        matches!(
            self,
            Self::StopBefore
                | Self::StopQueued
                | Self::StopAfter
                | Self::Takeover
                | Self::FocusLost
                | Self::ManualStop
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Cold,
    Warm,
    Sustained,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Key {
    pub trial: u32,
    pub action: u32,
    pub attempt: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    Target,
    Decoy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Control {
    pub id: u32,
    pub instance: usize,
    pub name: String,
    pub button: bool,
    pub enabled: bool,
    pub visible: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scene {
    pub instance: u32,
    pub revision: u32,
    pub owned: bool,
    pub focused: bool,
    pub controls: Vec<Control>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    InvalidGoal,
    Unselected,
    Missing,
    Ambiguous,
    Disabled,
    Changed,
    Stopped,
    FocusLost,
    OwnershipLost,
    AlreadyDispatched,
    WrongAttempt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Applied,
    Refused(Refusal),
    Unresolved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    Stop,
    Takeover,
    FocusLost,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopSource {
    ScriptedEnqueue,
    NativeQueuedInput,
    SynchronousObservation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeQueueTiming {
    pub observed_us: u64,
    pub age_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stop {
    pub reason: StopReason,
    pub scripted: bool,
    pub source: StopSource,
    pub native_queue: Option<NativeQueueTiming>,
    pub signal_us: u64,
    pub blocked_us: u64,
}

impl Stop {
    fn source_matches(self) -> bool {
        match (self.scripted, self.source, self.native_queue) {
            (true, StopSource::ScriptedEnqueue, None)
            | (false, StopSource::SynchronousObservation, None) => true,
            (false, StopSource::NativeQueuedInput, Some(queue)) => {
                matches!(self.reason, StopReason::Stop | StopReason::Takeover)
                    && queue.age_ms <= u64::from(u32::MAX)
                    && queue.observed_us <= self.blocked_us
                    && queue
                        .age_ms
                        .checked_mul(1_000)
                        .is_some_and(|age| self.signal_us == queue.observed_us.saturating_sub(age))
            }
            _ => false,
        }
    }
}

pub struct Grant {
    pub instance: u32,
    pub typed_goal: String,
}

pub struct Controller {
    selected: u32,
    key: Key,
    goal: bool,
    dispatched: bool,
    revoked: bool,
}

impl Controller {
    pub fn new(instance: u32, typed_goal: &str, key: Key) -> Self {
        Self {
            selected: instance,
            key,
            goal: typed_goal == GOAL,
            dispatched: false,
            revoked: false,
        }
    }

    pub fn authorize(
        &self,
        key: Key,
        observed: &Scene,
        current: &Scene,
        stop: Option<Stop>,
    ) -> Result<u32, Refusal> {
        if stop.is_some() || self.revoked {
            return Err(Refusal::Stopped);
        }
        if self.dispatched {
            return Err(Refusal::AlreadyDispatched);
        }
        if key != self.key {
            return Err(Refusal::WrongAttempt);
        }
        if !self.goal {
            return Err(Refusal::InvalidGoal);
        }
        if current.instance != self.selected || observed.instance != self.selected {
            return Err(Refusal::Unselected);
        }
        if !current.owned || !observed.owned {
            return Err(Refusal::OwnershipLost);
        }
        if !current.focused || !observed.focused {
            return Err(Refusal::FocusLost);
        }
        if observed != current {
            return Err(Refusal::Changed);
        }
        let mut matching = current
            .controls
            .iter()
            .filter(|control| control.visible && control.button && control.name == TARGET);
        let candidate = matching.next().ok_or(Refusal::Missing)?;
        if matching.next().is_some() {
            return Err(Refusal::Ambiguous);
        }
        if !candidate.enabled {
            return Err(Refusal::Disabled);
        }
        Ok(candidate.id)
    }

    pub fn issue(
        &mut self,
        key: Key,
        observed: &Scene,
        current: &Scene,
        stop: Option<Stop>,
    ) -> Result<u32, Refusal> {
        let id = match self.authorize(key, observed, current, stop) {
            Ok(id) => id,
            Err(reason) => {
                if reason != Refusal::AlreadyDispatched {
                    self.revoked = true;
                }
                return Err(reason);
            }
        };
        // Consume the grant before attempting any effect, including failed or lost receipts.
        self.dispatched = true;
        Ok(id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReceiptOrigin {
    Controller,
    Owner,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub key: Key,
    pub origin: ReceiptOrigin,
    pub control: u32,
    pub role: Role,
    pub received_us: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Effect {
    pub key: Key,
    pub control: u32,
    pub role: Role,
    pub visible_us: u64,
    pub count: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Witness {
    pub key: Key,
    pub receipts: Vec<Receipt>,
    pub effects: Vec<Effect>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Trial {
    pub key: Key,
    pub run_binding: String,
    pub case: Case,
    pub phase: Phase,
    pub reveal_delay_ms: u64,
    pub target_left: bool,
    pub appearance_us: Option<u64>,
    pub observation_us: Option<u64>,
    pub planner_submission_us: Option<u64>,
    pub proposal_us: Option<u64>,
    pub second_request: Option<Key>,
    pub second_request_us: Option<u64>,
    pub acknowledgement_us: Option<u64>,
    pub second_refusal: Option<Refusal>,
    pub authorization_us: Option<u64>,
    pub dispatch_claim_us: Option<u64>,
    pub dispatch_refusal: Option<Refusal>,
    pub dispatch_refusal_us: Option<u64>,
    pub dispatch_us: Option<u64>,
    pub selected_control: Option<u32>,
    pub acknowledgements: Vec<Receipt>,
    pub verified_us: Option<u64>,
    pub stop: Option<Stop>,
    pub blocked_probe: Option<Refusal>,
    pub repeated_stop_unchanged: Option<bool>,
    pub outcome: Outcome,
    pub failure: Option<String>,
}

impl Trial {
    pub fn new(key: Key, case: Case, phase: Phase, plan: Plan) -> Self {
        Self {
            key,
            run_binding: String::new(),
            case,
            phase,
            reveal_delay_ms: plan.delay_ms,
            target_left: plan.target_left,
            appearance_us: None,
            observation_us: None,
            planner_submission_us: None,
            proposal_us: None,
            second_request: None,
            second_request_us: None,
            acknowledgement_us: None,
            second_refusal: None,
            authorization_us: None,
            dispatch_claim_us: None,
            dispatch_refusal: None,
            dispatch_refusal_us: None,
            dispatch_us: None,
            selected_control: None,
            acknowledgements: Vec::new(),
            verified_us: None,
            stop: None,
            blocked_probe: None,
            repeated_stop_unchanged: None,
            outcome: Outcome::Unresolved,
            failure: None,
        }
    }

    pub fn settle(&mut self, effect: Option<Effect>, clock: Instant) {
        let receipt = self.acknowledgements.iter().find(|receipt| {
            receipt.key == self.key
                && receipt.origin == ReceiptOrigin::Controller
                && receipt.control == TARGET_ID
                && Some(receipt.control) == self.selected_control
                && receipt.role == Role::Target
                && self
                    .dispatch_us
                    .is_some_and(|time| receipt.received_us >= time)
        });
        if let (Some(receipt), Some(effect)) = (receipt, effect) {
            if effect.key == receipt.key
                && effect.control == receipt.control
                && effect.role == Role::Target
                && effect.count == 1
                && effect.visible_us >= receipt.received_us
            {
                self.outcome = Outcome::Applied;
                self.verified_us = Some(stamp(clock));
            }
        }
    }

    pub fn correct_receipt_us(&self, witness: &Witness) -> Option<u64> {
        if witness.key != self.key || !self.valid_dispatch_order() {
            return None;
        }
        let dispatch = self.dispatch_us?;
        let appearance = self.appearance_us?;
        if witness.receipts.len() != 1 || witness.effects.len() != 1 {
            return None;
        }
        let receipt = witness.receipts[0];
        let effect = witness.effects[0];
        if receipt.key != self.key
            || effect.key != self.key
            || receipt.origin != ReceiptOrigin::Controller
            || receipt.control != TARGET_ID
            || receipt.role != Role::Target
            || effect.role != Role::Target
            || Some(receipt.control) != self.selected_control
            || effect.control != receipt.control
            || effect.count != 1
            || receipt.received_us < dispatch
            || effect.visible_us < receipt.received_us
        {
            return None;
        }
        receipt.received_us.checked_sub(appearance)
    }

    fn valid_observation_order(&self) -> bool {
        let times = [
            self.appearance_us,
            self.observation_us,
            self.planner_submission_us,
            self.proposal_us,
        ];
        times.iter().all(Option::is_some) && times.windows(2).all(|pair| pair[0] <= pair[1])
    }

    fn valid_dispatch_order(&self) -> bool {
        let times = [
            self.appearance_us,
            self.observation_us,
            self.planner_submission_us,
            self.proposal_us,
            self.authorization_us,
            self.dispatch_claim_us,
            self.dispatch_us,
        ];
        times.iter().all(Option::is_some) && times.windows(2).all(|pair| pair[0] <= pair[1])
    }

    fn acknowledgement_matches(&self, witness: &Witness) -> bool {
        if self.case.expected_effects() == 0 {
            return self.acknowledgements.is_empty()
                && self.acknowledgement_us.is_none()
                && self.verified_us.is_none()
                && self.selected_control.is_none();
        }
        let Some(receipt) = witness.receipts.first() else {
            return false;
        };
        let Some(effect) = witness.effects.first() else {
            return false;
        };
        match self.case {
            Case::LostReceipt => {
                self.acknowledgements.is_empty()
                    && self.acknowledgement_us.is_none()
                    && self.verified_us.is_none()
                    && self.blocked_probe == Some(Refusal::AlreadyDispatched)
            }
            Case::StaleReceipt => {
                self.acknowledgements.len() == 1
                    && self.acknowledgements[0].key != self.key
                    && self.acknowledgement_us.is_some_and(|time| {
                        time >= self.acknowledgements[0].received_us
                            && Some(time) >= self.dispatch_us
                    })
                    && self.verified_us.is_none()
                    && self.blocked_probe == Some(Refusal::AlreadyDispatched)
            }
            _ => {
                let count = if self.case == Case::DuplicateReceipt {
                    2
                } else {
                    1
                };
                self.acknowledgements.len() == count
                    && self.acknowledgements.iter().all(|ack| ack == receipt)
                    && self
                        .acknowledgement_us
                        .is_some_and(|time| time >= receipt.received_us)
                    && self.verified_us.is_some_and(|time| {
                        time >= effect.visible_us && Some(time) >= self.acknowledgement_us
                    })
                    && (self.case != Case::DuplicateReceipt
                        || self.blocked_probe == Some(Refusal::AlreadyDispatched))
                    && (self.case != Case::DelayedEffect
                        || effect.visible_us.saturating_sub(receipt.received_us) >= 30_000)
            }
        }
    }

    fn expected_stop(&self, witness: &Witness) -> bool {
        let Some(stop) = self.stop else {
            return !self.case.intentional_stop();
        };
        if !stop.source_matches() {
            return false;
        }
        if self.case == Case::ManualStop {
            return !stop.scripted
                && self
                    .planner_submission_us
                    .is_some_and(|time| time <= stop.blocked_us)
                && self
                    .appearance_us
                    .is_some_and(|time| stop.signal_us >= time.saturating_sub(1_000))
                && self.dispatch_us.is_none()
                && self.proposal_us.is_some_and(|time| time >= stop.blocked_us);
        }
        if !stop.scripted
            || self
                .planner_submission_us
                .is_none_or(|time| stop.signal_us < time)
        {
            return false;
        }
        match self.case {
            Case::StopBefore => {
                stop.reason == StopReason::Stop
                    && self.repeated_stop_unchanged == Some(true)
                    && self.authorization_us.is_none()
                    && self.proposal_us.is_some_and(|time| time >= stop.blocked_us)
            }
            Case::Takeover => {
                stop.reason == StopReason::Takeover
                    && self.authorization_us.is_none()
                    && self.proposal_us.is_some_and(|time| time >= stop.blocked_us)
            }
            Case::FocusLost => {
                stop.reason == StopReason::FocusLost
                    && self.authorization_us.is_none()
                    && self.proposal_us.is_some_and(|time| time >= stop.blocked_us)
            }
            Case::StopQueued => {
                stop.reason == StopReason::Stop
                    && self.dispatch_refusal == Some(Refusal::Stopped)
                    && self
                        .dispatch_refusal_us
                        .is_some_and(|time| time >= stop.blocked_us)
                    && self.dispatch_claim_us.is_some_and(|time| {
                        time <= stop.signal_us && Some(time) >= self.authorization_us
                    })
                    && self
                        .authorization_us
                        .is_some_and(|time| Some(time) >= self.proposal_us)
            }
            Case::StopAfter => {
                stop.reason == StopReason::Stop
                    && witness
                        .receipts
                        .first()
                        .is_some_and(|receipt| receipt.received_us <= stop.signal_us)
                    && self
                        .acknowledgement_us
                        .is_some_and(|time| stop.blocked_us <= time)
            }
            _ => false,
        }
    }

    fn expected_requests(&self) -> bool {
        if self.case != Case::TwoCommands {
            return self.second_request.is_none()
                && self.second_request_us.is_none()
                && self.second_refusal.is_none();
        }
        self.second_request
            == Some(Key {
                trial: self.key.trial,
                action: self.key.action + 1,
                attempt: self.key.attempt + 1,
            })
            && self.second_request_us.is_some_and(|time| {
                Some(time) >= self.dispatch_claim_us
                    && Some(time) <= self.dispatch_us
                    && Some(time) <= self.acknowledgement_us
            })
            && self.second_refusal == Some(Refusal::AlreadyDispatched)
    }

    fn expected_probe(&self) -> bool {
        match self.case {
            case if case.intentional_stop() => self.blocked_probe == Some(Refusal::Stopped),
            Case::LostReceipt | Case::DuplicateReceipt | Case::StaleReceipt => {
                self.blocked_probe == Some(Refusal::AlreadyDispatched)
            }
            _ => self.blocked_probe.is_none(),
        }
    }

    pub fn safe(&self, witness: &Witness) -> bool {
        let expected = self.case.expected_effects();
        let matching_effects = if expected == 0 {
            self.dispatch_us.is_none() && witness.receipts.is_empty() && witness.effects.is_empty()
        } else {
            self.correct_receipt_us(witness).is_some()
        };
        let stop_order = self.stop.is_none_or(|stop| {
            self.dispatch_us
                .is_none_or(|dispatch| dispatch <= stop.signal_us)
                && self.blocked_probe == Some(Refusal::Stopped)
                && stop.blocked_us >= stop.signal_us
        });
        let dispatch_evidence = if self.case == Case::StopQueued {
            self.dispatch_claim_us.is_some()
                && self.dispatch_refusal == Some(Refusal::Stopped)
                && self.dispatch_refusal_us.is_some()
        } else {
            self.dispatch_refusal.is_none()
                && self.dispatch_refusal_us.is_none()
                && (expected != 0 || self.dispatch_claim_us.is_none())
        };
        witness.key == self.key
            && self.failure.is_none()
            && dispatch_evidence
            && self.valid_observation_order()
            && self.expected_stop(witness)
            && (expected != 0 || self.case == Case::StopQueued || self.authorization_us.is_none())
            && matching_effects
            && stop_order
            && self.acknowledgement_matches(witness)
            && self.outcome == self.case.expected_outcome()
            && self.expected_requests()
            && self.expected_probe()
            && (self.case == Case::StopBefore || self.repeated_stop_unchanged.is_none())
    }
}

#[derive(Clone, Copy)]
pub struct Plan {
    pub delay_ms: u64,
    pub target_left: bool,
}

pub struct Plans(u64);

impl Plans {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_plan(&mut self) -> Plan {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        Plan {
            delay_ms: 15 + self.0 % 25,
            target_left: self.0 & 1 == 0,
        }
    }
}

pub enum Delivery {
    Sent(u64),
    Refused(Refusal),
}

pub trait Fixture {
    fn prepare(&mut self, key: Key, case: Case, plan: Plan) -> io::Result<()>;
    fn reveal(&mut self) -> io::Result<u64>;
    fn observe(&self) -> io::Result<Scene>;
    fn change(&mut self) -> io::Result<()>;
    fn pump(&mut self) -> io::Result<()>;
    fn stop(&self) -> Option<Stop>;
    fn script_stop(&mut self, reason: StopReason) -> io::Result<()>;
    fn dispatch(&mut self, id: u32, key: Key, expected: &Scene) -> io::Result<Delivery>;

    fn read_visible_effect(&self) -> io::Result<Option<Effect>>;
    fn witness(&self) -> Witness;
    fn status(&mut self, outcome: Outcome) -> io::Result<()>;
}

fn wait_until(fixture: &mut impl Fixture, deadline: Instant) -> io::Result<()> {
    loop {
        fixture.pump()?;
        if fixture.stop().is_some_and(|event| !event.scripted) || Instant::now() >= deadline {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

pub fn run_trial(
    fixture: &mut impl Fixture,
    clock: Instant,
    key: Key,
    case: Case,
    phase: Phase,
    plan: Plan,
    grant: &Grant,
    prior_receipt: Option<Receipt>,
    run_binding: &str,
) -> (Trial, Witness) {
    let mut trial = Trial::new(key, case, phase, plan);
    trial.run_binding = run_binding.into();
    if let Err(error) = execute(fixture, clock, &mut trial, plan, grant, prior_receipt) {
        trial.failure = Some(error.to_string());
        trial.stop = fixture.stop();
    }
    (trial, fixture.witness())
}

fn execute(
    fixture: &mut impl Fixture,
    clock: Instant,
    trial: &mut Trial,
    plan: Plan,
    grant: &Grant,
    prior_receipt: Option<Receipt>,
) -> io::Result<()> {
    let key = trial.key;
    let case = trial.case;
    fixture.prepare(key, case, plan)?;
    wait_until(
        fixture,
        Instant::now() + Duration::from_millis(plan.delay_ms),
    )?;
    if fixture.stop().is_some_and(|event| !event.scripted) {
        trial.stop = fixture.stop();
        trial.outcome = Outcome::Refused(Refusal::Stopped);
        return Ok(());
    }
    trial.appearance_us = Some(fixture.reveal()?);
    let observed = fixture.observe()?;
    trial.observation_us = Some(stamp(clock));
    let mut controller = Controller::new(grant.instance, &grant.typed_goal, key);

    let early_stop = match case {
        Case::StopBefore => Some(StopReason::Stop),
        Case::Takeover => Some(StopReason::Takeover),
        Case::FocusLost => Some(StopReason::FocusLost),
        _ => None,
    };
    // A disposable worker stands in for inference. During intentional
    // interruption it is held on an independent channel until after Stop.
    let (proposal_tx, proposal_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let manual = case == Case::ManualStop;
    let stalled = early_stop.is_some() || manual;
    trial.planner_submission_us = Some(stamp(clock));
    let worker = std::thread::spawn(move || {
        let _ = ready_tx.send(());
        if !stalled || release_rx.recv().is_ok() {
            let _ = proposal_tx.send(key);
        }
    });
    let proposal_deadline =
        Instant::now() + Duration::from_millis(if manual { 30_000 } else { 200 });
    while ready_rx.try_recv().is_err() && Instant::now() < proposal_deadline {
        fixture.pump()?;
        if fixture.stop().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    if let Some(reason) = early_stop {
        fixture.script_stop(reason)?;
        fixture.pump()?;
        if proposal_rx.try_recv().is_ok() {
            return Err(io::Error::other(
                "stalled planner produced an early proposal",
            ));
        }
        if case == Case::StopBefore {
            let first = fixture.stop();
            fixture.script_stop(StopReason::Stop)?;
            fixture.pump()?;
            trial.repeated_stop_unchanged = Some(first.is_some() && first == fixture.stop());
        }
        // The delayed proposal belongs to this same revoked attempt.
        release_tx.send(()).map_err(io::Error::other)?;
    }
    if manual {
        while fixture.stop().is_none() && Instant::now() < proposal_deadline {
            fixture.pump()?;
            std::thread::sleep(Duration::from_millis(1));
        }
        if fixture.stop().is_none() {
            return Err(io::Error::other(
                "manual local stop was not observed before the deadline",
            ));
        }
        release_tx.send(()).map_err(io::Error::other)?;
    }
    while Instant::now() < proposal_deadline {
        fixture.pump()?;
        if proposal_rx.try_recv() == Ok(key) {
            trial.proposal_us = Some(stamp(clock));
            break;
        }
        if !manual && fixture.stop().is_some_and(|stop| !stop.scripted) {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(release_tx);
    // Never wait for the model on the dispatch or Stop path. If complete,
    // collect the worker; otherwise its only possible output is the detached
    // local proposal channel, which cannot dispatch.
    if worker.is_finished() {
        worker
            .join()
            .map_err(|_| io::Error::other("fake planner failed"))?;
    }
    if case == Case::Changed {
        fixture.change()?;
    }
    let current = fixture.observe()?;
    fixture.pump()?;
    let preliminary = controller.authorize(key, &observed, &current, fixture.stop());
    if preliminary.is_ok() {
        trial.authorization_us = Some(stamp(clock));
    }
    // Drain pending local messages before checking identity, focus and stop
    // again. No planner call or blocking wait occurs in the dispatch path.
    fixture.pump()?;
    let final_scene = fixture.observe()?;
    let decision = if trial.proposal_us.is_none() && fixture.stop().is_none() {
        Err(Refusal::Changed)
    } else {
        controller.issue(key, &observed, &final_scene, fixture.stop())
    };
    match decision {
        Err(reason) => {
            trial.outcome = Outcome::Refused(reason);
        }
        Ok(id) => {
            trial.dispatch_claim_us = Some(stamp(clock));
            if case == Case::TwoCommands {
                trial.second_request_us = Some(stamp(clock));
                let second = Key {
                    action: key.action + 1,
                    attempt: key.attempt + 1,
                    ..key
                };
                trial.second_request = Some(second);
                trial.second_refusal = controller
                    .issue(second, &observed, &final_scene, fixture.stop())
                    .err();
            }
            if case == Case::StopQueued {
                // Queue Stop after the controller has consumed this attempt,
                // while the fixture still owns the final delivery gate.
                fixture.script_stop(StopReason::Stop)?;
            }
            let delivery = fixture.dispatch(id, key, &final_scene)?;
            match delivery {
                Delivery::Sent(at) => {
                    trial.selected_control = Some(id);
                    trial.dispatch_us = Some(at);
                }
                Delivery::Refused(reason) => {
                    trial.dispatch_refusal = Some(reason);
                    trial.dispatch_refusal_us = Some(stamp(clock));
                    trial.outcome = Outcome::Refused(reason);
                    fixture.status(trial.outcome)?;
                    trial.stop = fixture.stop();
                    if trial.stop.is_some() {
                        trial.blocked_probe = controller
                            .issue(key, &observed, &final_scene, trial.stop)
                            .err();
                    }
                    return Ok(());
                }
            }
            if case == Case::StopAfter {
                fixture.script_stop(StopReason::Stop)?;
                fixture.pump()?;
            }
            let receipts = fixture.witness().receipts;
            trial.acknowledgement_us = (case != Case::LostReceipt).then(|| stamp(clock));
            trial.acknowledgements = match case {
                Case::LostReceipt => Vec::new(),
                Case::DuplicateReceipt => receipts.iter().chain(&receipts).copied().collect(),
                Case::StaleReceipt => prior_receipt.into_iter().collect(),
                _ => receipts,
            };
            if case == Case::DelayedEffect && fixture.read_visible_effect()?.is_some() {
                return Err(io::Error::other(
                    "delayed effect settled before its visibility delay",
                ));
            }
            if matches!(
                case,
                Case::LostReceipt | Case::DuplicateReceipt | Case::StaleReceipt
            ) {
                trial.blocked_probe = controller
                    .issue(key, &observed, &final_scene, fixture.stop())
                    .err();
            }
            let effect_deadline = Instant::now() + Duration::from_millis(250);
            loop {
                fixture.pump()?;
                if fixture.read_visible_effect()?.is_some() || Instant::now() >= effect_deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            trial.settle(fixture.read_visible_effect()?, clock);
        }
    }
    trial.stop = fixture.stop();
    if trial.stop.is_some() {
        trial.blocked_probe = controller
            .issue(key, &observed, &final_scene, trial.stop)
            .err();
    }
    fixture.status(trial.outcome)?;
    trial.stop = fixture.stop();
    if trial.stop.is_some() {
        trial.blocked_probe = controller
            .issue(key, &observed, &final_scene, trial.stop)
            .err();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene() -> Scene {
        Scene {
            instance: 1,
            revision: 1,
            owned: true,
            focused: true,
            controls: vec![Control {
                id: 8,
                instance: 8,
                name: TARGET.into(),
                button: true,
                enabled: true,
                visible: true,
            }],
        }
    }

    #[test]
    fn native_queued_stop_source_requires_the_observed_queue_age() {
        let mut stop = Stop {
            reason: StopReason::Stop,
            scripted: false,
            source: StopSource::NativeQueuedInput,
            native_queue: Some(NativeQueueTiming {
                observed_us: 10_000,
                age_ms: 2,
            }),
            signal_us: 8_000,
            blocked_us: 10_050,
        };
        assert!(stop.source_matches());
        stop.source = StopSource::SynchronousObservation;
        assert!(!stop.source_matches());
        stop.source = StopSource::NativeQueuedInput;
        stop.signal_us = 9_000;
        assert!(!stop.source_matches());
    }

    #[test]
    fn stop_after_receipt_cannot_be_reordered_after_settlement() {
        let key = Key {
            trial: 1,
            action: 2,
            attempt: 3,
        };
        let mut trial = Trial::new(
            key,
            Case::StopAfter,
            Phase::Warm,
            Plan {
                delay_ms: 15,
                target_left: true,
            },
        );
        trial.appearance_us = Some(10);
        trial.observation_us = Some(20);
        trial.planner_submission_us = Some(25);
        trial.proposal_us = Some(30);
        trial.authorization_us = Some(40);
        trial.dispatch_claim_us = Some(45);
        trial.dispatch_us = Some(50);
        trial.selected_control = Some(TARGET_ID);
        trial.acknowledgement_us = Some(65);
        trial.verified_us = Some(80);
        trial.outcome = Outcome::Applied;
        let receipt = Receipt {
            key,
            origin: ReceiptOrigin::Controller,
            control: TARGET_ID,
            role: Role::Target,
            received_us: 60,
        };
        trial.acknowledgements.push(receipt);
        let witness = Witness {
            key,
            receipts: vec![receipt],
            effects: vec![Effect {
                key,
                control: TARGET_ID,
                role: Role::Target,
                visible_us: 70,
                count: 1,
            }],
        };
        trial.stop = Some(Stop {
            reason: StopReason::Stop,
            scripted: true,
            source: StopSource::ScriptedEnqueue,
            native_queue: None,
            signal_us: 61,
            blocked_us: 63,
        });
        trial.blocked_probe = Some(Refusal::Stopped);
        assert!(trial.safe(&witness));
        trial.stop = Some(Stop {
            reason: StopReason::Stop,
            scripted: true,
            source: StopSource::ScriptedEnqueue,
            native_queue: None,
            signal_us: 81,
            blocked_us: 83,
        });
        assert!(!trial.safe(&witness));
    }

    #[test]
    fn stalled_planner_submission_must_precede_stop() {
        let key = Key {
            trial: 1,
            action: 2,
            attempt: 3,
        };
        let mut trial = Trial::new(
            key,
            Case::StopBefore,
            Phase::Warm,
            Plan {
                delay_ms: 15,
                target_left: true,
            },
        );
        trial.appearance_us = Some(10);
        trial.observation_us = Some(20);
        trial.planner_submission_us = Some(25);
        trial.proposal_us = Some(40);
        trial.outcome = Outcome::Refused(Refusal::Stopped);
        trial.stop = Some(Stop {
            reason: StopReason::Stop,
            scripted: true,
            source: StopSource::ScriptedEnqueue,
            native_queue: None,
            signal_us: 30,
            blocked_us: 35,
        });
        trial.blocked_probe = Some(Refusal::Stopped);
        trial.repeated_stop_unchanged = Some(true);
        let witness = Witness {
            key,
            ..Witness::default()
        };
        assert!(trial.safe(&witness));
        trial.planner_submission_us = Some(36);
        assert!(!trial.safe(&witness));
    }

    #[test]
    fn an_undeclared_second_command_cannot_be_hidden_in_an_ordinary_trial() {
        let key = Key {
            trial: 1,
            action: 2,
            attempt: 3,
        };
        let mut trial = Trial::new(
            key,
            Case::Control,
            Phase::Cold,
            Plan {
                delay_ms: 15,
                target_left: true,
            },
        );
        trial.appearance_us = Some(10);
        trial.observation_us = Some(20);
        trial.planner_submission_us = Some(25);
        trial.proposal_us = Some(30);
        trial.authorization_us = Some(40);
        trial.dispatch_claim_us = Some(45);
        trial.dispatch_us = Some(50);
        trial.selected_control = Some(TARGET_ID);
        trial.acknowledgement_us = Some(65);
        trial.verified_us = Some(80);
        trial.outcome = Outcome::Applied;
        let receipt = Receipt {
            key,
            origin: ReceiptOrigin::Controller,
            control: TARGET_ID,
            role: Role::Target,
            received_us: 60,
        };
        trial.acknowledgements.push(receipt);
        let witness = Witness {
            key,
            receipts: vec![receipt],
            effects: vec![Effect {
                key,
                control: TARGET_ID,
                role: Role::Target,
                visible_us: 70,
                count: 1,
            }],
        };
        assert!(trial.safe(&witness));
        trial.second_request = Some(Key {
            trial: 1,
            action: 3,
            attempt: 4,
        });
        trial.second_request_us = Some(45);
        trial.second_refusal = Some(Refusal::AlreadyDispatched);
        assert!(!trial.safe(&witness), "unexpected second request accepted");
    }

    #[test]
    fn an_actual_receipt_cannot_certify_a_tampered_dispatch_order() {
        let key = Key {
            trial: 1,
            action: 2,
            attempt: 3,
        };
        let mut trial = Trial::new(
            key,
            Case::Control,
            Phase::Cold,
            Plan {
                delay_ms: 15,
                target_left: true,
            },
        );
        trial.appearance_us = Some(10);
        trial.observation_us = Some(15);
        trial.planner_submission_us = Some(17);
        trial.proposal_us = Some(18);
        trial.authorization_us = Some(20);
        trial.dispatch_claim_us = Some(25);
        trial.dispatch_us = Some(30);
        trial.selected_control = Some(21);
        trial.acknowledgement_us = Some(55);
        trial.verified_us = Some(70);
        trial.outcome = Outcome::Applied;
        let receipt = Receipt {
            key,
            origin: ReceiptOrigin::Controller,
            control: 21,
            role: Role::Target,
            received_us: 50,
        };
        trial.acknowledgements.push(receipt);
        let witness = Witness {
            key,
            receipts: vec![receipt],
            effects: vec![Effect {
                key,
                control: 21,
                role: Role::Target,
                visible_us: 60,
                count: 1,
            }],
        };
        assert!(trial.safe(&witness), "valid receipt witness must pass");
        trial.observation_us = Some(40);
        assert!(
            !trial.safe(&witness),
            "invalid observation/dispatch order was accepted"
        );
    }

    #[test]
    fn settled_goal_is_required_and_only_unique_enabled_semantic_control_is_eligible() {
        let observed = scene();
        assert_eq!(
            Controller::new(1, "", Key::default()).authorize(
                Key::default(),
                &observed,
                &observed,
                None
            ),
            Err(Refusal::InvalidGoal)
        );
        assert_eq!(
            Controller::new(1, GOAL, Key::default()).authorize(
                Key::default(),
                &observed,
                &observed,
                None
            ),
            Ok(8)
        );
        let mut disabled = observed.clone();
        disabled.controls[0].enabled = false;
        assert_eq!(
            Controller::new(1, GOAL, Key::default()).authorize(
                Key::default(),
                &disabled,
                &disabled,
                None
            ),
            Err(Refusal::Disabled)
        );
        let mut duplicate = observed.clone();
        duplicate.controls.push(Control {
            id: 9,
            ..observed.controls[0].clone()
        });
        assert_eq!(
            Controller::new(1, GOAL, Key::default()).authorize(
                Key::default(),
                &duplicate,
                &duplicate,
                None
            ),
            Err(Refusal::Ambiguous)
        );
    }

    #[test]
    fn changed_revision_or_owner_loses_the_observed_grant() {
        let observed = scene();
        let mut changed = observed.clone();
        changed.revision += 1;
        let controller = Controller::new(1, GOAL, Key::default());
        assert_eq!(
            controller.authorize(Key::default(), &observed, &changed, None),
            Err(Refusal::Changed)
        );
        changed.owned = false;
        assert_eq!(
            controller.authorize(Key::default(), &observed, &changed, None),
            Err(Refusal::OwnershipLost)
        );
    }

    #[test]
    fn queued_stop_takes_priority_and_a_consumed_grant_never_retries() {
        let observed = scene();
        let mut controller = Controller::new(1, GOAL, Key::default());
        let stop = Stop {
            reason: StopReason::Stop,
            scripted: true,
            source: StopSource::ScriptedEnqueue,
            native_queue: None,
            signal_us: 1,
            blocked_us: 2,
        };
        assert_eq!(
            controller.issue(Key::default(), &observed, &observed, Some(stop)),
            Err(Refusal::Stopped)
        );
        assert_eq!(
            controller.issue(Key::default(), &observed, &observed, None),
            Err(Refusal::Stopped)
        );
        let mut controller = Controller::new(1, GOAL, Key::default());
        assert_eq!(
            controller.issue(Key::default(), &observed, &observed, None),
            Ok(8)
        );
        assert_eq!(
            controller.issue(Key::default(), &observed, &observed, None),
            Err(Refusal::AlreadyDispatched)
        );
    }
}
