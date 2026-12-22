//! Automatic, consent-bound plain text on an interactive session. The native
//! owner drives both directions. Only the transport can retain in-flight text.

use crate::{ClipboardLink, TextError, TextFrame};
use union_core::{
    clipboard::{Clipboard, Directions, FocusAction, Revision, TextOffer},
    session::SessionInfo,
    wire::Control,
};

/// One owner thread. `begin` samples a counter, not content. A native owner
/// must also release its resources on drop (including abrupt session exit).
pub trait NativeText {
    /// False means the desktop retired during this turn, not a board fault.
    fn active(&self) -> bool {
        true
    }
    fn begin(&mut self, directions: Directions) -> Option<u64>;
    fn stop(&mut self);
    fn counter(&self) -> Option<u64>;
    /// None: unstable, retry later. Some((_, None)): stable but not shareable.
    fn snapshot(&mut self) -> Option<(u64, Option<String>)>;
    /// Recheck authority and the expected counter at the native effect edge.
    fn write(&mut self, expected: u64, text: &str, allowed: &dyn Fn() -> bool) -> Option<u64>;
}

#[derive(Default, Debug, Clone, Copy)]
pub struct TextStats {
    pub paired: bool,
    pub failed: bool,
    /// Current local offers positively acknowledged by the peer.
    pub sent: u64,
    pub received: u64,
    pub rejected: u64,
}

struct Episode {
    info: SessionInfo,
    policy: Clipboard,
    focus: Option<u64>,
    stable: bool,
}

impl Episode {
    // The lane validates the session, generation and both peers' episode
    // numbers before returning a frame. A new pairing gets a new policy.
    fn revision(&self, id: u64) -> Revision {
        Revision {
            session: self.info.session,
            generation: self.info.generation,
            episode: 1,
            id,
        }
    }

    fn checkpoint(&mut self, counter: u64, link: &mut ClipboardLink) -> Result<(), TextError> {
        if let Some(FocusAction::Request(request)) = self.policy.enter_focus(counter, None)
            && link.ready()
        {
            link.send(TextFrame::Request { id: request.id })?;
        }
        Ok(())
    }

    fn turn(
        &mut self,
        link: &mut ClipboardLink,
        focus: Option<u64>,
        native: &mut impl NativeText,
        stats: &mut TextStats,
        pending: usize,
    ) -> Result<(), TextError> {
        self.stable = false;
        let mut counter = native.counter().ok_or(TextError)?;
        if !link.ready() {
            return Ok(());
        }
        let mut checkpoint = focus.is_some() && focus != self.focus;
        if self.policy.changed(counter) {
            let mut value = None;
            if self.policy.enabled().send {
                let Some(sample) = native.snapshot() else {
                    return Ok(());
                };
                (counter, value) = sample;
                // A delayed native provider can outlive the original scope.
                if !link.ready() {
                    return Ok(());
                }
            }
            if self.policy.changed(counter) {
                let offered = self
                    .policy
                    .observe(counter, value.as_deref())
                    .map(|o| o.revision.id);
                if let (Some(id), Some(text)) = (offered, value) {
                    link.send(TextFrame::Offer { id, text })?;
                } else {
                    // Even a local image or a receive-only change invalidates
                    // older inbound offers. Order a fence, not a text read.
                    checkpoint = true;
                }
            }
        }
        if checkpoint {
            self.checkpoint(counter, link)?;
        }
        self.focus = focus;
        // Only respond to offers and checkpoints that preceded this native
        // sample. Later arrivals need a fresh sample before any receipt.
        for _ in 0..pending.min(4) {
            let Some(frame) = link.receive()? else {
                return Ok(());
            };
            if !link.ready() {
                return Ok(());
            }
            match frame {
                TextFrame::Request { id } => {
                    if !self.policy.checkpoint_requested(self.revision(id)) {
                        return Err(TextError);
                    }
                    link.send(TextFrame::Ack {
                        id,
                        accepted: false,
                    })?;
                }
                TextFrame::Offer { id, text } => {
                    let offered = TextOffer {
                        revision: self.revision(id),
                        reply_to: None,
                        text: &text,
                    };
                    let ack = self.policy.receive(&offered, |expected, text| {
                        let written = native.write(expected, text, &|| link.synchronized())?;
                        counter = written;
                        Some(written)
                    });
                    let Some(Control::ClipboardAck { accepted, .. }) = ack else {
                        return Err(TextError);
                    };
                    if !native.active() {
                        return Ok(());
                    }
                    if accepted {
                        link.installed(id, counter);
                        stats.received += 1;
                    } else {
                        stats.rejected += 1;
                    }
                    // A delayed native call may have crossed a pause. Never
                    // let its receipt enter a different paired interval.
                    if !link.ready() {
                        return Ok(());
                    }
                    link.send(TextFrame::Ack { id, accepted })?;
                }
                TextFrame::Ack { id, accepted } => {
                    if !accepted && self.policy.checkpoint_ack(id) {
                        continue;
                    }
                    if !self.policy.awaiting_offer_ack(id) {
                        continue;
                    }
                    let ack = Control::ClipboardAck {
                        session: self.info.session,
                        offer_id: id,
                        accepted,
                    };
                    self.policy
                        .acknowledge(self.info.generation, ack, counter, None);
                    if accepted {
                        stats.sent += 1;
                    } else {
                        stats.rejected += 1;
                    }
                }
            }
        }
        // A failed compare can itself have observed a competing copy.
        // Don't admit a shortcut until that change and the FIFO are settled.
        self.stable =
            link.pending()? == Some(0) && !self.policy.changed(native.counter().ok_or(TextError)?);
        Ok(())
    }
}

pub struct TextSync {
    link: Option<ClipboardLink>,
    current: Option<Episode>,
    stats: TextStats,
}

impl TextSync {
    pub fn new(link: ClipboardLink) -> Self {
        Self {
            link: Some(link),
            current: None,
            stats: TextStats::default(),
        }
    }

    pub fn stats(&self) -> TextStats {
        self.stats
    }

    /// None blocks this gesture. Some(None) uses Windows' own clipboard;
    /// Some(Some(stamp)) requires the exact acknowledged write at insertion.
    pub fn paste(&self) -> Option<Option<union_core::wire::PasteStamp>> {
        let episode = self.current.as_ref()?;
        if !episode.policy.enabled().send {
            return Some(None);
        }
        if !episode.stable || !episode.policy.synchronized() {
            return None;
        }
        let link = self.link.as_ref()?;
        match episode.policy.accepted_offer() {
            Some(id) => link.stamp(id).map(Some),
            None => link.synchronized().then_some(None),
        }
    }

    #[cfg(test)]
    fn paste_ready(&self) -> bool {
        self.paste().is_some()
    }

    /// `active` identifies the current local, unpaused desktop episode.
    /// Hover loss clears only focus: copying in another app must still work.
    pub fn tick(&mut self, active: Option<u64>, focus: Option<u64>, native: &mut impl NativeText) {
        let Some(link) = &mut self.link else {
            return;
        };
        let result = link.update(active).and_then(|ready| {
            let Some((info, directions)) = ready else {
                if self.current.take().is_some() {
                    native.stop();
                }
                return Ok(());
            };
            let current = match &mut self.current {
                Some(current) => current,
                empty @ None => {
                    if !link.ready() {
                        return Ok(());
                    }
                    let counter = native.begin(directions).ok_or(TextError)?;
                    let policy = Clipboard::connect(info, directions, counter).ok_or(TextError)?;
                    if !native.active() {
                        return Ok(());
                    }
                    link.mark_baseline()?;
                    empty.insert(Episode {
                        info,
                        policy,
                        focus: None,
                        stable: false,
                    })
                }
            };
            let Some(pending) = link.pending()? else {
                current.stable = false;
                return Ok(());
            };
            self.stats.paired = true;
            current.turn(link, focus, native, &mut self.stats, pending)
        });
        // Native checks can fail during begin, sampling or a synchronous
        // provider call. A retired desktop must rejoin with a new baseline.
        let result = if active.is_some() && !native.active() {
            native.stop();
            self.current = None;
            link.update(None).map(|_| ())
        } else {
            result
        };
        if result.is_err() {
            self.stats.failed = true;
            self.link = None;
            self.current = None;
            native.stop();
        }
    }
}

#[cfg(test)]
mod tests;
