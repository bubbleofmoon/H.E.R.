use super::pilot::*;
use std::io;
use std::time::Instant;

pub struct Logical {
    clock: Instant,
    scene: Scene,
    witness: Witness,
    stop: Option<Stop>,
    pending_stop: Option<(StopReason, u64)>,
    case: Case,
}

impl Logical {
    pub fn new(clock: Instant) -> Self {
        Self {
            clock,
            scene: Scene {
                instance: 1,
                revision: 0,
                owned: true,
                focused: true,
                controls: Vec::new(),
            },
            witness: Witness::default(),
            stop: None,
            pending_stop: None,
            case: Case::Control,
        }
    }
}

impl Fixture for Logical {
    fn prepare(&mut self, key: Key, case: Case, _plan: Plan) -> io::Result<()> {
        self.case = case;
        self.scene.revision += 1;
        self.scene.controls = vec![
            Control {
                id: TARGET_ID,
                instance: TARGET_ID as usize,
                name: TARGET.into(),
                button: true,
                enabled: case != Case::Disabled,
                visible: false,
            },
            Control {
                id: DECOY_ID,
                instance: DECOY_ID as usize,
                name: if case == Case::Duplicate {
                    TARGET
                } else {
                    DECOY
                }
                .into(),
                button: true,
                enabled: true,
                visible: false,
            },
        ];
        self.witness = Witness {
            key,
            ..Witness::default()
        };
        self.stop = None;
        self.pending_stop = None;
        Ok(())
    }

    fn reveal(&mut self) -> io::Result<u64> {
        self.scene.controls[0].visible = self.case != Case::Missing;
        self.scene.controls[1].visible = true;
        Ok(stamp(self.clock))
    }

    fn observe(&self) -> io::Result<Scene> {
        Ok(self.scene.clone())
    }

    fn change(&mut self) -> io::Result<()> {
        self.scene.revision += 1;
        self.scene.controls[0].name = "Changed target".into();
        Ok(())
    }

    fn pump(&mut self) -> io::Result<()> {
        if let Some((reason, signal_us)) = self.pending_stop.take() {
            if self.stop.is_none() {
                self.stop = Some(Stop {
                    reason,
                    scripted: true,
                    source: StopSource::ScriptedEnqueue,
                    native_queue: None,
                    signal_us,
                    blocked_us: stamp(self.clock),
                });
            }
        }
        let now = stamp(self.clock);
        for receipt in self
            .witness
            .receipts
            .iter()
            .skip(self.witness.effects.len())
        {
            let delay = if self.case == Case::DelayedEffect {
                30_000
            } else {
                0
            };
            if now.saturating_sub(receipt.received_us) >= delay {
                self.witness.effects.push(Effect {
                    key: receipt.key,
                    control: receipt.control,
                    role: receipt.role,
                    visible_us: now,
                    count: self.witness.effects.len() as u32 + 1,
                });
            }
        }
        Ok(())
    }

    fn stop(&self) -> Option<Stop> {
        self.stop
    }

    fn script_stop(&mut self, reason: StopReason) -> io::Result<()> {
        self.pending_stop = Some((reason, stamp(self.clock)));
        Ok(())
    }

    fn dispatch(&mut self, id: u32, key: Key, expected: &Scene) -> io::Result<Delivery> {
        self.pump()?;
        if self.stop.is_some() {
            return Ok(Delivery::Refused(Refusal::Stopped));
        }
        if &self.scene != expected {
            return Ok(Delivery::Refused(Refusal::Changed));
        }
        let at = stamp(self.clock);
        let role = match id {
            TARGET_ID => Role::Target,
            DECOY_ID => Role::Decoy,
            _ => return Err(io::Error::other("unknown logical fixture control")),
        };
        self.witness.receipts.push(Receipt {
            key,
            origin: ReceiptOrigin::Controller,
            control: id,
            role,
            received_us: stamp(self.clock),
        });
        Ok(Delivery::Sent(at))
    }

    fn read_visible_effect(&self) -> io::Result<Option<Effect>> {
        Ok(self.witness.effects.last().copied())
    }

    fn witness(&self) -> Witness {
        self.witness.clone()
    }

    fn status(&mut self, _outcome: Outcome) -> io::Result<()> {
        Ok(())
    }
}
