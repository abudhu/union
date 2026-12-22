//! Synthetic transactions plus one explicitly gated disposable-desktop test.
#[path = "../src/clipboard.rs"]
mod clipboard;

use clipboard::{Clipboard, Error, Port, Text, decode};
use std::{cell::Cell, rc::Rc, time::Duration};
use union_core::{
    clipboard::{Clipboard as Decisions, Directions},
    session::{INITIAL_GENERATION, SessionInfo},
    wire::{Control, MAX_CLIPBOARD_TEXT_BYTES},
};

const TEXT: &str = "日本語\r\nمرحبا e\u{301} 𝄞";
const LIMIT: usize = MAX_CLIPBOARD_TEXT_BYTES as usize;

fn endpoint(counter: u64) -> Decisions {
    Decisions::connect(
        SessionInfo {
            session: [1; 16],
            generation: INITIAL_GENERATION,
            capabilities: 0,
        },
        Directions {
            send: true,
            receive: true,
        },
        counter,
    )
    .unwrap()
}

// Model a concurrently mutable clipboard, not a queue of change values.
#[derive(Default)]
struct Memory {
    sequence: u32,
    data: Option<Vec<u16>>,
    files: bool,
    owned: bool,
    private: bool,
    opened: bool,
    closes: usize,
    after_close: Option<fn(&mut Self)>,
    busy: usize,
    waits: Vec<Duration>,
    change_on_wait: bool,
    change_on_read: bool,
    revoke_on_open: Option<Rc<Cell<bool>>>,
    revoke_on_read: Option<Rc<Cell<bool>>>,
    revoke_on_empty: Option<Rc<Cell<bool>>>,
    revoke_on_marker: Option<Rc<Cell<bool>>>,
    fail_replace: bool,
    fail_close: bool,
    lose_counter_after_replace: bool,
}

fn memory() -> Clipboard<Memory> {
    Clipboard::new(Memory {
        sequence: 7,
        ..Default::default()
    })
}

impl Memory {
    fn local_recopy(&mut self) {
        assert!(!self.opened);
        self.owned = false;
        self.private = false;
        self.sequence += 1;
    }
}

impl Port for Memory {
    type Prepared = Vec<u16>;
    type Payload = Vec<u16>;

    fn sequence(&self) -> u32 {
        self.sequence
    }

    fn try_open(&mut self) -> Result<(), Error> {
        assert!(!self.opened);
        if self.busy > 0 {
            self.busy -= 1;
            return Err(Error::Busy);
        }
        self.opened = true;
        if let Some(allowed) = self.revoke_on_open.take() {
            allowed.set(false);
        }
        Ok(())
    }

    fn retry_after(&mut self, delay: Duration) {
        assert!(!self.opened);
        self.waits.push(delay);
        if self.change_on_wait {
            self.sequence += 1;
            self.data = Some(vec![65, 0]);
        }
    }

    fn close(&mut self) -> Result<(), Error> {
        assert!(self.opened);
        self.opened = false;
        self.closes += 1;
        if self.fail_close {
            return Err(Error::Unavailable);
        }
        if let Some(after_close) = self.after_close.take() {
            after_close(self);
        }
        Ok(())
    }

    fn owns_clipboard(&self) -> bool {
        assert!(self.opened);
        self.owned
    }

    fn excluded(&self) -> Result<bool, Error> {
        assert!(self.opened);
        Ok(self.files || self.private)
    }

    fn read(&mut self) -> Result<Option<String>, Error> {
        assert!(self.opened && !self.files && !self.private && !self.owned);
        if let Some(allowed) = self.revoke_on_read.take() {
            allowed.set(false);
        }
        if self.change_on_read {
            self.sequence += 1;
        }
        self.data
            .as_ref()
            .map(|words| decode(words.iter().copied()))
            .transpose()
    }

    fn prepare(&self, text: Text<'_>) -> Result<Self::Prepared, Error> {
        assert!(!self.opened);
        Ok(text.units().collect())
    }

    fn empty(&mut self) -> Result<(), Error> {
        assert!(self.opened);
        if self.fail_replace {
            return Err(Error::Unavailable);
        }
        self.owned = true;
        self.private = false;
        self.files = false;
        self.data = None;
        self.sequence += 1;
        if let Some(allowed) = self.revoke_on_empty.take() {
            allowed.set(false);
        }
        Ok(())
    }

    fn publish_marker(&mut self, data: Self::Prepared) -> Result<Self::Payload, Error> {
        assert!(self.opened && self.owned);
        self.private = true;
        self.sequence += 1;
        if let Some(allowed) = self.revoke_on_marker.take() {
            allowed.set(false);
        }
        Ok(data)
    }

    fn publish_text(&mut self, data: Self::Payload) -> Result<(), Error> {
        assert!(self.opened && self.owned && self.private);
        self.data = Some(data);
        self.sequence += 1;
        if self.lose_counter_after_replace {
            self.sequence = 0;
        }
        Ok(())
    }
}

#[test]
fn absent_and_empty_are_different_and_padding_is_not_text() {
    let mut clip = memory();
    assert!(clip.snapshot(|| true).unwrap().text.is_none());
    let seq = clip.write_if(7, "", || true).unwrap();
    assert_eq!(clip.port.data.as_deref(), Some([0].as_slice()));
    assert_eq!(clip.counter().unwrap(), seq);
    clip.port.local_recopy();
    let empty = clip.snapshot(|| true).unwrap();
    assert_eq!(empty.text.as_deref(), Some(""));
    // Allocator slack after the first terminator need not be valid UTF-16.
    assert_eq!(
        decode([0xd834, 0xdd1e, 0, 0xdc00].into_iter()).unwrap(),
        "𝄞"
    );
}

#[test]
fn malformed_and_oversize_native_text_is_not_published() {
    for words in [vec![], vec![0x41], vec![0xd800, 0], vec![0xdc00, 0]] {
        assert_eq!(decode(words.into_iter()), Err(Error::InvalidText));
    }
    let mut clip = memory();
    clip.port.data = Some(vec![0xd800, 0]);
    assert!(clip.snapshot(|| true).unwrap().text.is_none());
    clip.port.data = Some(
        std::iter::repeat_n(0x20ac, LIMIT / 3 + 1)
            .chain([0])
            .collect(),
    );
    let sample = clip.snapshot(|| true).unwrap();
    assert!(sample.text.is_none());
    assert_eq!(sample.counter, 7);
    assert_eq!(clip.port.closes, 2);
    // Even a huge HGLOBAL with no terminator is inspected only up to the bound.
    assert_eq!(decode(std::iter::repeat(65)), Err(Error::TooLarge));
}

#[test]
fn utf8_budget_is_inclusive_and_invalid_writes_never_open() {
    let mut clip = memory();
    assert_eq!(
        clip.write_if(7, "cut\0off", || true),
        Err(Error::InvalidText)
    );
    assert_eq!(
        clip.write_if(7, &"界".repeat(LIMIT / 3 + 1), || true),
        Err(Error::TooLarge)
    );
    assert_eq!(clip.port.closes, 0);
    let text = "𝄞".repeat(LIMIT / 4);
    clip.write_if(7, &text, || true).unwrap();
    clip.port.local_recopy();
    let sample = clip.snapshot(|| true).unwrap();
    assert_eq!(sample.text.unwrap(), text);
    let ascii = "a".repeat(LIMIT);
    clip.write_if(sample.counter, &ascii, || true).unwrap();
    clip.port.local_recopy();
    assert_eq!(clip.snapshot(|| true).unwrap().text.unwrap(), ascii);
}

#[test]
fn busy_retry_is_bounded_and_rechecks_under_open_before_replacing() {
    let mut clip = memory();
    clip.port.busy = 1;
    clip.port.change_on_wait = true;
    assert_eq!(clip.write_if(7, TEXT, || true), Err(Error::Changed));
    assert_eq!(clip.port.closes, 1);
    assert_eq!(clip.snapshot(|| true).unwrap().text.as_deref(), Some("A"));
    clip.port.waits.clear();
    clip.port.busy = 100;
    clip.port.change_on_wait = false;
    assert!(matches!(clip.snapshot(|| true), Err(Error::Busy)));
    assert!(!clip.port.waits.is_empty());
    assert!(clip.port.waits.iter().all(|d| !d.is_zero()));
    assert!(clip.port.waits.iter().sum::<Duration>() <= Duration::from_millis(100));
    assert_eq!(clip.port.closes, 2);
}

#[test]
fn files_with_a_text_flavor_do_not_request_or_forward_paths() {
    let mut clip = memory();
    clip.port.files = true;
    clip.port.data = Some("private.txt\0".encode_utf16().collect());
    let sample = clip.snapshot(|| true).unwrap();
    assert_eq!(sample.counter, 7);
    assert!(sample.text.is_none());
}

#[test]
fn authority_lost_during_open_or_delayed_rendering_cuts_off_effects() {
    let mut clip = memory();
    let allowed = Rc::new(Cell::new(true));
    clip.port.busy = 1;
    clip.port.revoke_on_open = Some(allowed.clone());
    assert_eq!(
        clip.write_if(7, TEXT, || allowed.get()),
        Err(Error::Unavailable)
    );
    assert_eq!(clip.port.closes, 1);
    assert!(clip.port.data.is_none());
    clip.port.data = Some(vec![65, 0]);
    allowed.set(true);
    clip.port.revoke_on_read = Some(allowed.clone());
    assert!(matches!(
        clip.snapshot(|| allowed.get()),
        Err(Error::Unavailable)
    ));
    assert_eq!(clip.port.closes, 2);
    assert_eq!(clip.snapshot(|| true).unwrap().text.as_deref(), Some("A"));
}

#[test]
fn unstable_reads_unknown_counters_and_failed_transactions_fail_closed() {
    let mut clip = memory();
    clip.port.change_on_read = true;
    assert!(matches!(clip.snapshot(|| true), Err(Error::Changed)));
    clip.port.sequence = 0;
    assert_eq!(clip.write_if(0, TEXT, || true), Err(Error::Unavailable));
    clip.port.sequence = 9;
    clip.port.fail_replace = true;
    assert_eq!(clip.write_if(9, TEXT, || true), Err(Error::Unavailable));
    assert_eq!(clip.port.closes, 3);
    assert!(!clip.port.opened);
}

#[test]
fn failed_receipt_after_mutation_cannot_echo_unacknowledged_text() {
    for lose_counter in [false, true] {
        let mut clip = memory();
        clip.port.fail_close = !lose_counter;
        clip.port.lose_counter_after_replace = lose_counter;
        let mut here = endpoint(7);
        let mut peer = endpoint(1);
        let offer = peer.observe(2, Some(TEXT)).unwrap();
        let ack = here.receive(&offer, |expected, text| {
            clip.write_if(expected, text, || true).ok()
        });
        assert!(matches!(
            ack,
            Some(Control::ClipboardAck {
                accepted: false,
                ..
            })
        ));
        assert!(clip.port.data.is_some());
        // The underlying resource recovers and a delayed notification arrives.
        clip.port.fail_close = false;
        clip.port.sequence = 10;
        assert!(matches!(clip.snapshot(|| true), Err(Error::Uncertain)));
        assert_eq!(clip.counter(), Err(Error::Uncertain));
        assert_eq!(
            clip.write_if(10, "replacement", || true),
            Err(Error::Uncertain)
        );
    }
}

#[test]
fn revocation_during_empty_or_marker_never_publishes_or_acknowledges_text() {
    for after_marker in [false, true] {
        let mut clip = memory();
        clip.port.data = Some(vec![65, 0]);
        let allowed = Rc::new(Cell::new(true));
        if after_marker {
            clip.port.revoke_on_marker = Some(allowed.clone());
        } else {
            clip.port.revoke_on_empty = Some(allowed.clone());
        }
        let mut here = endpoint(7);
        let mut peer = endpoint(1);
        let offer = peer.observe(2, Some(TEXT)).unwrap();
        let ack = here.receive(&offer, |expected, text| {
            clip.write_if(expected, text, || allowed.get()).ok()
        });
        assert!(matches!(
            ack,
            Some(Control::ClipboardAck {
                accepted: false,
                ..
            })
        ));
        assert!(!clip.port.opened);
        assert!(clip.port.data.is_none());
        assert_eq!(clip.counter(), Err(Error::Uncertain));
    }
}

#[test]
fn intervening_copy_after_close_is_never_claimed_as_a_receipt() {
    let mut clip = memory();
    clip.port.after_close = Some(|port| {
        port.local_recopy();
        port.data = Some(vec![66, 0]);
    });
    assert_eq!(clip.write_if(7, TEXT, || true), Err(Error::Changed));
    assert!(!clip.port.opened);
    assert_eq!(clip.port.data.as_deref(), Some([66, 0].as_slice()));
    assert_eq!(clip.counter(), Err(Error::Uncertain));
}

#[test]
fn post_close_generation_is_the_receipt_and_own_text_never_echoes() {
    let mut clip = memory();
    // CloseClipboard can synthesize formats after SetClipboardData returned.
    clip.port.after_close = Some(|port| port.sequence += 2);
    let mut here = endpoint(clip.counter().unwrap());
    let mut peer = endpoint(1);
    let offer = peer.observe(2, Some(TEXT)).unwrap();
    let ack = here.receive(&offer, |expected, text| {
        clip.write_if(expected, text, || true).ok()
    });
    assert!(matches!(
        ack,
        Some(Control::ClipboardAck { accepted: true, .. })
    ));
    let written = clip.counter().unwrap();
    assert!(!here.changed(written));
    assert!(clip.snapshot(|| true).unwrap().text.is_none());
    // Even a subsequent sequence bump must not return our own text, with
    // or without the marker. A real recopy by a new owner remains eligible.
    clip.port.sequence += 1;
    clip.port.private = false;
    let sample = clip.snapshot(|| true).unwrap();
    assert!(sample.text.is_none());
    assert!(here.observe(sample.counter, None).is_none());
    clip.port.owned = false;
    clip.port.private = true;
    assert!(clip.snapshot(|| true).unwrap().text.is_none());
    clip.port.local_recopy();
    let recopy = clip.snapshot(|| true).unwrap();
    let outgoing = here
        .observe(recopy.counter, recopy.text.as_deref())
        .unwrap();
    assert_eq!(outgoing.text, TEXT);
}

#[cfg(windows)]
#[test]
#[ignore = "requires an empty disposable Windows desktop and UNION_DISPOSABLE_CLIPBOARD_TEST=1"]
fn unicode_clipboard_roundtrip() {
    use clipboard::native::{Windows, spawn};

    assert!(std::env::var_os("UNION_DISPOSABLE_CLIPBOARD_TEST").as_deref() == Some("1".as_ref()));

    // Never save arbitrary user contents, even in this ignored test. Only an
    // initially format-free clipboard is eligible, and only our last exact
    // generation can be removed, including on early return or assertion failure.
    struct Trial<'a> {
        clip: &'a mut Clipboard<Windows>,
        initial: u64,
        written: Option<u64>,
    }

    impl Trial<'_> {
        fn restore(&mut self) -> Result<(), Error> {
            if let Some(written) = self.written.take() {
                self.clip.restore_empty_for_test(written)?;
            }
            Ok(())
        }
    }

    impl Drop for Trial<'_> {
        fn drop(&mut self) {
            let _ = self.restore();
        }
    }

    std::thread::scope(|scope| {
        spawn(scope, || {
            let mut clip = Clipboard::new(Windows::listen()?);
            let initial = clip.empty_baseline_for_test()?;
            let mut trial = Trial {
                clip: &mut clip,
                initial,
                written: None,
            };
            let mut here = endpoint(initial);
            let mut peer = endpoint(1);
            for (n, text) in [(2, TEXT), (3, "")] {
                let offer = peer.observe(n, Some(text)).unwrap();
                let ack = here.receive(&offer, |expected, text| {
                    if expected != trial.written.unwrap_or(trial.initial) {
                        return None;
                    }
                    let seq = trial.clip.write_if(expected, text, || true).ok()?;
                    trial.written = Some(seq);
                    Some(seq)
                });
                assert!(matches!(
                    ack,
                    Some(Control::ClipboardAck { accepted: true, .. })
                ));
                assert!(trial.clip.wait_for_update(Duration::from_secs(2))?);
                let written = trial.written.ok_or(Error::Unavailable)?;
                let sample = trial.clip.read_fixture(written)?;
                // Never print native data, including in failed assertions.
                assert!(sample.as_deref() == Some(text));
                assert!(here.observe(written, sample.as_deref()).is_none());
            }
            trial.restore()?;
            drop(trial);
            clip.port.shutdown()
        })
        .unwrap()
        .join()
        .unwrap()
        .unwrap()
    });
}
