//! Scoped user-session text clipboard. No startup, policy or transport here.
//! Only the owner thread opens the clipboard. Notifications are hints: sample
//! afresh, and pass the actual write result to union_core::clipboard::Clipboard.

use std::time::Duration;
use union_core::wire::MAX_CLIPBOARD_TEXT_BYTES;

#[cfg(any(windows, test))]
#[path = "clipboard/dib.rs"]
mod dib;

#[cfg(windows)]
#[path = "clipboard/native.rs"]
pub(crate) mod native;

const LIMIT: usize = MAX_CLIPBOARD_TEXT_BYTES as usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Busy,
    Changed,
    Unavailable,
    Uncertain,
    InvalidText,
    TooLarge,
    #[cfg(windows)]
    Native(i32),
}

// No Debug on any type containing clipboard text.
pub(crate) struct Snapshot {
    pub counter: u64,
    pub text: Option<String>,
}

#[derive(Clone, Copy)]
pub(crate) struct Text<'a>(&'a str);

impl<'a> Text<'a> {
    fn new(text: &'a str) -> Result<Self, Error> {
        if text.len() > LIMIT {
            return Err(Error::TooLarge);
        }
        if text.contains('\0') {
            return Err(Error::InvalidText);
        }
        Ok(Self(text))
    }

    pub fn units(self) -> impl Iterator<Item = u16> + 'a {
        self.0.encode_utf16().chain([0])
    }
}

// GlobalSize is an allocation extent, not a string length. Stop at the
// terminator, never inspect padding, and bound both scans and UTF-8 output.
pub(crate) fn decode(units: impl Iterator<Item = u16>) -> Result<String, Error> {
    let mut text = String::with_capacity(units.size_hint().0.saturating_sub(1).min(LIMIT));
    for ch in char::decode_utf16(units.take(LIMIT + 1)) {
        let ch = ch.map_err(|_| Error::InvalidText)?;
        if ch == '\0' {
            return Ok(text);
        }
        if text.len() + ch.len_utf8() > LIMIT {
            return Err(Error::TooLarge);
        }
        text.push(ch);
    }
    Err(Error::InvalidText)
}

pub(crate) trait Port {
    type Prepared;
    type Payload;

    fn sequence(&self) -> u32;
    fn try_open(&mut self) -> Result<(), Error>;
    fn retry_after(&mut self, delay: Duration);
    fn close(&mut self) -> Result<(), Error>;
    fn owns_clipboard(&self) -> bool;
    fn excluded(&self) -> Result<bool, Error>;
    fn read(&mut self) -> Result<Option<String>, Error>;
    fn prepare(&self, text: Text<'_>) -> Result<Self::Prepared, Error>;
    fn empty(&mut self) -> Result<(), Error>;
    fn publish_marker(&mut self, data: Self::Prepared) -> Result<Self::Payload, Error>;
    fn publish_text(&mut self, data: Self::Payload) -> Result<(), Error>;

    fn replace(&mut self, data: Self::Prepared, allowed: &impl Fn() -> bool) -> Result<(), Error> {
        // EmptyClipboard can synchronously call the old owner. Neither that
        // delay nor publication of the privacy marker may outlive consent.
        self.empty()?;
        if !allowed() {
            return Err(Error::Unavailable);
        }
        let text = self.publish_marker(data)?;
        if !allowed() {
            return Err(Error::Unavailable);
        }
        self.publish_text(text)
    }
}

pub(crate) struct Clipboard<P> {
    pub port: P,
    // An unacknowledged mutation must never look like a fresh local copy.
    // Only a new owner scope with a fresh C1 baseline can recover.
    uncertain: bool,
}

struct Open<'a, P: Port>(&'a mut Clipboard<P>);

impl<P: Port> Drop for Open<'_, P> {
    fn drop(&mut self) {
        let _ = self.0.port.close();
    }
}

impl<P: Port> Clipboard<P> {
    pub fn new(port: P) -> Self {
        Self {
            port,
            uncertain: false,
        }
    }

    fn ready(&self) -> Result<(), Error> {
        if self.uncertain {
            Err(Error::Uncertain)
        } else {
            Ok(())
        }
    }

    /// Baseline or receive-only operation: no format lookup or text read.
    pub fn counter(&self) -> Result<u64, Error> {
        self.ready()?;
        self.sequence()
    }

    fn sequence(&self) -> Result<u64, Error> {
        match self.port.sequence() {
            // Win32 also returns zero when station access is denied.
            0 => Err(Error::Unavailable),
            n => Ok(u64::from(n)),
        }
    }

    // Check ready() once per transaction, not per open: a write remains
    // uncertain until a second exclusive open has verified its receipt.
    fn opened<T>(
        &mut self,
        allowed: &impl Fn() -> bool,
        op: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut delays = [5, 10, 20, 40].into_iter();
        loop {
            if !allowed() {
                return Err(Error::Unavailable);
            }
            match self.port.try_open() {
                Ok(()) => break,
                Err(Error::Busy) => {
                    let ms = delays.next().ok_or(Error::Busy)?;
                    self.port.retry_after(Duration::from_millis(ms));
                }
                Err(e) => return Err(e),
            }
        }
        let guard = Open(self);
        let result = op(guard.0);
        let closed = guard.0.port.close();
        std::mem::forget(guard); // Closed explicitly; Drop covers unwinding.
        if let Err(e) = closed {
            self.uncertain = true;
            return Err(e);
        }
        result
    }

    pub fn snapshot(&mut self, allowed: impl Fn() -> bool) -> Result<Snapshot, Error> {
        self.ready()?;
        self.opened(&allowed, |clip| {
            let counter = clip.sequence()?;
            if !allowed() {
                return Err(Error::Unavailable);
            }
            // A synthesized format can advance the sequence while our HWND
            // still owns the same text. Never read that back as a local copy.
            let text = if clip.port.owns_clipboard() || clip.port.excluded()? {
                None
            } else {
                match clip.port.read() {
                    // A local copy still wins races even if it can't be shared.
                    Err(Error::InvalidText | Error::TooLarge) => None,
                    result => result?,
                }
            };
            // Delayed rendering can advance the sequence or outlive admission.
            if !allowed() {
                return Err(Error::Unavailable);
            }
            if clip.sequence()? != counter {
                return Err(Error::Changed);
            }
            Ok(Snapshot { counter, text })
        })
    }

    pub fn write_if(
        &mut self,
        expected: u64,
        text: &str,
        allowed: impl Fn() -> bool,
    ) -> Result<u64, Error> {
        // Finish fallible conversion and allocation before opening or emptying.
        self.ready()?;
        let data = self.port.prepare(Text::new(text)?)?;
        self.opened(&allowed, |clip| {
            // Recheck both witnesses after any contention and under the
            // same exclusive open as EmptyClipboard, before mutating.
            if clip.sequence()? != expected {
                return Err(Error::Changed);
            }
            if !allowed() {
                return Err(Error::Unavailable);
            }
            // EmptyClipboard/SetClipboardData are not atomic. Even a failed
            // replace may have changed state, as can an unreadable receipt.
            clip.uncertain = true;
            clip.port.replace(data, &allowed)
        })?;
        // CloseClipboard can synthesize additional formats and advance the
        // sequence. Never adopt a competing copy in the gap between opens.
        let written = self.opened(&allowed, |clip| {
            if !clip.port.owns_clipboard() {
                return Err(Error::Changed);
            }
            let written = clip.sequence()?;
            if written == expected || !allowed() {
                return Err(Error::Unavailable);
            }
            Ok(written)
        })?;
        self.uncertain = false;
        Ok(written)
    }
}
