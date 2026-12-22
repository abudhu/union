//! Independent, consent-bound PNG clipboard. A destination grants one body at
//! a time and compares its native clipboard counter again at the write edge.
use std::time::Duration;
use tokio::time::Instant;
use union_core::{
    clipboard::Directions,
    clipboard_image::{self, Pixels},
};

use crate::{ClipboardLink, TextError};

pub struct ImageLink(pub(crate) ClipboardLink);

pub(crate) enum ImageFrame {
    Offer(u64),
    Request(u64),
    Withdraw(u64),
    Data { id: u64, png: Vec<u8> },
    Ack { id: u64, accepted: bool },
}

impl ImageFrame {
    pub(crate) fn allowed_out(&self, directions: Directions) -> bool {
        match self {
            Self::Offer(_) | Self::Withdraw(_) | Self::Data { .. } => directions.send,
            Self::Request(_) | Self::Ack { .. } => directions.receive,
        }
    }
}

/// All methods are called on the native owner. Begin must sample the counter,
/// not the clipboard contents. Write compares `expected` at the effect edge.
pub trait NativeImage {
    fn active(&self) -> bool;
    fn begin(&mut self, directions: Directions) -> Option<u64>;
    fn stop(&mut self);
    fn counter(&self) -> Option<u64>;
    /// None means retry; Some((_, None)) means a stable unshareable copy.
    fn snapshot(&mut self) -> Option<(u64, Option<Vec<u8>>)>;
    fn write(
        &mut self,
        expected: u64,
        png: &[u8],
        pixels: Pixels,
        allowed: &dyn Fn() -> bool,
    ) -> Option<u64>;
}

const EXPIRES: Duration = Duration::from_secs(3);

struct Local {
    id: u64,
    png: Option<Vec<u8>>,
    expires: Instant,
}

#[derive(Clone, Copy)]
struct Remote {
    id: u64,
    expected: u64,
    expires: Instant,
}

struct Episode {
    directions: Directions,
    counter: u64,
    sent_id: u64,
    seen_id: u64,
    local: Option<Local>,
    remote: Option<Remote>,
}

impl Episode {
    fn turn(
        &mut self,
        link: &mut ClipboardLink,
        native: &mut impl NativeImage,
    ) -> Result<(), TextError> {
        let now = Instant::now();
        let Some(counter) = native.counter() else {
            return Ok(());
        };
        let changed = self.counter != counter;
        if let Some(old) = self.local.as_ref()
            && (changed || now >= old.expires)
        {
            let id = old.id;
            self.local = None;
            link.cancel_image_send();
            link.send_image(ImageFrame::Withdraw(id))?;
        }
        if let Some(old) = self.remote
            && (changed || now >= old.expires)
        {
            self.remote = None;
            link.cancel_image_receive();
            link.send_image(ImageFrame::Ack {
                id: old.id,
                accepted: false,
            })?;
        }
        let mut candidate = None;
        let mut body = None;
        let mut request = None;
        // Coalesce decisions before granting credit or allowing a native
        // write. Withdrawal or a newer offer behind a body wins this turn.
        for _ in 0..8 {
            let Some(frame) = link.next_image()? else {
                break;
            };
            match frame {
                ImageFrame::Offer(id) if id > self.seen_id => {
                    self.seen_id = id;
                    if let Some(old) = self.remote.take() {
                        link.cancel_image_receive();
                        link.send_image(ImageFrame::Ack {
                            id: old.id,
                            accepted: false,
                        })?;
                    }
                    if changed || self.local.is_some() {
                        link.send_image(ImageFrame::Ack {
                            id,
                            accepted: false,
                        })?;
                    } else {
                        candidate = Some(id);
                    }
                }
                ImageFrame::Withdraw(id) => {
                    if candidate == Some(id) {
                        candidate = None;
                    }
                    if self.remote.is_some_and(|old| old.id == id) {
                        self.remote = None;
                        link.cancel_image_receive();
                    }
                }
                ImageFrame::Request(id)
                    if self.local.as_ref().is_some_and(|local| local.id == id) =>
                {
                    request = Some(id);
                }
                ImageFrame::Data { id, png } if self.remote.is_some_and(|old| old.id == id) => {
                    body = Some((id, png));
                }
                ImageFrame::Ack { id, .. }
                    if self.local.as_ref().is_some_and(|local| local.id == id) =>
                {
                    self.local = None;
                    link.cancel_image_send();
                }
                _ => (),
            }
        }
        if changed {
            let (sample, png) = if self.directions.send {
                let Some(sample) = native.snapshot() else {
                    return Ok(());
                };
                sample
            } else {
                (counter, None)
            };
            if native.counter() != Some(sample) || !native.active() || !link.synchronized() {
                return Ok(());
            }
            self.counter = sample;
            if let Some(png) = png {
                self.sent_id = self.sent_id.checked_add(1).ok_or(TextError)?;
                let id = self.sent_id;
                link.send_image(ImageFrame::Offer(id))?;
                self.local = Some(Local {
                    id,
                    png: Some(png),
                    expires: Instant::now() + EXPIRES,
                });
            }
            return Ok(());
        }
        if let Some(id) = candidate {
            self.remote = Some(Remote {
                id,
                expected: counter,
                expires: now + EXPIRES,
            });
            link.send_image(ImageFrame::Request(id))?;
        }
        if let Some(id) = request
            && native.counter() == Some(counter)
            && native.active()
            && let Some(png) = self
                .local
                .as_mut()
                .filter(|local| local.id == id)
                .and_then(|local| local.png.take())
        {
            link.send_image(ImageFrame::Data { id, png })?;
        }
        if let Some((id, png)) = body
            && let Some(remote) = self.remote.filter(|remote| remote.id == id)
        {
            self.remote = None;
            let written = if link.can_install_image(id) {
                clipboard_image::decode(&png).and_then(|pixels| {
                    native.write(remote.expected, &png, pixels, &|| {
                        Instant::now() < remote.expires && link.can_install_image(id)
                    })
                })
            } else {
                None
            };
            if let Some(counter) = written {
                // The native write is not a local copy on the next poll.
                self.counter = counter;
                if let Some(local) = self.local.take() {
                    link.cancel_image_send();
                    link.send_image(ImageFrame::Withdraw(local.id))?;
                }
            }
            link.send_image(ImageFrame::Ack {
                id,
                accepted: written.is_some(),
            })?;
        }
        Ok(())
    }
}

pub struct ImageSync {
    link: Option<ClipboardLink>,
    current: Option<Episode>,
}

impl ImageSync {
    pub fn new(link: ImageLink) -> Self {
        Self {
            link: Some(link.0),
            current: None,
        }
    }

    pub fn failed(&self) -> bool {
        self.link.is_none()
    }

    pub fn tick(&mut self, active: Option<u64>, native: &mut impl NativeImage) {
        let Some(link) = &mut self.link else { return };
        // update() advances the wire cursor. Revoke a stale body before it
        // can put its commit byte on the stream, not after that flush.
        if let Some(current) = &self.current {
            let changed = native.counter() != Some(current.counter) || !native.active();
            let now = Instant::now();
            if changed
                || current
                    .local
                    .as_ref()
                    .is_some_and(|local| now >= local.expires)
            {
                link.cancel_image_send();
            }
            if changed || current.remote.is_some_and(|remote| now >= remote.expires) {
                link.cancel_image_receive();
            }
        }
        let result = link
            .update(active.filter(|_| native.active()))
            .and_then(|ready| {
                let Some((_, directions)) = ready else {
                    if self.current.take().is_some() {
                        native.stop();
                    }
                    return Ok(());
                };
                let current = match &mut self.current {
                    Some(current) => current,
                    empty @ None => {
                        if !link.ready() || !native.active() {
                            return Ok(());
                        }
                        let Some(counter) = native.begin(directions) else {
                            return Ok(());
                        };
                        if !native.active() {
                            native.stop();
                            return Ok(());
                        }
                        link.mark_baseline()?;
                        empty.insert(Episode {
                            directions,
                            counter,
                            sent_id: 0,
                            seen_id: 0,
                            local: None,
                            remote: None,
                        })
                    }
                };
                if link.synchronized() {
                    current.turn(link, native)?;
                }
                Ok(())
            });
        if result.is_err() {
            self.link = None;
            self.current = None;
            native.stop();
        } else if active.is_some() && !native.active() {
            self.current = None;
            native.stop();
            let _ = link.update(None);
        }
    }
}
