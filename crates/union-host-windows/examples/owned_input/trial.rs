use serde::Serialize;
use union_core::{
    lease::{HeldInput, Key, MouseButton},
    session::{ClientOpening, ClientUpdate, HostAction, HostSession, InputEvent},
    wire::{CAP_INPUT, Control, Header, Kind, MAX_CONTROL_BODY, encode_control},
};

pub const SHIFT: HeldInput = HeldInput::Key(Key {
    scan: 0x2a,
    extended: false,
});
pub const LETTER: HeldInput = HeldInput::Key(Key {
    scan: 0x1e,
    extended: false,
});
pub const LEFT: HeldInput = HeldInput::Button(MouseButton::Left);
pub const RIGHT: HeldInput = HeldInput::Button(MouseButton::Right);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Fault {
    Authority,
    Deadline,
    Desktop,
    Ownership,
    Takeover,
    Insertion,
    Receipt,
    Cleanup,
}

pub trait Target {
    fn elapsed_ms(&self) -> u64;
    fn retire(&mut self);
    fn insert(&mut self, event: InputEvent, held: &[HeldInput]) -> Result<u32, Fault>;
    fn witness(&mut self, event: InputEvent) -> Result<(), Fault>;
}

#[derive(Default, Debug, Serialize)]
pub struct Report {
    pub inserted: u32,
    pub witnessed: u32,
    pub retired: bool,
    pub cleanup_witnessed: u32,
    pub unresolved: usize,
    pub unconfirmed_ups: u32,
    pub uncertain: bool,
    pub failure: Option<Fault>,
    pub cleanup_failure: Option<Fault>,
}

fn header(body: Control, generation: u64, sequence: u64) -> Result<Header, Fault> {
    let mut buffer = [0; MAX_CONTROL_BODY];
    let len = encode_control(&body, &mut buffer)
        .map_err(|_| Fault::Authority)?
        .len();
    Header::new(Kind::Control, generation, sequence, len as u32).map_err(|_| Fault::Authority)
}

// Fixed client-space positions, deliberately well inside the blank test
// window. The last Shift up must originate from the retired owner's ledger.
const SCRIPT: [InputEvent; 10] = [
    InputEvent::Pointer { x: 120, y: 90 },
    InputEvent::Down(LEFT),
    InputEvent::Pointer { x: 220, y: 130 },
    InputEvent::Up(LEFT),
    InputEvent::Down(RIGHT),
    InputEvent::Up(RIGHT),
    InputEvent::Wheel { dx: 0, dy: -120 },
    InputEvent::Down(SHIFT),
    InputEvent::Down(LETTER),
    InputEvent::Up(LETTER),
];

impl Report {
    pub fn passed(&self) -> bool {
        self.failure.is_none()
            && self.cleanup_failure.is_none()
            && !self.uncertain
            && self.retired
            && self.unresolved == 0
            && self.unconfirmed_ups == 0
            && self.cleanup_witnessed == 1
            && self.inserted == SCRIPT.len() as u32 + 1
            && self.witnessed == self.inserted
    }

    fn submit(
        &mut self,
        target: &mut impl Target,
        event: InputEvent,
        held: &mut Vec<HeldInput>,
    ) -> Result<(), Fault> {
        // Never replay a failed up. With one INPUT per call there is no
        // ambiguous partially accepted multi-record prefix to reconstruct.
        match target.insert(event, held)? {
            1 => self.inserted += 1,
            0 => return Err(Fault::Insertion),
            _ => {
                self.uncertain = true;
                return Err(Fault::Insertion);
            }
        }
        match event {
            InputEvent::Down(input) => held.push(input),
            InputEvent::Up(input) => {
                let Some(index) = held.iter().position(|&key| key == input) else {
                    self.uncertain = true;
                    return Err(Fault::Cleanup);
                };
                held.remove(index);
                self.unconfirmed_ups += 1;
            }
            _ => (),
        }
        Ok(())
    }
}

pub fn exercise(target: &mut impl Target) -> Report {
    let mut report = Report::default();
    if let Err(error) = run(target, &mut report) {
        report.failure = Some(error);
    }
    report
}

fn run(target: &mut impl Target, report: &mut Report) -> Result<(), Fault> {
    // No external identity or wire input: one disposable client/host pair.
    let mut host = HostSession::new([1; 16], [2; 16], CAP_INPUT).map_err(|_| Fault::Authority)?;
    let opening = ClientOpening::new([2; 16], [1; 16], CAP_INPUT).map_err(|_| Fault::Authority)?;
    let open = opening.open();
    let admission = host
        .admit(&header(open, 0, 0)?, open, [3; 16])
        .map_err(|_| Fault::Authority)?;
    let token = admission.token;
    let mut held = Vec::with_capacity(2);
    let mut failed_up = None;
    let attempt = (|| {
        let mut client = opening
            .accept(&header(admission.welcome, 1, 0)?, admission.welcome)
            .map_err(|_| Fault::Authority)?;
        let request = client.enter_focus().map_err(|_| Fault::Authority)?;
        let HostAction::Acquire(pending) = host
            .receive(token, &header(request, 1, 1)?, request, 0)
            .map_err(|_| Fault::Authority)?
        else {
            return Err(Fault::Authority);
        };
        let ack = host.grant(pending, 0).map_err(|_| Fault::Authority)?;
        if client.receive(&header(ack, 1, 1)?, ack) != Ok(ClientUpdate::Acquired) {
            return Err(Fault::Authority);
        }
        let scope = client.input_scope().ok_or(Fault::Authority)?;
        for (index, event) in SCRIPT.into_iter().enumerate() {
            let body = client
                .input_message(&scope, event)
                .map_err(|_| Fault::Authority)?;
            let HostAction::Input(permit) = host
                .receive(
                    token,
                    &header(body, 1, index as u64 + 2)?,
                    body,
                    target.elapsed_ms(),
                )
                .map_err(|_| Fault::Authority)?
            else {
                return Err(Fault::Authority);
            };
            if permit.event() != event {
                return Err(Fault::Authority);
            }
            if let Err(error) = report.submit(target, event, &mut held) {
                if error == Fault::Insertion
                    && let InputEvent::Up(input) = event
                {
                    failed_up = Some(input);
                }
                return Err(error);
            }
            permit.record_injected().map_err(|_| Fault::Authority)?;
            target.witness(event)?;
            if matches!(event, InputEvent::Up(_)) {
                report.unconfirmed_ups -= 1;
            }
            report.witnessed += 1;
        }
        Ok(())
    })();
    report.unresolved = held.len() + report.unconfirmed_ups as usize;
    let debt = host.disconnect(token).map_err(|_| Fault::Cleanup)?;
    report.retired = host.info(token).is_err();
    target.retire();
    if debt.len() != held.len() || !held.iter().all(|key| debt.contains(key)) || !report.retired {
        report.cleanup_failure = Some(Fault::Cleanup);
    } else if let Err(reason @ (Fault::Desktop | Fault::Ownership | Fault::Takeover)) = attempt {
        // This is sticky across retirement, even if the competing input
        // was already dequeued or focus returned to the original HWND.
        if !held.is_empty() {
            report.cleanup_failure = Some(reason);
        }
    } else if !report.uncertain {
        // Reverse press order. A refused release stays in the overlap ledger,
        // but cannot suppress a different, still safe modifier release.
        for index in (0..held.len()).rev() {
            let input = held[index];
            if failed_up == Some(input) {
                report.cleanup_failure = Some(Fault::Cleanup);
                continue;
            }
            let up = InputEvent::Up(input);
            if let Err(error) = report
                .submit(target, up, &mut held)
                .and_then(|()| target.witness(up))
            {
                report.cleanup_failure = Some(error);
                // A single receipt can time out before the absolute cleanup
                // cutoff. The next distinct up must pass the full guard again.
                if !report.uncertain
                    && matches!(error, Fault::Insertion | Fault::Receipt | Fault::Deadline)
                {
                    continue;
                }
                break;
            }
            report.witnessed += 1;
            report.unconfirmed_ups -= 1;
            report.cleanup_witnessed += 1;
        }
    }
    report.unresolved = held.len() + report.unconfirmed_ups as usize;
    attempt
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct Window {
        effects: Vec<InputEvent>,
        veto: Option<(usize, Fault)>,
        miss: Option<usize>,
        timeout: Option<usize>,
        partial: Option<usize>,
        expired: bool,
        zero: Option<usize>,
        cutoff: Option<usize>,
        retired: bool,
    }
    impl Target for Window {
        fn retire(&mut self) {
            self.retired = true;
        }
        fn elapsed_ms(&self) -> u64 {
            if self.expired { 1000 } else { 0 }
        }
        fn insert(&mut self, event: InputEvent, _: &[HeldInput]) -> Result<u32, Fault> {
            if let Some((index, reason)) = self.veto
                && index == self.effects.len()
            {
                self.veto = None;
                return Err(reason);
            }
            if self.cutoff == Some(self.effects.len()) && !self.retired {
                return Err(Fault::Deadline);
            }
            if self.zero == Some(self.effects.len()) {
                self.zero = None;
                return Ok(0);
            }
            self.effects.push(event);
            Ok(if self.partial == Some(self.effects.len()) {
                2
            } else {
                1
            })
        }
        fn witness(&mut self, _: InputEvent) -> Result<(), Fault> {
            if self.cutoff == Some(self.effects.len()) && self.effects.len() == 2 {
                self.expired = true;
            }
            if self.timeout == Some(self.effects.len()) {
                return Err(Fault::Deadline);
            }
            if self.miss == Some(self.effects.len()) {
                Err(Fault::Receipt)
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn retirement_releases_only_the_remaining_modifier() {
        let mut target = Window::default();
        let report = exercise(&mut target);
        assert!(report.passed(), "{report:?}");
        assert_eq!(target.effects.last(), Some(&InputEvent::Up(SHIFT)));
        assert_eq!(report.cleanup_witnessed, 1);
        assert_eq!(report.unresolved, 0);
        assert!(target.effects.windows(3).any(|w| matches!(
            w,
            [
                InputEvent::Down(LEFT),
                InputEvent::Pointer { .. },
                InputEvent::Up(LEFT)
            ]
        )));
    }
    #[test]
    fn lost_receipt_never_erases_native_debt_or_authorizes_more_input() {
        let mut target = Window {
            miss: Some(2),
            ..Default::default()
        };
        let report = exercise(&mut target);
        assert_eq!(report.failure, Some(Fault::Receipt));
        assert_eq!(target.effects.last(), Some(&InputEvent::Up(LEFT)));
        assert_eq!(report.cleanup_witnessed, 1);
        assert!(!report.passed());
    }
    #[test]
    fn takeover_blocks_new_edges_and_keeps_unsettled_release_visible() {
        for reason in [Fault::Takeover, Fault::Ownership, Fault::Desktop] {
            let mut target = Window {
                veto: Some((2, reason)),
                ..Default::default()
            };
            let report = exercise(&mut target);
            assert_eq!(report.failure, Some(reason));
            assert_eq!(report.cleanup_failure, Some(reason));
            assert_eq!(report.unresolved, 1);
            assert_eq!(target.effects.last(), Some(&InputEvent::Down(LEFT)));
        }
    }
    #[test]
    fn refused_up_is_never_retried_or_reported_as_released() {
        let mut target = Window {
            zero: Some(3),
            ..Default::default()
        };
        let report = exercise(&mut target);
        assert_eq!(report.failure, Some(Fault::Insertion));
        assert_eq!(report.cleanup_failure, Some(Fault::Cleanup));
        assert_eq!(target.effects.len(), 3);
        assert_eq!(report.unresolved, 1);
        assert!(!report.passed());
    }

    #[test]
    fn unwitnessed_up_is_never_replayed_or_counted_as_delivery() {
        for miss in [4, 11] {
            let mut target = Window {
                miss: Some(miss),
                ..Default::default()
            };
            let report = exercise(&mut target);
            assert_eq!(report.unconfirmed_ups, 1);
            assert_eq!(report.unresolved, 1);
            assert_eq!(target.effects.len(), miss);
            assert!(!report.passed());
        }
    }

    #[test]
    fn ambiguous_count_is_terminal_without_replaying_a_prefix() {
        let mut target = Window {
            partial: Some(2),
            ..Default::default()
        };
        let report = exercise(&mut target);
        assert!(report.uncertain && !report.passed());
        assert_eq!(target.effects.len(), 2);
    }
    #[test]
    fn expiry_after_down_and_before_up_only_permits_retired_cleanup() {
        for cutoff in [2, 3] {
            let mut target = Window {
                cutoff: Some(cutoff),
                ..Default::default()
            };
            let report = exercise(&mut target);
            assert_eq!(target.effects.last(), Some(&InputEvent::Up(LEFT)));
            assert_eq!(report.unresolved, 0);
            assert_eq!(report.cleanup_witnessed, 1);
            assert!(report.retired && !report.passed());
        }
    }

    #[test]
    fn letter_up_refusal_preserves_debt_but_still_releases_shift_once() {
        for miss in [None, Some(9)] {
            let mut target = Window {
                zero: Some(9),
                miss,
                ..Default::default()
            };
            let report = exercise(&mut target);
            assert!(!report.passed());
            assert_eq!(report.unresolved, 1);
            assert_eq!(report.cleanup_witnessed, 1);
            assert_eq!(
                &target.effects[8..],
                &[InputEvent::Down(LETTER), InputEvent::Up(SHIFT)]
            );
        }
    }

    #[test]
    fn cleanup_receipt_timeout_keeps_letter_unconfirmed_and_releases_shift() {
        let mut target = Window {
            miss: Some(9),
            timeout: Some(10),
            ..Default::default()
        };
        let report = exercise(&mut target);
        assert_eq!(report.failure, Some(Fault::Receipt));
        assert_eq!(report.cleanup_failure, Some(Fault::Deadline));
        assert_eq!(report.unconfirmed_ups, 1);
        assert_eq!(report.unresolved, 1);
        assert_eq!(report.cleanup_witnessed, 1);
        assert_eq!(
            &target.effects[9..],
            &[InputEvent::Up(LETTER), InputEvent::Up(SHIFT)]
        );
    }

    #[test]
    fn zero_inserted_down_creates_no_release_obligation() {
        let mut target = Window {
            zero: Some(1),
            ..Default::default()
        };
        let report = exercise(&mut target);
        assert_eq!(report.failure, Some(Fault::Insertion));
        assert_eq!(report.unresolved, 0);
        assert_eq!(target.effects, [InputEvent::Pointer { x: 120, y: 90 }]);
    }

    #[test]
    fn expired_authority_never_starts_a_native_effect() {
        let mut target = Window {
            expired: true,
            ..Default::default()
        };
        let report = exercise(&mut target);
        assert!(!report.passed());
        assert!(target.effects.is_empty());
    }
}
