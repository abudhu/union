//! Decisions for one endpoint of a paired plain-text clipboard. Serialize
//! observations and effects with session changes. All native samples are
//! fresh, stable snapshots, never the counter from a queued notification.
//! Text is borrowed for one turn; neither state nor diagnostics retain it.

use crate::session::{INITIAL_GENERATION, SessionInfo};
use crate::wire::{CAP_INPUT, Control, MAX_CLIPBOARD_TEXT_BYTES, SessionId};

/// Local per-pair permissions, independent of transport capabilities.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Directions {
    pub send: bool,
    pub receive: bool,
}

impl Directions {
    /// CLI names describe the destination, never an ambiguous local "out".
    pub fn parse(value: &str, windows: bool) -> Option<Self> {
        let send = match value {
            "to-mac" => windows,
            "to-windows" => !windows,
            "both" => {
                return Some(Self {
                    send: true,
                    receive: true,
                });
            }
            _ => return None,
        };
        Some(Self {
            send,
            receive: !send,
        })
    }

    pub fn enabled(self) -> bool {
        self.send || self.receive
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Revision {
    pub session: SessionId,
    pub generation: u64,
    pub episode: u64,
    pub id: u64,
}

/// A decision, not a wire encoding. `Some("")` is text, not absence.
pub struct TextOffer<'a> {
    pub revision: Revision,
    pub reply_to: Option<u64>,
    pub text: &'a str,
}

pub enum FocusAction<'a> {
    Offer(TextOffer<'a>),
    Request(Revision),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Paste {
    Denied,
    Wait,
    Request(PasteRequest),
}

/// A gesture tied to a particular acknowledged write. The destination
/// still needs a fresh native generation and its own live input lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasteRequest {
    revision: Revision,
    offer_id: u64,
    lease: u64,
}

enum Publication {
    // An independent native copy that cannot be shared still wins a race.
    LocalOnly,
    Pending { id: u64, paste_lease: Option<u64> },
    Accepted { id: u64 },
    Rejected,
}

#[derive(PartialEq, Eq)]
enum State {
    Active,
    Paused,
    Disconnected,
}

pub struct Clipboard {
    state: State,
    info: SessionInfo,
    directions: Directions,
    episode: u64,
    issued: u64,
    seen: u64,
    counter: u64,
    request: Option<u64>,
    local: Option<Publication>,
    installed: Option<u64>,
}

fn valid_text(text: &str) -> bool {
    text.len() <= MAX_CLIPBOARD_TEXT_BYTES as usize && !text.contains('\0')
}

impl Clipboard {
    /// Baseline only. Use a fresh host-issued session for each connection.
    pub fn connect(info: SessionInfo, directions: Directions, counter: u64) -> Option<Self> {
        if info.session == [0; 16] || info.generation < INITIAL_GENERATION {
            return None;
        }
        Some(Self {
            state: State::Active,
            info,
            directions,
            episode: 1,
            issued: 0,
            seen: 0,
            counter,
            request: None,
            local: None,
            installed: None,
        })
    }

    /// Check before sampling native state; receive-only needs no text read.
    pub fn enabled(&self) -> Directions {
        if self.state == State::Active {
            self.directions
        } else {
            Directions::default()
        }
    }

    /// Poll the native counter first. Neither connection nor an incoming
    /// request authorizes reading text from an unchanged pasteboard.
    pub fn changed(&self, counter: u64) -> bool {
        self.counter != counter
    }

    /// Once a receiver has processed every earlier offer, a new spontaneous
    /// copy from it cannot be an in-flight overwrite of our previous change.
    /// On the ordered text stream a negative request ACK marks that boundary.
    pub fn checkpoint_ack(&mut self, id: u64) -> bool {
        if self.state != State::Active || self.request != Some(id) {
            return false;
        }
        self.request = None;
        if matches!(self.local, Some(Publication::LocalOnly)) {
            self.local = Some(Publication::Rejected);
        }
        true
    }

    /// Confirm the peer checkpoint in the same revision order as offers.
    pub fn checkpoint_requested(&mut self, request: Revision) -> bool {
        self.enabled().send && self.admit(request)
    }

    /// A physical shortcut must not overtake a new local copy, a rejected
    /// write, or a focus checkpoint. No paste is synthesized by this path.
    pub fn synchronized(&self) -> bool {
        self.state == State::Active
            && self.request.is_none()
            && (!self.directions.send
                || matches!(self.local, None | Some(Publication::Accepted { .. })))
    }

    pub fn accepted_offer(&self) -> Option<u64> {
        match self.local {
            Some(Publication::Accepted { id }) => Some(id),
            _ => None,
        }
    }

    pub fn awaiting_offer_ack(&self, offer: u64) -> bool {
        matches!(self.local, Some(Publication::Pending { id, .. }) if id == offer)
    }

    /// Cut both endpoints on pause or before changing display generation.
    pub fn pause(&mut self) {
        if self.state == State::Active {
            self.state = State::Paused;
            self.installed = None;
            self.local = None;
            self.request = None;
        }
    }

    /// Only after a paired resume. Even without a generation change the new
    /// episode rejects messages still in flight. Never reset revision IDs.
    pub fn resume(&mut self, info: SessionInfo, counter: u64) -> bool {
        if self.state != State::Paused
            || info.session != self.info.session
            || info.capabilities != self.info.capabilities
            || !(info.generation == self.info.generation
                || self.info.generation.checked_add(1) == Some(info.generation))
        {
            return false;
        }
        let Some(episode) = self.episode.checked_add(1) else {
            return false;
        };
        self.episode = episode;
        self.info = info;
        self.counter = counter;
        self.state = State::Active;
        true
    }

    /// Terminal, including pairing revocation.
    pub fn disconnect(&mut self) {
        self.pause();
        self.state = State::Disconnected;
    }

    fn issue(&mut self) -> Option<Revision> {
        self.issued = self.issued.checked_add(1)?;
        Some(Revision {
            session: self.info.session,
            generation: self.info.generation,
            episode: self.episode,
            id: self.issued,
        })
    }

    // Requests and offers share one ordered revision space per sender.
    fn admit(&mut self, revision: Revision) -> bool {
        if revision.session != self.info.session
            || revision.generation != self.info.generation
            || revision.episode != self.episode
            || revision.id <= self.seen
        {
            return false;
        }
        self.seen = revision.id;
        true
    }

    fn publish<'a>(
        &mut self,
        counter: u64,
        text: Option<&'a str>,
        reply_to: Option<u64>,
    ) -> Option<TextOffer<'a>> {
        self.counter = counter;
        self.request = None;
        self.installed = None;
        self.local = Some(Publication::LocalOnly);
        let text = text?;
        if !self.directions.send || !valid_text(text) {
            return None;
        }
        let revision = self.issue()?;
        self.local = Some(Publication::Pending {
            id: revision.id,
            paste_lease: None,
        });
        Some(TextOffer {
            revision,
            reply_to,
            text,
        })
    }

    pub fn observe<'a>(&mut self, counter: u64, text: Option<&'a str>) -> Option<TextOffer<'a>> {
        if self.state != State::Active || self.counter == counter {
            return None;
        }
        self.publish(counter, text, None)
    }

    pub fn enter_focus<'a>(
        &mut self,
        counter: u64,
        text: Option<&'a str>,
    ) -> Option<FocusAction<'a>> {
        if self.counter != counter {
            return self.observe(counter, text).map(FocusAction::Offer);
        }
        if !self.enabled().receive || matches!(self.local, Some(Publication::Pending { .. })) {
            return None;
        }
        let request = self.issue()?;
        self.request = Some(request.id);
        Some(FocusAction::Request(request))
    }

    /// Only a post-baseline local change can be offered, never a peer write.
    pub fn answer<'a>(
        &mut self,
        request: Revision,
        counter: u64,
        text: Option<&'a str>,
    ) -> Option<TextOffer<'a>> {
        if !self.enabled().send || !self.admit(request) {
            return None;
        }
        // A newer request may have superseded an unanswered one. Reissue
        // under a fresh ID; do not transfer pending shortcut authority.
        if self.counter == counter && matches!(self.local, None | Some(Publication::LocalOnly)) {
            return None;
        }
        self.publish(counter, text, Some(request.id))
    }

    /// Perform a single synchronous compare-and-write. The adapter must
    /// check the expected native counter at the write boundary and return
    /// the actual resulting counter, or None on conflict/failure.
    pub fn receive(
        &mut self,
        offer: &TextOffer<'_>,
        write: impl FnOnce(u64, &str) -> Option<u64>,
    ) -> Option<Control> {
        if self.state != State::Active || !self.admit(offer.revision) {
            return None;
        }
        // Refuse an in-scope offer explicitly even when local receive consent
        // is off. Silence would leave the sender's reverse direction pending.
        let current = self.directions.receive
            && match offer.reply_to {
                Some(id) => self.request == Some(id),
                None => matches!(
                    self.local,
                    None | Some(Publication::Accepted { .. } | Publication::Rejected)
                ),
            };
        // A spontaneous copy can cross a request whose correlated answer
        // carries an even newer native snapshot. Only that reply consumes it.
        if current && offer.reply_to.is_some() {
            self.request = None;
        }
        let result = if current && valid_text(offer.text) {
            write(self.counter, offer.text).filter(|&next| next != self.counter)
        } else {
            None
        };
        if let Some(counter) = result {
            self.counter = counter;
            self.installed = Some(offer.revision.id);
            self.local = None;
        }
        Some(Control::ClipboardAck {
            session: self.info.session,
            offer_id: offer.revision.id,
            accepted: result.is_some(),
        })
    }

    /// A fresh gesture for the latest local text, never a queued shortcut
    /// from another focus. Supply the current session's live lease ID both
    /// here and at acknowledgment; None on loss, expiry or uncertainty.
    pub fn paste(&mut self, counter: u64, live_lease: Option<u64>) -> Paste {
        let Some(lease) = live_lease.filter(|&id| id != 0) else {
            return Paste::Denied;
        };
        if self.info.capabilities & CAP_INPUT == 0 || self.counter != counter {
            return Paste::Denied;
        }
        match self.local {
            Some(Publication::Pending {
                ref mut paste_lease,
                ..
            }) if paste_lease.is_none() => {
                *paste_lease = live_lease;
                Paste::Wait
            }
            Some(Publication::Accepted { id }) => self
                .paste_request(id, lease)
                .map_or(Paste::Denied, Paste::Request),
            _ => Paste::Denied,
        }
    }

    fn paste_request(&mut self, offer_id: u64, lease: u64) -> Option<PasteRequest> {
        Some(PasteRequest {
            revision: self.issue()?,
            offer_id,
            lease,
        })
    }

    /// Consume once, at the destination's input boundary. Compare even if
    /// no local change notification arrived. This check cannot make the
    /// eventual application's clipboard read atomic with input delivery.
    #[must_use]
    pub fn authorize_paste(
        &mut self,
        request: PasteRequest,
        counter: u64,
        live_lease: Option<u64>,
    ) -> bool {
        self.enabled().receive
            && self.admit(request.revision)
            && self.info.capabilities & CAP_INPUT != 0
            && self.installed == Some(request.offer_id)
            && self.counter == counter
            && live_lease == Some(request.lease)
    }

    /// Drop the shortcut and any focus-specific request, not the clipboard.
    pub fn leave_focus(&mut self) {
        self.request = None;
        if let Some(Publication::Pending {
            ref mut paste_lease,
            ..
        }) = self.local
        {
            *paste_lease = None;
        }
    }

    /// A matching successful write can release one queued request, not
    /// permission to send a raw shortcut or bypass normal input admission.
    pub fn acknowledge(
        &mut self,
        generation: u64,
        ack: Control,
        counter: u64,
        live_lease: Option<u64>,
    ) -> Option<PasteRequest> {
        let Control::ClipboardAck {
            session,
            offer_id,
            accepted,
        } = ack
        else {
            return None;
        };
        let Some(Publication::Pending { id, paste_lease }) = self.local else {
            return None;
        };
        if self.info.session != session || self.info.generation != generation || id != offer_id {
            return None;
        }
        if counter != self.counter {
            self.local = None;
            return None;
        }
        self.local = Some(if accepted {
            Publication::Accepted { id }
        } else {
            Publication::Rejected
        });
        if accepted && live_lease == paste_lease {
            self.paste_request(id, paste_lease?)
        } else {
            None
        }
    }
}
