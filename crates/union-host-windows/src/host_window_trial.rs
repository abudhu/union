//! Exact one-key receipt classifier; samples are correlation, not containment.
use std::{cell::Cell, fmt::Write as _, rc::Rc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Fields {
    pub owner: usize,
    pub message: u32,
    pub wparam: usize,
    pub lparam: isize,
}

#[derive(Clone, Copy)]
enum Route {
    Open(usize, Fields),
    Claimed(usize),
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Matched,
    Absent,
    Mismatched,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProvenanceRejection {
    Sent,
    Unavailable,
    NotKeyboard,
    WrongOrigin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rejection {
    ControlQueue,
    MouseMove,
    NonclientMouseMove,
    UnexpectedInput,
    ForeignInputWindow,
    CompetingCallback,
    DispatchFields,
    TicketOpen,
    TicketClose,
    DispatchUnclaimed,
    MissingReceipt,
    CallbackUnwind,
    Provenance(ProvenanceRejection),
    WrongMarker,
    WrongOwner,
    KeyTupleOrOrder,
    ExtraEdge,
    CollectorUnavailable,
    CollectorStart,
    ScopeLost,
    NoPair,
    QueueLimit,
}

impl Rejection {
    pub(super) fn unexpected_input(message: u32) -> Self {
        // WinUser.h: WM_MOUSEMOVE and WM_NCMOUSEMOVE. These are still rejected.
        match message {
            0x0200 => Self::MouseMove,
            0x00a0 => Self::NonclientMouseMove,
            _ => Self::UnexpectedInput,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallbackPhase {
    NoTicket,
    CheckingSource,
    AfterClaim,
    DefaultIconHandler,
    DefaultCursorHandler,
    SourceReturn,
    PriorRejection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallbackClass {
    IconQuery,
    KeyMessage,
    Lifecycle,
    Other,
}

impl CallbackClass {
    fn of(message: u32) -> Self {
        match message {
            0x007f => Self::IconQuery, // WM_GETICON (WinUser.h)
            0x0100 | 0x0101 | 0x0104 | 0x0105 => Self::KeyMessage,
            // Activation, focus, close, destruction, session and power messages.
            0x0006 | 0x001c | 0x0007 | 0x0008 | 0x0010 | 0x0002 | 0x0082 | 0x02b1 | 0x0218 => {
                Self::Lifecycle
            }
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CallbackContext {
    phase: CallbackPhase,
    class: CallbackClass,
    no_ticket: Option<(CallScope, Option<u16>)>,
}

// The outer collector call on the current owner stack, not a sender, kernel
// trigger or provenance claim. A scope check may contain several snapshots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CallScope {
    #[default]
    Unattributed,
    BeforeControlCheck,
    ControlPeek,
    AfterControlCheck,
    InputPeek,
    AfterInputCheck,
    AfterDispatchCheck,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeliveryStatus {
    Unobserved,
    Observed(Verdict),
}

#[derive(Clone, Copy, Debug)]
enum CursorWindow {
    Same,
    Foreign,
    Null,
}

#[derive(Clone, Copy, Debug)]
enum CursorTrigger {
    Move,
    NonclientMove,
    Button,
    Menu,
    Other,
}

#[derive(Clone, Copy)]
struct CursorOutcome {
    admitted: bool,
    window: CursorWindow,
    client: bool,
    trigger: CursorTrigger,
    extra_bits: bool,
    prior_veto: bool,
}

#[derive(Clone, Copy, Debug)]
enum ReturnedInput {
    Unavailable,
    None,
    OwnedKey,
    Move,
    NonclientMove,
    Foreign,
    Other,
}

impl ReturnedInput {
    fn owned(message: u32) -> Self {
        match message {
            0x0100 | 0x0101 => Self::OwnedKey,
            0x0200 => Self::Move,
            0x00a0 => Self::NonclientMove,
            _ => Self::Other,
        }
    }
}

// One slot only. Armed belongs to one actual input Peek, Seen to its first
// relevant callback. Finished never changes; association is not causation.
#[derive(Clone, Copy, Default)]
enum CursorWitness {
    #[default]
    Idle,
    Armed,
    Seen(CursorOutcome),
    Finished(CursorOutcome, ReturnedInput),
}

/// Owner-thread, paired tap only. Status is independent of the first rejection:
/// a later scope loss can change the verdict to Absent without hiding a fault.
#[derive(Default)]
pub(super) struct PairedDelivery {
    status: Cell<Option<DeliveryStatus>>,
    first_rejection: Cell<Option<Rejection>>,
    first_callback: Cell<Option<CallbackContext>>,
    accepted_edges: Cell<u8>,
    call_scope: Cell<CallScope>,
    cursor: Cell<CursorWitness>,
}

impl PairedDelivery {
    pub(super) fn observe(&self, collect: impl FnOnce() -> Verdict) -> Verdict {
        self.begin();
        self.complete(collect())
    }

    fn begin(&self) {
        self.status.set(Some(DeliveryStatus::Unobserved));
    }

    fn complete(&self, verdict: Verdict) -> Verdict {
        self.status.set(Some(DeliveryStatus::Observed(verdict)));
        verdict
    }

    pub(super) fn note(&self, reason: Rejection) {
        self.note_with_context(reason, None);
    }

    fn note_with_context(&self, reason: Rejection, callback: Option<CallbackContext>) {
        if self.status.get() == Some(DeliveryStatus::Unobserved)
            && self.first_rejection.get().is_none()
        {
            self.first_rejection.set(Some(reason));
            self.first_callback.set(callback);
        }
    }

    pub(super) fn exhausted(&self) {
        self.note(if self.accepted_edges.get() == 2 {
            Rejection::QueueLimit
        } else {
            Rejection::NoPair
        });
    }

    fn finish_cursor_peek(&self, observe: impl FnOnce() -> ReturnedInput) {
        match self.cursor.get() {
            CursorWitness::Armed => self.cursor.set(CursorWitness::Idle),
            CursorWitness::Seen(outcome) => {
                self.cursor.set(CursorWitness::Finished(outcome, observe()));
            }
            _ => {}
        }
    }

    fn interrupt_cursor_peek(&self) {
        if self.call_scope.get() == CallScope::InputPeek
            && let CursorWitness::Seen(outcome) = self.cursor.get()
        {
            self.cursor
                .set(CursorWitness::Finished(outcome, ReturnedInput::Unavailable));
        }
    }

    pub(super) fn failure_line(&self, pass: bool) -> Option<String> {
        if pass {
            return None;
        }
        let status = match self.status.get()? {
            DeliveryStatus::Unobserved => "unobserved",
            DeliveryStatus::Observed(Verdict::Matched) => "matched",
            DeliveryStatus::Observed(Verdict::Absent) => "absent",
            DeliveryStatus::Observed(Verdict::Mismatched) => "mismatched",
        };
        let first_rejection = self.first_rejection.get();
        let accepted_edges = self.accepted_edges.get();
        let mut line = format!(
            "union_tap_host_delivery_v1 status={status} first_rejection={first_rejection:?} accepted_edges={accepted_edges}"
        );
        if let Some(CallbackContext {
            phase,
            class,
            no_ticket,
        }) = self.first_callback.get()
        {
            line.push_str(&format!(
                " callback_phase={phase:?} callback_class={class:?}"
            ));
            if let Some((scope, message)) = no_ticket {
                let _ = write!(line, " callback_scope={scope:?} callback_message=");
                if let Some(id) = message {
                    let _ = write!(line, "0x{id:04x}");
                } else {
                    line.push_str("redacted");
                }
            }
        }
        if let Some((cursor, peek)) = match self.cursor.get() {
            CursorWitness::Seen(outcome) => Some((outcome, ReturnedInput::Unavailable)),
            CursorWitness::Finished(outcome, peek) => Some((outcome, peek)),
            _ => None,
        } {
            let CursorOutcome {
                admitted,
                window,
                client,
                trigger,
                extra_bits,
                prior_veto,
            } = cursor;
            let _ = write!(
                line,
                " cursor_admitted={admitted} cursor_window={window:?} cursor_client={client} cursor_trigger={trigger:?} cursor_extra_bits={extra_bits} cursor_prior_veto={prior_veto} cursor_peek={peek:?}"
            );
        }
        Some(line)
    }
}

pub(super) struct Collector {
    owner: Cell<usize>,
    marker: usize,
    active: Cell<bool>,
    used: Cell<bool>,
    route: Cell<Option<Route>>,
    checking: Cell<bool>,
    default_handler: Cell<Option<CallbackPhase>>,
    receipt: Cell<Option<(Fields, usize)>>,
    edges: Cell<u8>,
    bad: Cell<bool>,
    paired_delivery: Option<Rc<PairedDelivery>>,
}

impl Collector {
    pub fn new(marker: usize) -> Self {
        Self {
            owner: Cell::new(0),
            marker,
            active: Cell::new(false),
            used: Cell::new(false),
            route: Cell::new(None),
            checking: Cell::new(false),
            default_handler: Cell::new(None),
            receipt: Cell::new(None),
            edges: Cell::new(0),
            bad: Cell::new(marker == 0),
            paired_delivery: None,
        }
    }
    pub fn paired(marker: usize, delivery: Rc<PairedDelivery>) -> Self {
        Self {
            paired_delivery: Some(delivery),
            ..Self::new(marker)
        }
    }
    pub fn bind(&self, owner: usize) {
        if owner == 0 || self.owner.replace(owner) != 0 {
            self.bad.set(true);
        }
    }
    pub fn marker(&self) -> usize {
        self.marker
    }
    pub fn start(&self) -> bool {
        if self.used.replace(true) || self.owner.get() == 0 || self.bad.get() {
            self.bad.set(true);
            return false;
        }
        self.active.set(true);
        true
    }
    pub fn stop(&self) {
        self.active.set(false);
        self.route.set(None);
        self.checking.set(false);
        self.receipt.set(None);
    }
    pub fn open(&self, ticket: usize, queued: Fields) -> bool {
        if !self.active.get() || ticket == 0 || self.route.get().is_some() {
            self.bad.set(true);
            self.note(Rejection::TicketOpen);
            return false;
        }
        self.receipt.set(None);
        self.route.set(Some(Route::Open(ticket, queued)));
        true
    }
    pub fn forward_default_query<R>(
        &self,
        fields: Fields,
        live_owner: bool,
        forward: impl FnOnce() -> R,
    ) -> Option<R> {
        let delivery = self.paired_delivery.as_ref()?;
        let phase = self.default_query_phase(delivery, fields, live_owner);
        if delivery.call_scope.get() == CallScope::InputPeek {
            if matches!(delivery.cursor.get(), CursorWitness::Armed)
                && fields.message == 0x0020
                && self.active.get()
                && live_owner
                && fields.owner == self.owner.get()
            {
                // WinUser.h: cursor window, hit test (low word), triggering
                // mouse message (high word). Keep only these coarse buckets.
                let bits = fields.lparam as usize;
                delivery.cursor.set(CursorWitness::Seen(CursorOutcome {
                    admitted: phase == Some(CallbackPhase::DefaultCursorHandler),
                    window: match fields.wparam {
                        0 => CursorWindow::Null,
                        window if window == fields.owner => CursorWindow::Same,
                        _ => CursorWindow::Foreign,
                    },
                    client: bits as u16 == 1,
                    trigger: match (bits >> 16) as u16 {
                        0x0200 => CursorTrigger::Move,
                        0x00a0 => CursorTrigger::NonclientMove,
                        0x00a1..=0x00a9 | 0x00ab..=0x00ad | 0x0201..=0x0209 | 0x020b..=0x020d => {
                            CursorTrigger::Button
                        }
                        0 => CursorTrigger::Menu,
                        _ => CursorTrigger::Other,
                    },
                    extra_bits: bits > u32::MAX as usize,
                    prior_veto: self.bad.get() || delivery.first_rejection.get().is_some(),
                }));
            }
            // A sticky ordinary rejection may leave `checking` set. Only
            // the existing handler stack guard identifies default reentry here.
            if self.default_handler.get().is_some() {
                delivery.interrupt_cursor_peek();
            }
        }
        let phase = phase?;
        // Only this stack frame may release the scope. Nested WndProc entries
        // must take the ordinary rejection path even inside DefWindowProcW.
        struct Forwarding<'a>(&'a Cell<Option<CallbackPhase>>);
        impl Drop for Forwarding<'_> {
            fn drop(&mut self) {
                self.0.set(None);
            }
        }
        self.default_handler.set(Some(phase));
        let _forwarding = Forwarding(&self.default_handler);
        Some(forward())
    }

    fn default_query_phase(
        &self,
        delivery: &PairedDelivery,
        fields: Fields,
        live_owner: bool,
    ) -> Option<CallbackPhase> {
        if !self.active.get()
            || !live_owner
            || fields.owner != self.owner.get()
            || self.route.get().is_some()
            || self.checking.get()
            || self.default_handler.get().is_some()
        {
            return None;
        }
        Some(match fields.message {
            // WM_GETICON: selectors ICON_SMALL, ICON_BIG, ICON_SMALL2;
            // scalar DPI, no pointer payload. Preserve its existing scope.
            0x007f if fields.wparam <= 2 && u32::try_from(fields.lparam).is_ok() => {
                CallbackPhase::DefaultIconHandler
            }
            // WM_SETCURSOR: the cursor's HWND must be this window and the
            // entire LPARAM must be WM_MOUSEMOVE (high word), HTCLIENT (low).
            // This is cursor handling, not the returned MSG or sender proof.
            0x0020
                if fields.wparam != 0
                    && fields.wparam == fields.owner
                    && fields.lparam == 0x0200_0001
                    && delivery.call_scope.get() == CallScope::InputPeek
                    && delivery.status.get() == Some(DeliveryStatus::Unobserved)
                    && delivery.first_rejection.get().is_none()
                    && !self.bad.get() =>
            {
                CallbackPhase::DefaultCursorHandler
            }
            _ => return None,
        })
    }
    // Reserve before source APIs: nested entries invalidate the original slot.
    pub fn enter(&self, fields: Fields) -> bool {
        if !self.active.get() {
            return false;
        }
        if self.checking.replace(true) {
            self.reject_competing(CallbackPhase::CheckingSource, fields);
            return false;
        }
        match self.route.get() {
            Some(Route::Open(_, at)) if at == fields => return true,
            Some(Route::Open(..)) => self.reject(Rejection::DispatchFields),
            Some(Route::Claimed(_)) => self.reject_competing(CallbackPhase::AfterClaim, fields),
            Some(Route::Rejected) => self.reject_competing(CallbackPhase::PriorRejection, fields),
            None => self.reject_competing(
                self.default_handler
                    .get()
                    .unwrap_or(CallbackPhase::NoTicket),
                fields,
            ),
        }
        false
    }
    pub fn sourced(&self, fields: Fields, source: Result<(), ProvenanceRejection>, marker: usize) {
        self.checking.set(false);
        let Some(Route::Open(ticket, queued)) = self.route.get() else {
            self.reject_competing(CallbackPhase::SourceReturn, fields);
            return;
        };
        if queued != fields {
            self.reject(Rejection::DispatchFields);
            return;
        }
        if let Err(reason) = source {
            self.reject(Rejection::Provenance(reason));
            return;
        }
        self.route.set(Some(Route::Claimed(ticket)));
        self.receipt.set(Some((fields, marker)));
    }
    fn note(&self, reason: Rejection) {
        if let Some(delivery) = &self.paired_delivery {
            delivery.note(reason);
        }
    }
    fn reject(&self, reason: Rejection) {
        self.reject_with_context(reason, None);
    }

    fn reject_competing(&self, phase: CallbackPhase, fields: Fields) {
        let callback = self
            .paired_delivery
            .as_ref()
            .map(|delivery| CallbackContext {
                phase,
                class: CallbackClass::of(fields.message),
                no_ticket: (phase == CallbackPhase::NoTicket).then(|| {
                    // WinUser.h: IDs below WM_USER are reserved. Never record an
                    // application/private/registered ID, name, or message payload.
                    let system_id = (fields.message < 0x0400).then_some(fields.message as u16);
                    (delivery.call_scope.get(), system_id)
                }),
            });
        self.reject_with_context(Rejection::CompetingCallback, callback);
    }

    fn in_call<R>(&self, scope: CallScope, call: impl FnOnce() -> R) -> R {
        let Some(delivery) = self.paired_delivery.as_ref() else {
            return call();
        };
        struct Restore<'a>(&'a Cell<CallScope>, CallScope);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                self.0.set(self.1);
            }
        }
        let _restore = Restore(&delivery.call_scope, delivery.call_scope.replace(scope));
        call()
    }

    fn reject_with_context(&self, reason: Rejection, callback: Option<CallbackContext>) {
        self.bad.set(true);
        self.route.set(Some(Route::Rejected));
        if let Some(delivery) = &self.paired_delivery {
            delivery.note_with_context(reason, callback);
        }
    }
    pub fn callback_unwound(&self) {
        if self.active.get() {
            // Existing owner callback fault remains the authority here.
            self.note(Rejection::CallbackUnwind);
            if let Some(delivery) = &self.paired_delivery {
                delivery.interrupt_cursor_peek();
            }
        }
    }
    pub fn close(&self, ticket: usize) {
        let route = self.route.take();
        let claimed = matches!(route, Some(Route::Claimed(t)) if t == ticket);
        self.checking.set(false);
        let receipt = self.receipt.take();
        if !claimed {
            self.bad.set(true);
            self.note(if matches!(route, Some(Route::Claimed(_))) {
                Rejection::TicketClose
            } else {
                Rejection::DispatchUnclaimed
            });
            return;
        }
        if let Some((fields, marker)) = receipt {
            let edge = self.edges.get();
            let direction = if edge == 0 { 0 } else { 0xc000_0000 };
            let rejection = if edge >= 2 {
                Some(Rejection::ExtraEdge)
            } else if fields.owner != self.owner.get() {
                Some(Rejection::WrongOwner)
            } else if marker != self.marker {
                Some(Rejection::WrongMarker)
            } else if fields.message != if edge == 0 { 0x100 } else { 0x101 }
                || fields.wparam != 0x10
                || fields.lparam as u32 & 0xe1ff_ffff != direction | (0x2a << 16) | 1
            {
                Some(Rejection::KeyTupleOrOrder)
            } else {
                None
            };
            if let Some(reason) = rejection {
                self.bad.set(true);
                self.note(reason);
            } else {
                self.edges.set(edge + 1);
                if let Some(delivery) = &self.paired_delivery {
                    delivery.accepted_edges.set(edge + 1);
                }
            }
        } else {
            self.bad.set(true);
            self.note(Rejection::MissingReceipt);
        }
    }
    pub fn verdict(&self) -> Verdict {
        if self.bad.get() || self.route.get().is_some() {
            Verdict::Mismatched
        } else if self.edges.get() == 2 {
            Verdict::Matched
        } else {
            Verdict::Absent
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Peek {
    Control,
    Input,
}

pub(super) trait ReceiptQueue {
    type Message: Default;
    fn peek(&mut self, kind: Peek, msg: &mut Self::Message) -> bool;
    // Read only the already-returned message; no native work or reentry.
    fn owner_matches(&self, msg: &Self::Message) -> bool;
    fn fields(&self, msg: &Self::Message) -> Fields;
    fn dispatch(&mut self, msg: &Self::Message);
}

pub(super) fn collect_from_queue<Q: ReceiptQueue>(
    receipts: Option<&Collector>,
    queue: Option<Q>,
    matching_key: bool,
    current: impl Fn() -> bool,
    paired_delivery: Option<&PairedDelivery>,
) -> Verdict {
    let note = |reason| {
        if let Some(delivery) = paired_delivery {
            delivery.note(reason);
        }
    };
    let Some(receipts) = receipts else {
        note(Rejection::CollectorUnavailable);
        return Verdict::Mismatched;
    };
    if !matching_key || !receipts.start() {
        note(Rejection::CollectorStart);
        return Verdict::Mismatched;
    }
    struct CollectScope<'a>(&'a Collector);
    impl Drop for CollectScope<'_> {
        fn drop(&mut self) {
            self.0.stop();
        }
    }
    let _scope = CollectScope(receipts);
    let Some(mut queue) = queue else {
        note(Rejection::ScopeLost);
        return Verdict::Mismatched;
    };
    // Same queue-removal and one-shot dispatch-ticket technique as the
    // owned-key-release example. A ticket names our call, not a kernel event.
    for _ in 0..16_384 {
        if !receipts.in_call(CallScope::BeforeControlCheck, &current) {
            note(Rejection::ScopeLost);
            return Verdict::Absent;
        }
        let mut msg = Q::Message::default();
        // Peek itself can deliver sent callbacks; no ticket is open.
        let control = receipts.in_call(CallScope::ControlPeek, || {
            queue.peek(Peek::Control, &mut msg)
        });
        if !receipts.in_call(CallScope::AfterControlCheck, &current) {
            note(Rejection::ScopeLost);
            return Verdict::Absent;
        }
        // Do not dispatch lifecycle/control work from collection.
        if control {
            note(Rejection::ControlQueue);
            return Verdict::Mismatched;
        }
        if receipts.verdict() == Verdict::Mismatched {
            return Verdict::Mismatched;
        }
        let cursor = paired_delivery.filter(|delivery| {
            receipts
                .paired_delivery
                .as_deref()
                .is_some_and(|owned| std::ptr::eq(owned, *delivery))
                && delivery.status.get() == Some(DeliveryStatus::Unobserved)
                && matches!(delivery.cursor.get(), CursorWitness::Idle)
        });
        if let Some(delivery) = cursor {
            delivery.cursor.set(CursorWitness::Armed);
        }
        let input = receipts.in_call(CallScope::InputPeek, || queue.peek(Peek::Input, &mut msg));
        // Preserve the original post-Peek eligibility check and rejection
        // priority. Read a true result on early exit only for the same Peek's
        // witness. On the ordinary path reuse the existing field reads below.
        let observe_early_exit = || {
            if let Some(delivery) = cursor {
                delivery.finish_cursor_peek(|| {
                    if !input {
                        ReturnedInput::None
                    } else if !queue.owner_matches(&msg) {
                        ReturnedInput::Foreign
                    } else {
                        ReturnedInput::owned(queue.fields(&msg).message)
                    }
                });
            }
        };
        if !receipts.in_call(CallScope::AfterInputCheck, &current) {
            note(Rejection::ScopeLost);
            observe_early_exit();
            return Verdict::Absent;
        }
        if receipts.verdict() == Verdict::Mismatched {
            observe_early_exit();
            return Verdict::Mismatched;
        }
        if !input {
            if let Some(delivery) = cursor {
                delivery.finish_cursor_peek(|| ReturnedInput::None);
            }
            if receipts.verdict() == Verdict::Matched {
                return Verdict::Matched;
            }
            continue;
        }
        if !queue.owner_matches(&msg) {
            note(Rejection::ForeignInputWindow);
            if let Some(delivery) = cursor {
                delivery.finish_cursor_peek(|| ReturnedInput::Foreign);
            }
            return Verdict::Mismatched;
        }
        let at = queue.fields(&msg);
        if let Some(delivery) = cursor {
            delivery.finish_cursor_peek(|| ReturnedInput::owned(at.message));
        }
        if !matches!(at.message, 0x0100 | 0x0101) {
            // WM_KEYDOWN | WM_KEYUP (WinUser.h)
            note(Rejection::unexpected_input(at.message));
            return Verdict::Mismatched;
        }
        let ticket = std::ptr::from_ref(&msg).addr();
        if !receipts.open(ticket, at) {
            return Verdict::Mismatched;
        }
        // Never translate, repost, poll the driver, or run user code.
        queue.dispatch(&msg);
        receipts.close(ticket);
        if !receipts.in_call(CallScope::AfterDispatchCheck, &current) {
            note(Rejection::ScopeLost);
            return Verdict::Absent;
        }
        if receipts.verdict() == Verdict::Mismatched {
            return Verdict::Mismatched;
        }
    }
    if let Some(delivery) = paired_delivery {
        delivery.exhausted();
    }
    Verdict::Absent
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fields(up: bool) -> Fields {
        Fields {
            owner: 7,
            message: if up { 0x101 } else { 0x100 },
            wparam: 0x10,
            lparam: ((0x2a << 16) | 1 | if up { 0xc000_0000u32 } else { 0 }) as isize,
        }
    }
    fn collector() -> Collector {
        let c = Collector::new(19);
        c.bind(7);
        assert!(c.start());
        c
    }
    fn deliver(c: &Collector, at: Fields, source: bool, marker: usize) {
        assert!(c.open(11, at));
        if c.enter(at) {
            c.sourced(
                at,
                source.then_some(()).ok_or(ProvenanceRejection::Sent),
                marker,
            );
        }
        c.close(11);
    }

    mod cursor {
        use super::*;

        const CURSOR: Fields = Fields {
            owner: 7,
            message: 0x0020, // WM_SETCURSOR
            wparam: 7,
            lparam: 0x0200_0001, // WM_MOUSEMOVE | HTCLIENT, in their respective words
        };

        #[derive(Clone, Copy)]
        enum DuringPeek {
            Quiet,
            Cursor(Fields),
            VetoThenCursor,
            ReenterCursor,
        }

        #[derive(Default)]
        struct PeekEffects(std::cell::RefCell<Vec<&'static str>>);

        impl PeekEffects {
            fn push(&self, event: &'static str) {
                self.0.borrow_mut().push(event);
            }
        }

        struct WitnessQueue<'a> {
            c: &'a Collector,
            steps: &'a [(DuringPeek, Option<Fields>)],
            effects: &'a PeekEffects,
            address: usize,
        }

        impl ReceiptQueue for WitnessQueue<'_> {
            type Message = Option<Fields>;

            fn peek(&mut self, kind: Peek, msg: &mut Self::Message) -> bool {
                if matches!(kind, Peek::Control) {
                    self.effects.push("control");
                    return false;
                }
                self.effects.push("input");
                let (&(callback, returned), rest) = self.steps.split_first().expect("extra peek");
                self.steps = rest;
                let cursor = |at, reenter| {
                    if self
                        .c
                        .forward_default_query(at, true, || {
                            self.effects.push("admitted-default");
                            if reenter {
                                assert!(self.c.forward_default_query(at, true, || ()).is_none());
                                assert!(!self.c.enter(at));
                                self.effects.push("nested-ordinary-default");
                            }
                        })
                        .is_none()
                    {
                        assert!(!self.c.enter(at));
                        self.effects.push("ordinary-default");
                    }
                };
                match callback {
                    DuringPeek::Quiet => {}
                    DuringPeek::Cursor(at) => cursor(at, false),
                    DuringPeek::VetoThenCursor => {
                        assert!(!self.c.enter(Fields {
                            message: 0x0084,
                            ..CURSOR
                        }));
                        self.effects.push("prior-veto");
                        cursor(CURSOR, false);
                    }
                    DuringPeek::ReenterCursor => cursor(CURSOR, true),
                }
                self.address = std::ptr::from_mut(msg).addr();
                *msg = returned;
                returned.is_some()
            }

            fn owner_matches(&self, msg: &Self::Message) -> bool {
                self.effects.push("owner");
                msg.expect("only read a true input Peek").owner == 7
            }

            fn fields(&self, msg: &Self::Message) -> Fields {
                self.effects.push("fields");
                msg.expect("only read a true input Peek")
            }

            fn dispatch(&mut self, msg: &Self::Message) {
                self.effects.push("dispatch");
                assert_eq!(std::ptr::from_ref(msg).addr(), self.address);
                let at = msg.expect("only dispatch the returned message");
                assert!(self.c.enter(at));
                self.effects.push("source");
                self.c.sourced(at, Ok(()), 19);
            }
        }

        type WitnessRun = (Verdict, u8, Option<Rejection>, String, String);

        fn cursor_witness_run(
            steps: &[(DuringPeek, Option<Fields>)],
            lose_after_input: bool,
            exact_delivery: bool,
        ) -> WitnessRun {
            let delivery = Rc::new(PairedDelivery::default());
            let other = PairedDelivery::default();
            let c = Collector::paired(19, delivery.clone());
            c.bind(7);
            let effects = PeekEffects::default();
            let checks = Cell::new(0);
            let verdict = delivery.observe(|| {
                let verdict = collect_from_queue(
                    Some(&c),
                    Some(WitnessQueue {
                        c: &c,
                        steps,
                        effects: &effects,
                        address: 0,
                    }),
                    true,
                    || {
                        let n = checks.get();
                        checks.set(n + 1);
                        effects.push("check");
                        !lose_after_input || n != 2
                    },
                    Some(if exact_delivery { &*delivery } else { &other }),
                );
                assert!(!c.active.get() && c.route.get().is_none());
                assert_eq!(delivery.call_scope.get(), CallScope::Unattributed);
                assert!(c.forward_default_query(CURSOR, true, || ()).is_none());
                verdict
            });
            assert!(delivery.failure_line(true).is_none());
            (
                verdict,
                delivery.accepted_edges.get(),
                delivery.first_rejection.get(),
                delivery.failure_line(false).unwrap(),
                effects.0.into_inner().join(" "),
            )
        }

        fn assert_witness(line: &str, suffix: &str) {
            assert_eq!(
                line.split_once(" cursor_admitted=").map(|(_, tail)| tail),
                Some(suffix),
                "{line}"
            );
        }

        #[test]
        fn cursor_peek_witness_declined_shape_and_prior_veto() {
            let moved = Fields {
                message: 0x0200,
                ..CURSOR
            };
            let foreign = Fields { owner: 8, ..moved };
            let declined = Fields {
                wparam: 8,
                lparam: 0x00a0_0002,
                ..CURSOR
            };
            let (verdict, edges, rejection, line, effects) =
                cursor_witness_run(&[(DuringPeek::Cursor(declined), Some(moved))], false, true);
            assert_eq!(
                (verdict, edges, rejection),
                (Verdict::Mismatched, 0, Some(Rejection::CompetingCallback))
            );
            assert!(line.contains("callback_phase=NoTicket callback_class=Other callback_scope=InputPeek callback_message=0x0020"));
            assert_witness(
                &line,
                "false cursor_window=Foreign cursor_client=false cursor_trigger=NonclientMove cursor_extra_bits=false cursor_prior_veto=false cursor_peek=Move",
            );
            assert_eq!(
                effects,
                "check control check input ordinary-default check owner fields"
            );

            let (verdict, edges, rejection, line, effects) =
                cursor_witness_run(&[(DuringPeek::VetoThenCursor, Some(foreign))], true, true);
            assert_eq!(
                (verdict, edges, rejection),
                (Verdict::Absent, 0, Some(Rejection::CompetingCallback))
            );
            assert!(line.contains("callback_scope=InputPeek callback_message=0x0084"));
            assert_witness(
                &line,
                "false cursor_window=Same cursor_client=true cursor_trigger=Move cursor_extra_bits=false cursor_prior_veto=true cursor_peek=Foreign",
            );
            assert_eq!(
                effects,
                "check control check input prior-veto ordinary-default check owner"
            );
        }

        #[test]
        fn cursor_peek_witness_admitted_motion_and_cutoff() {
            let moved = Fields {
                message: 0x00a0,
                ..CURSOR
            };
            for (lose, expected, first) in [
                (false, Verdict::Mismatched, Rejection::NonclientMouseMove),
                (true, Verdict::Absent, Rejection::ScopeLost),
            ] {
                let (verdict, edges, rejection, line, effects) =
                    cursor_witness_run(&[(DuringPeek::Cursor(CURSOR), Some(moved))], lose, true);
                assert_eq!((verdict, edges, rejection), (expected, 0, Some(first)));
                assert_witness(
                    &line,
                    "true cursor_window=Same cursor_client=true cursor_trigger=Move cursor_extra_bits=false cursor_prior_veto=false cursor_peek=NonclientMove",
                );
                assert_eq!(
                    effects,
                    "check control check input admitted-default check owner fields"
                );
            }
        }

        #[test]
        fn cursor_peek_witness_first_false_and_exact_pair() {
            let moved = Fields {
                message: 0x0200,
                ..CURSOR
            };
            let (verdict, edges, rejection, line, effects) = cursor_witness_run(
                &[
                    (DuringPeek::Cursor(CURSOR), None),
                    (DuringPeek::Cursor(CURSOR), Some(moved)),
                ],
                false,
                true,
            );
            assert_eq!(
                (verdict, edges, rejection),
                (Verdict::Mismatched, 0, Some(Rejection::MouseMove))
            );
            assert_witness(
                &line,
                "true cursor_window=Same cursor_client=true cursor_trigger=Move cursor_extra_bits=false cursor_prior_veto=false cursor_peek=None",
            );
            assert_eq!(
                effects,
                "check control check input admitted-default check check control check input admitted-default check owner fields"
            );

            let pair = [
                (DuringPeek::Cursor(CURSOR), Some(fields(false))),
                (DuringPeek::Quiet, Some(fields(true))),
                (DuringPeek::Quiet, None),
            ];
            let (verdict, edges, rejection, line, effects) = cursor_witness_run(&pair, false, true);
            assert_eq!((verdict, edges, rejection), (Verdict::Matched, 2, None));
            assert_witness(
                &line,
                "true cursor_window=Same cursor_client=true cursor_trigger=Move cursor_extra_bits=false cursor_prior_veto=false cursor_peek=OwnedKey",
            );
            assert_eq!(
                effects,
                concat!(
                    "check control check input admitted-default check owner fields dispatch source check ",
                    "check control check input check owner fields dispatch source check ",
                    "check control check input check"
                )
            );
            let (verdict, edges, rejection, line_without_witness, other_effects) =
                cursor_witness_run(&pair, false, false);
            assert_eq!(
                (verdict, edges, rejection, other_effects),
                (Verdict::Matched, 2, None, effects)
            );
            assert_eq!(
                line_without_witness,
                "union_tap_host_delivery_v1 status=matched first_rejection=None accepted_edges=2"
            );
        }

        #[test]
        fn cursor_peek_witness_reentry_unavailable() {
            let (verdict, edges, rejection, line, effects) = cursor_witness_run(
                &[(DuringPeek::ReenterCursor, Some(fields(false)))],
                false,
                true,
            );
            assert_eq!(
                (verdict, edges, rejection),
                (Verdict::Mismatched, 0, Some(Rejection::CompetingCallback))
            );
            assert!(line.contains("callback_phase=DefaultCursorHandler callback_class=Other"));
            assert_witness(
                &line,
                "true cursor_window=Same cursor_client=true cursor_trigger=Move cursor_extra_bits=false cursor_prior_veto=false cursor_peek=Unavailable",
            );
            assert_eq!(
                effects,
                "check control check input admitted-default nested-ordinary-default check"
            );
        }

        struct Queue<'a, F> {
            c: &'a Collector,
            on_input: Option<F>,
            pending: &'a [Fields],
            source: Result<(), ProvenanceRejection>,
            marker: usize,
            dispatches: &'a Cell<u8>,
            peeked_at: usize,
        }

        impl<F: FnOnce()> ReceiptQueue for Queue<'_, F> {
            type Message = Option<Fields>;

            fn peek(&mut self, kind: Peek, msg: &mut Self::Message) -> bool {
                if matches!(kind, Peek::Control) {
                    return false;
                }
                if let Some(callback) = self.on_input.take() {
                    callback();
                }
                self.peeked_at = std::ptr::from_mut(msg).addr();
                *msg = self.pending.split_first().map(|(first, rest)| {
                    self.pending = rest;
                    *first
                });
                msg.is_some()
            }

            fn owner_matches(&self, msg: &Self::Message) -> bool {
                self.fields(msg).owner == 7
            }

            fn fields(&self, msg: &Self::Message) -> Fields {
                msg.expect("positive input peek")
            }

            fn dispatch(&mut self, msg: &Self::Message) {
                assert_eq!(std::ptr::from_ref(msg).addr(), self.peeked_at);
                let at = self.fields(msg);
                assert!(self.c.enter(at));
                self.c.sourced(at, self.source, self.marker);
                self.dispatches.set(self.dispatches.get() + 1);
            }
        }

        type Outcome = (
            Verdict,
            u8,
            u8,
            Option<Rejection>,
            Option<CallbackContext>,
            String,
        );

        fn input_exchange(
            callback: Option<(Fields, bool)>,
            queued: &[Fields],
            paired_owner: bool,
            lose_after_input: bool,
            (source, marker): (Result<(), ProvenanceRejection>, usize),
        ) -> Outcome {
            let delivery = Rc::new(PairedDelivery::default());
            let c = if paired_owner {
                Collector::paired(19, delivery.clone())
            } else {
                Collector::new(19)
            };
            c.bind(7);
            let defaults = Cell::new(0);
            let dispatches = Cell::new(0);
            let checks = Cell::new(0);
            let queue = Queue {
                c: &c,
                on_input: callback.map(|(at, live)| {
                    let (c, defaults) = (&c, &defaults);
                    move || {
                        let default = || {
                            assert_eq!(defaults.replace(1), 0);
                            (at, 73)
                        };
                        let result =
                            c.forward_default_query(at, live, default)
                                .unwrap_or_else(|| {
                                    assert!(!c.enter(at));
                                    default()
                                });
                        assert_eq!(result, (at, 73));
                        assert_eq!(c.edges.get(), 0, "a callback is not a keyboard receipt");
                        assert!(c.receipt.get().is_none());
                    }
                }),
                pending: queued,
                source,
                marker,
                dispatches: &dispatches,
                peeked_at: 0,
            };
            let verdict = delivery.observe(|| {
                collect_from_queue(
                    Some(&c),
                    Some(queue),
                    true,
                    || {
                        checks.set(checks.get() + 1);
                        !lose_after_input || checks.get() != 3
                    },
                    paired_owner.then_some(&*delivery),
                )
            });
            assert_eq!(defaults.get(), u8::from(callback.is_some()));
            assert_eq!(delivery.call_scope.get(), CallScope::Unattributed);
            assert!(!c.active.get() && c.route.get().is_none());
            (
                verdict,
                dispatches.get(),
                delivery.accepted_edges.get(),
                delivery.first_rejection.get(),
                delivery.first_callback.get(),
                delivery.failure_line(false).unwrap(),
            )
        }

        #[test]
        fn input_peek_preserves_exact_keyboard_pair() {
            let pair = [fields(false), fields(true)];
            for at in [None, Some((CURSOR, true))] {
                let (verdict, dispatches, edges, rejection, context, line) =
                    input_exchange(at, &pair, true, false, (Ok(()), 19));
                assert_eq!(
                    (verdict, dispatches, edges, rejection, context),
                    (Verdict::Matched, 2, 2, None, None),
                    "{line}"
                );
            }
        }

        #[test]
        fn input_peek_preserves_queued_movement_and_verifier_vetoes() {
            for (message, reason) in [
                (0x0200, Rejection::MouseMove),
                (0x00a0, Rejection::NonclientMouseMove),
                (0x0020, Rejection::UnexpectedInput),
            ] {
                let queued = [Fields { message, ..CURSOR }, fields(false), fields(true)];
                let (verdict, dispatches, edges, rejection, context, line) =
                    input_exchange(Some((CURSOR, true)), &queued, true, false, (Ok(()), 19));
                assert_eq!(
                    (verdict, dispatches, edges, rejection, context),
                    (Verdict::Mismatched, 0, 0, Some(reason), None),
                    "{line}"
                );
            }
            let pair = [fields(false), fields(true)];
            for (queued, lost, source, marker, expected, count, reason) in [
                (
                    &[][..],
                    false,
                    Ok(()),
                    19,
                    Verdict::Absent,
                    0,
                    Rejection::NoPair,
                ),
                (
                    &pair,
                    true,
                    Ok(()),
                    19,
                    Verdict::Absent,
                    0,
                    Rejection::ScopeLost,
                ),
                (
                    &pair,
                    false,
                    Err(ProvenanceRejection::Sent),
                    19,
                    Verdict::Mismatched,
                    1,
                    Rejection::Provenance(ProvenanceRejection::Sent),
                ),
                (
                    &pair,
                    false,
                    Ok(()),
                    20,
                    Verdict::Mismatched,
                    1,
                    Rejection::WrongMarker,
                ),
                (
                    &pair[1..],
                    false,
                    Ok(()),
                    19,
                    Verdict::Mismatched,
                    1,
                    Rejection::KeyTupleOrOrder,
                ),
            ] {
                let (verdict, dispatches, edges, rejection, context, line) =
                    input_exchange(Some((CURSOR, true)), queued, true, lost, (source, marker));
                assert_eq!(
                    (verdict, dispatches, edges, rejection, context),
                    (expected, count, 0, Some(reason), None),
                    "{line}"
                );
            }
        }

        #[test]
        fn input_peek_only_exempts_the_exact_live_paired_cursor_shape() {
            let pair = [fields(false), fields(true)];
            let shapes = [
                (8, 8, CURSOR.lparam),
                (0, 0, CURSOR.lparam),
                (7, 0, CURSOR.lparam),
                (7, 8, CURSOR.lparam),
                (7, 7, 0x0200_0002), // HTCAPTION
                (7, 7, 0x0200_fffe), // HTERROR
                (7, 7, 0x0201_0001), // WM_LBUTTONDOWN
                (7, 7, 0x0205_0001), // WM_RBUTTONUP
                (7, 7, 0x00a0_0001), // WM_NCMOUSEMOVE
                (7, 7, 1),           // menu mode
                #[cfg(target_pointer_width = "64")]
                (7, 7, 0x1_0200_0001), // noncanonical upper bits
                (7, 7, -1),
            ];
            let invalid = shapes.map(|(owner, wparam, lparam)| {
                (
                    Fields {
                        owner,
                        wparam,
                        lparam,
                        ..CURSOR
                    },
                    true,
                    true,
                )
            });
            for (at, live, paired_owner) in [
                (CURSOR, false, true),
                (CURSOR, true, false),
                (
                    Fields {
                        message: 0x8000,
                        ..CURSOR
                    },
                    true,
                    true,
                ),
            ]
            .into_iter()
            .chain(invalid)
            {
                let (verdict, dispatches, edges, rejection, context, line) =
                    input_exchange(Some((at, live)), &pair, paired_owner, false, (Ok(()), 19));
                assert_eq!(
                    (verdict, dispatches, edges),
                    (Verdict::Mismatched, 0, 0),
                    "{line}"
                );
                assert_eq!(
                    rejection,
                    paired_owner.then_some(Rejection::CompetingCallback)
                );
                assert_eq!(
                    context,
                    paired_owner.then_some(CallbackContext {
                        phase: CallbackPhase::NoTicket,
                        class: CallbackClass::Other,
                        no_ticket: Some((
                            CallScope::InputPeek,
                            (at.message < 0x0400).then_some(at.message as u16)
                        )),
                    })
                );
            }
        }

        #[test]
        fn rejects_outside_input_peek_and_during_ticket_or_sticky_fault() {
            for scope in [
                CallScope::Unattributed,
                CallScope::BeforeControlCheck,
                CallScope::ControlPeek,
                CallScope::AfterControlCheck,
                CallScope::AfterInputCheck,
                CallScope::AfterDispatchCheck,
            ] {
                let (c, delivery) = paired();
                c.in_call(scope, || {
                    assert_eq!(c.forward_default_query(CURSOR, true, || 73), None);
                    assert!(!c.enter(CURSOR));
                });
                assert_eq!(c.verdict(), Verdict::Mismatched);
                assert_eq!(
                    delivery.first_callback.get().unwrap().no_ticket,
                    Some((scope, Some(0x0020)))
                );
            }
            for mode in 0..6 {
                let (c, delivery) = paired();
                let key = fields(false);
                match mode {
                    0..=2 => {
                        assert!(c.open(11, key));
                        if mode > 0 {
                            assert!(c.enter(key));
                        }
                        if mode == 2 {
                            c.sourced(key, Ok(()), 19);
                        }
                    }
                    3 => assert!(!c.enter(CURSOR)), // rejected, still in route
                    4 => c.close(11),               // sticky bad state with no open route
                    5 => delivery.note(Rejection::CallbackUnwind), // sticky diagnostic, no route
                    _ => unreachable!(),
                }
                let prior = delivery.first_rejection.get();
                c.in_call(CallScope::InputPeek, || {
                    assert_eq!(
                        c.forward_default_query(CURSOR, true, || 73),
                        None,
                        "mode {mode}"
                    );
                    assert!(!c.enter(CURSOR));
                });
                assert_eq!(c.verdict(), Verdict::Mismatched);
                if prior.is_some() {
                    assert_eq!(delivery.first_rejection.get(), prior);
                }
                assert_eq!(delivery.accepted_edges.get(), 0);
            }
            let (c, _) = paired();
            c.stop();
            c.in_call(CallScope::InputPeek, || {
                assert_eq!(c.forward_default_query(CURSOR, true, || 73), None);
                assert!(!c.enter(CURSOR));
            });
        }

        #[test]
        fn nested_callbacks_reject_and_unwind_does_not_clear_the_fault() {
            for (outer, nested) in [
                (CURSOR, CURSOR),
                (CURSOR, icon_query()),
                (icon_query(), CURSOR),
                (CURSOR, fields(false)),
                (
                    CURSOR,
                    Fields {
                        message: 0x0010,
                        ..CURSOR
                    },
                ), // WM_CLOSE
                (
                    CURSOR,
                    Fields {
                        message: 0x8000,
                        ..CURSOR
                    },
                ),
            ] {
                let (c, delivery) = paired();
                let ordinary = Cell::new(None);
                c.in_call(CallScope::InputPeek, || {
                    assert_eq!(
                        c.forward_default_query(outer, true, || {
                            assert_eq!(c.forward_default_query(nested, true, || 73), None);
                            assert!(!c.enter(nested));
                            // The adapter takes its ordinary branch with the original arguments.
                            assert_eq!(ordinary.replace(Some(nested)), None);
                            assert_eq!(c.verdict(), Verdict::Mismatched);
                            73
                        }),
                        Some(73)
                    );
                    assert_eq!(c.forward_default_query(CURSOR, true, || 73), None);
                });
                assert_eq!(ordinary.get(), Some(nested));
                assert_eq!(delivery.accepted_edges.get(), 0);
                assert_eq!(
                    delivery.first_rejection.get(),
                    Some(Rejection::CompetingCallback)
                );
                let context = delivery.first_callback.get().unwrap();
                let expected_phase = if outer == CURSOR {
                    "DefaultCursorHandler"
                } else {
                    "DefaultIconHandler"
                };
                assert_eq!(format!("{:?}", context.phase), expected_phase);
                assert_eq!(
                    (context.class, context.no_ticket),
                    (CallbackClass::of(nested.message), None)
                );
            }

            let (c, delivery) = paired();
            c.in_call(CallScope::InputPeek, || {
                let fault = super::super::super::contain_callback(
                    || {
                        c.forward_default_query(CURSOR, true, || {
                            panic!("fixture unwind within cursor handler")
                        })
                    },
                    || c.callback_unwound(),
                );
                assert!(fault.is_none());
                // The cursor guard is gone, but the unwind stays sticky. The
                // pre-existing icon route remains independent of diagnostics.
                assert_eq!(c.forward_default_query(icon_query(), true, || 73), Some(73));
                assert_eq!(c.forward_default_query(CURSOR, true, || 73), None);
                assert!(!c.enter(CURSOR));
            });
            assert_eq!(delivery.call_scope.get(), CallScope::Unattributed);
            assert_eq!(
                delivery.first_rejection.get(),
                Some(Rejection::CallbackUnwind)
            );
            assert_eq!(delivery.first_callback.get(), None);
            assert_eq!(delivery.accepted_edges.get(), 0);
        }
    }

    #[test]
    fn no_ticket_routes_share_policy_but_not_attribution() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum At {
            Check(u8),
            Control,
            Input,
            Never,
        }

        #[derive(Clone, Copy)]
        struct Model<'a> {
            c: &'a Collector,
            fires: At,
            message: u32,
            dispatches: &'a Cell<u8>,
        }

        impl Model<'_> {
            fn callback(&self, at: At) {
                if at == self.fires {
                    let fields = Fields {
                        message: self.message,
                        owner: 927_135,
                        wparam: 351_927,
                        lparam: -719_351,
                    };
                    // Same receipt entry as WndProc, without its unrelated native work.
                    assert!(self.c.forward_default_query(fields, false, || ()).is_none());
                    assert!(!self.c.enter(fields));
                }
            }
        }

        impl ReceiptQueue for Model<'_> {
            type Message = Option<Fields>;

            fn peek(&mut self, kind: Peek, msg: &mut Self::Message) -> bool {
                match kind {
                    Peek::Control => {
                        self.callback(At::Control);
                        // A secondary queue rejection may follow the first callback.
                        self.fires == At::Control
                    }
                    Peek::Input => {
                        self.callback(At::Input);
                        let n = self.dispatches.get();
                        *msg = (n < 2).then(|| fields(n == 1));
                        msg.is_some()
                    }
                }
            }

            fn owner_matches(&self, msg: &Self::Message) -> bool {
                self.fields(msg).owner == 7
            }

            fn fields(&self, msg: &Self::Message) -> Fields {
                msg.expect("positive input peek")
            }

            fn dispatch(&mut self, msg: &Self::Message) {
                let f = self.fields(msg);
                assert!(self.c.enter(f));
                self.c.sourced(f, Ok(()), 19);
                self.dispatches.set(self.dispatches.get() + 1);
            }
        }

        let run = |fires, message, lose| {
            let delivery = Rc::new(PairedDelivery::default());
            let c = Collector::paired(19, delivery.clone());
            c.bind(7);
            let dispatches = Cell::new(0);
            let model = Model {
                c: &c,
                fires,
                message,
                dispatches: &dispatches,
            };
            let checks = Cell::new(0);
            let verdict = delivery.observe(|| {
                let verdict = collect_from_queue(
                    Some(&c),
                    Some(model),
                    true,
                    || {
                        let n = checks.get();
                        checks.set(n + 1);
                        model.callback(At::Check(n));
                        !(lose && n == 1)
                    },
                    Some(&delivery),
                );
                // Neither a late callback nor a later note can replace the first.
                assert!(!c.enter(fields(false)));
                if fires != At::Never {
                    delivery.note(Rejection::CallbackUnwind);
                }
                verdict
            });
            let line = delivery.failure_line(false).unwrap();
            eprintln!("{fires:?}: {line}");
            assert!(delivery.failure_line(true).is_none());
            (verdict, dispatches.get(), line)
        };
        let legacy = |verdict: &str, edges| {
            format!(
                "union_tap_host_delivery_v1 status={verdict} first_rejection=Some(CompetingCallback) accepted_edges={edges} callback_phase=NoTicket callback_class=Other"
            )
        };
        let cases = [
            (At::Check(0), 0x0084, "BeforeControlCheck", "0x0084"),
            (At::Control, 0x0020, "ControlPeek", "0x0020"),
            (At::Check(1), 0x0020, "AfterControlCheck", "0x0020"),
            (At::Input, 0x0020, "InputPeek", "0x0020"),
            (At::Check(2), 0x03ff, "AfterInputCheck", "0x03ff"),
            (At::Check(3), 0xffff_ffff, "AfterDispatchCheck", "redacted"),
            (At::Control, 0x0400, "ControlPeek", "redacted"),
        ];
        let mut observed = Vec::new();
        let mut expected = Vec::new();
        for (at, msg, scope, identity) in cases {
            let lose = msg == 0x0400;
            let (verdict, status) = if lose {
                (Verdict::Absent, "absent")
            } else {
                (Verdict::Mismatched, "mismatched")
            };
            let edges = u8::from(at == At::Check(3));
            let (actual, dispatches, line) = run(at, msg, lose);
            assert_eq!((actual, dispatches), (verdict, edges));
            let old = legacy(status, edges);
            assert_eq!(&line[..old.len()], old);
            assert!(
                !["927135", "351927", "719351", "ffffffff"]
                    .iter()
                    .any(|value| line.contains(value))
            );
            observed.push(line[old.len()..].to_owned());
            expected.push(format!(
                " callback_scope={scope} callback_message={identity}"
            ));
        }
        assert_eq!(
            run(At::Never, 0, false),
            (
                Verdict::Matched,
                2,
                "union_tap_host_delivery_v1 status=matched first_rejection=None accepted_edges=2"
                    .into()
            )
        );
        assert_eq!(
            observed, expected,
            "legacy receipt collapses out-of-ticket call boundaries"
        );
    }
    #[test]
    fn trial_receipts_exact_pair_and_no_repeat() {
        let c = collector();
        deliver(&c, fields(false), true, 19);
        assert_eq!(c.verdict(), Verdict::Absent);
        deliver(&c, fields(true), true, 19);
        assert_eq!(c.verdict(), Verdict::Matched);
        deliver(&c, fields(true), true, 19);
        assert_eq!(c.verdict(), Verdict::Mismatched);
    }
    #[test]
    fn trial_receipts_reject_wrong_owner_marker_source_scan_edge_order_and_repeat() {
        for mode in 0..10 {
            let c = collector();
            let mut at = fields(false);
            match mode {
                0 => at.owner += 1,
                1 => at.message = 0x104,
                2 => at.wparam = 0xa0,
                3 => at.lparam ^= 1 << 16,
                4 => at.lparam |= 1 << 24,
                5 => at.lparam |= 1 << 30,
                6 => at.lparam += 1,
                7 => at = fields(true),
                _ => {}
            }
            deliver(&c, at, mode != 8, if mode == 9 { 20 } else { 19 });
            assert_eq!(c.verdict(), Verdict::Mismatched, "mode {mode}");
        }
    }
    #[test]
    fn trial_receipts_sent_direct_nested_and_wrong_ticket_cannot_claim() {
        for mode in 0..5 {
            let c = collector();
            let at = fields(false);
            if mode != 0 {
                assert!(c.open(11, at));
            }
            assert_eq!(c.enter(at), mode != 0);
            match mode {
                0 => {}
                1 => {
                    assert!(!c.enter(at));
                    c.sourced(at, Ok(()), 19);
                }
                2 => c.sourced(at, Err(ProvenanceRejection::Sent), 19),
                _ => c.sourced(at, Ok(()), 19),
            }
            c.close(if mode == 3 { 12 } else { 11 });
            if mode == 4 {
                assert!(!c.enter(at));
            }
            assert_eq!(c.verdict(), Verdict::Mismatched, "mode {mode}");
        }
    }
    #[test]
    fn trial_receipts_no_collection_before_start_or_on_invalid_configuration() {
        let c = Collector::new(19);
        c.bind(7);
        assert!(!c.enter(fields(false)));
        assert_eq!(c.verdict(), Verdict::Absent);
        let c = Collector::new(0);
        c.bind(7);
        assert!(!c.start());
        let c = Collector::new(19);
        assert!(!c.start());
        let c = collector();
        assert!(!c.start());
    }

    fn paired() -> (Collector, Rc<PairedDelivery>) {
        let delivery = Rc::new(PairedDelivery::default());
        let c = Collector::paired(19, delivery.clone());
        c.bind(7);
        delivery.begin();
        assert!(c.start());
        (c, delivery)
    }

    fn icon_query() -> Fields {
        Fields {
            owner: 7,
            message: 0x007f, // WM_GETICON (WinUser.h)
            wparam: 0,       // ICON_SMALL
            lparam: 96,      // scalar icon DPI
        }
    }

    #[test]
    fn paired_icon_query_alone_is_not_a_receipt_or_rejection() {
        let (c, delivery) = paired();
        for (selector, dpi) in [(0, 96), (1, 0), (2, 144)] {
            let query = Fields {
                wparam: selector,
                lparam: dpi,
                ..icon_query()
            };
            assert_eq!(c.forward_default_query(query, true, || 73), Some(73));
            assert_eq!(c.verdict(), Verdict::Absent, "selector {selector}");
            assert_eq!(delivery.first_rejection.get(), None);
            assert_eq!(delivery.accepted_edges.get(), 0);
            assert!(c.route.get().is_none() && !c.checking.get() && c.receipt.get().is_none());
        }
    }

    #[test]
    fn paired_icon_query_between_tickets_does_not_poison_an_exact_pair() {
        let (c, delivery) = paired();
        deliver(&c, fields(false), true, 19);
        assert_eq!(delivery.accepted_edges.get(), 1);
        assert_eq!(c.forward_default_query(icon_query(), true, || 73), Some(73));
        assert_eq!(c.verdict(), Verdict::Absent);
        deliver(&c, fields(true), true, 19);
        assert_eq!(c.forward_default_query(icon_query(), true, || 73), Some(73));
        assert_eq!(c.verdict(), Verdict::Matched);
        assert_eq!(delivery.first_rejection.get(), None);
        assert_eq!(delivery.accepted_edges.get(), 2);
    }

    #[test]
    fn paired_icon_query_default_callback_does_not_exempt_nested_query() {
        let (c, delivery) = paired();
        let mut forwarded = 0;
        let result = c.forward_default_query(icon_query(), true, || {
            forwarded += 1;
            // Same callback routing as WndProc; only the default procedure is modeled.
            if c.forward_default_query(icon_query(), true, || {
                forwarded += 1;
            })
            .is_none()
            {
                assert!(!c.enter(icon_query()));
                forwarded += 1; // Rejected receipt admission still forwards the native message.
            }
            71
        });
        assert_eq!(result, Some(71));
        assert_eq!(forwarded, 2);
        assert_eq!(c.verdict(), Verdict::Mismatched);
        assert_eq!(
            delivery.first_rejection.get(),
            Some(Rejection::CompetingCallback)
        );
        assert_eq!(delivery.accepted_edges.get(), 0);
    }

    #[test]
    fn paired_icon_query_default_callback_guard_clears_on_unwind() {
        let (c, delivery) = paired();
        let fault = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            c.forward_default_query(icon_query(), true, || panic!("fixture unwind"));
        }));
        assert!(fault.is_err());
        // Only test the lifetime of the guard here, not the outer WndProc panic path.
        assert_eq!(c.forward_default_query(icon_query(), true, || 37), Some(37));
        assert_eq!(c.verdict(), Verdict::Absent);
        assert_eq!(delivery.first_rejection.get(), None);
    }

    #[test]
    fn competing_callback_receipt_distinguishes_first_phase_and_class() {
        for (phase, class) in [
            ("NoTicket", "Lifecycle"),
            ("CheckingSource", "KeyMessage"),
            ("AfterClaim", "Other"),
            ("DefaultIconHandler", "IconQuery"),
            ("SourceReturn", "KeyMessage"),
        ] {
            let (c, delivery) = paired();
            let down = fields(false);
            match phase {
                "NoTicket" => {
                    assert!(!c.enter(Fields {
                        message: 0x0010,
                        ..down
                    })); // WM_CLOSE
                }
                "CheckingSource" | "AfterClaim" => {
                    assert!(c.open(11, down));
                    assert!(c.enter(down));
                    if phase == "AfterClaim" {
                        c.sourced(down, Ok(()), 19);
                    }
                    let at = if phase == "AfterClaim" {
                        Fields {
                            message: 0x8000,
                            ..down
                        }
                    } else {
                        down
                    };
                    assert!(!c.enter(at));
                    c.close(11);
                }
                "DefaultIconHandler" => {
                    assert_eq!(
                        c.forward_default_query(icon_query(), true, || {
                            assert!(!c.enter(icon_query()));
                            11
                        }),
                        Some(11)
                    );
                }
                "SourceReturn" => c.sourced(down, Ok(()), 19),
                _ => unreachable!(),
            }
            // A subsequent callback must not overwrite the first observation.
            c.sourced(down, Ok(()), 19);
            c.stop();
            assert_eq!(delivery.complete(c.verdict()), Verdict::Mismatched);
            assert!(delivery.failure_line(true).is_none());
            let scope = if phase == "NoTicket" {
                " callback_scope=Unattributed callback_message=0x0010"
            } else {
                ""
            };
            assert_eq!(delivery.failure_line(false).as_deref(), Some(format!(
                "union_tap_host_delivery_v1 status=mismatched first_rejection=Some(CompetingCallback) accepted_edges=0 callback_phase={phase} callback_class={class}{scope}"
            ).as_str()));
        }
    }

    #[test]
    fn competing_callback_context_cannot_attach_to_an_earlier_unrelated_rejection() {
        let (c, delivery) = paired();
        delivery.note(Rejection::ControlQueue);
        assert!(!c.enter(fields(false)));
        assert_eq!(delivery.complete(c.verdict()), Verdict::Mismatched);
        assert_eq!(
            delivery.failure_line(false).as_deref(),
            Some(
                "union_tap_host_delivery_v1 status=mismatched first_rejection=Some(ControlQueue) accepted_edges=0"
            )
        );
    }

    #[test]
    fn paired_icon_query_cannot_survive_any_phase_of_an_open_dispatch_slot() {
        for (phase, reason) in [
            Rejection::DispatchFields,
            Rejection::CompetingCallback,
            Rejection::CompetingCallback,
        ]
        .into_iter()
        .enumerate()
        {
            let (c, delivery) = paired();
            let at = fields(false);
            assert!(c.open(11, at));
            if phase > 0 {
                assert!(c.enter(at));
            }
            if phase == 2 {
                c.sourced(at, Ok(()), 19);
            }
            assert_eq!(c.forward_default_query(icon_query(), true, || 73), None);
            assert!(!c.enter(icon_query()));
            if phase == 1 {
                c.sourced(at, Ok(()), 19);
            }
            c.close(11);
            assert_eq!(c.verdict(), Verdict::Mismatched, "phase {phase}");
            assert_eq!(delivery.first_rejection.get(), Some(reason));
            assert_eq!(delivery.accepted_edges.get(), 0);
        }
    }

    #[test]
    fn paired_icon_query_requires_exact_live_owner_and_scalar_shape() {
        let query = icon_query();
        for (at, live) in [
            (query, false),
            (Fields { owner: 8, ..query }, true),
            (Fields { wparam: 3, ..query }, true),
            (
                Fields {
                    lparam: -1,
                    ..query
                },
                true,
            ),
        ] {
            let (c, delivery) = paired();
            assert_eq!(c.forward_default_query(at, live, || 73), None);
            assert!(!c.enter(at));
            assert_eq!(c.verdict(), Verdict::Mismatched);
            assert_eq!(
                delivery.first_rejection.get(),
                Some(Rejection::CompetingCallback)
            );
            assert_eq!(delivery.accepted_edges.get(), 0);
        }
        let local = collector();
        assert_eq!(local.forward_default_query(query, true, || 73), None);
        assert!(!local.enter(query));
        assert_eq!(local.verdict(), Verdict::Mismatched);
    }

    #[test]
    fn paired_callback_policy_keeps_lifecycle_keys_and_unknown_traffic_strict() {
        // WinUser.h: creation, activation, focus, close, session/power and
        // destruction; plus paint, icon mutation, input and unknown traffic.
        for message in [
            0x0081, 0x0006, 0x001c, 0x0086, 0x0008, 0x0010, 0x0112, 0x02b1, 0x0218, 0x0002, 0x0082,
            0x000f, 0x0080, 0x0200, 0x00a0, 0x00ff, 0x0100, 0x0101, 0x0104, 0x0105, 0x0000, 0x8000,
        ] {
            for open in [false, true] {
                let (c, delivery) = paired();
                if open {
                    assert!(c.open(11, fields(false)));
                }
                let at = Fields {
                    message,
                    ..icon_query()
                };
                assert_eq!(c.forward_default_query(at, true, || 73), None);
                assert!(!c.enter(at), "message {message:#x}");
                if open {
                    c.close(11);
                }
                assert_eq!(c.verdict(), Verdict::Mismatched);
                assert_eq!(
                    delivery.first_rejection.get(),
                    Some(if open {
                        Rejection::DispatchFields
                    } else {
                        Rejection::CompetingCallback
                    })
                );
                assert_eq!(delivery.accepted_edges.get(), 0);
            }
        }
    }

    #[test]
    fn paired_receipt_provenance_is_distinct_and_not_overwritten_by_close_or_late_source() {
        for reason in [
            ProvenanceRejection::Sent,
            ProvenanceRejection::Unavailable,
            ProvenanceRejection::NotKeyboard,
            ProvenanceRejection::WrongOrigin,
        ] {
            let (c, delivery) = paired();
            let at = fields(false);
            assert!(c.open(11, at));
            assert!(c.enter(at));
            c.sourced(at, Err(reason), 0);
            c.close(11);
            assert_eq!(c.verdict(), Verdict::Mismatched);
            c.sourced(at, Ok(()), 19);
            c.stop();
            assert!(!c.enter(at));
            assert_eq!(
                delivery.first_rejection.get(),
                Some(Rejection::Provenance(reason))
            );
            assert_eq!(delivery.accepted_edges.get(), 0);
        }
    }

    #[test]
    fn paired_receipt_reentrant_callback_beats_later_source_and_ticket_cleanup() {
        let (c, delivery) = paired();
        let at = fields(false);
        assert!(c.open(11, at));
        assert!(c.enter(at));
        assert!(!c.enter(at));
        c.sourced(at, Err(ProvenanceRejection::Unavailable), 0);
        c.close(11);
        delivery.note(Rejection::CallbackUnwind);
        c.stop();
        assert_eq!(c.verdict(), Verdict::Mismatched);
        assert_eq!(
            delivery.first_rejection.get(),
            Some(Rejection::CompetingCallback)
        );
    }

    #[test]
    fn paired_receipt_distinguishes_ticket_dispatch_marker_tuple_and_extra_edge() {
        for (index, reason) in [
            Rejection::TicketOpen,
            Rejection::TicketClose,
            Rejection::DispatchUnclaimed,
            Rejection::DispatchFields,
            Rejection::WrongOwner,
            Rejection::WrongMarker,
            Rejection::KeyTupleOrOrder,
            Rejection::ExtraEdge,
            Rejection::MissingReceipt,
        ]
        .into_iter()
        .enumerate()
        {
            let (c, delivery) = paired();
            let at = fields(false);
            match index {
                0 => assert!(!c.open(0, at)),
                1 => {
                    assert!(c.open(11, at));
                    assert!(c.enter(at));
                    c.sourced(at, Ok(()), 19);
                    c.close(12);
                }
                2 => {
                    assert!(c.open(11, at));
                    c.close(11);
                }
                3 => {
                    assert!(c.open(11, at));
                    assert!(!c.enter(fields(true)));
                    c.close(11);
                }
                4 => deliver(&c, Fields { owner: 8, ..at }, true, 19),
                5 => deliver(&c, at, true, 20),
                6 => deliver(&c, fields(true), true, 19),
                7 => {
                    deliver(&c, at, true, 19);
                    deliver(&c, fields(true), true, 19);
                    assert_eq!(c.verdict(), Verdict::Matched);
                    deliver(&c, fields(true), true, 19);
                }
                8 => {
                    assert!(c.open(11, at));
                    assert!(c.enter(at));
                    c.sourced(at, Ok(()), 19);
                    c.receipt.take(); // synthesize a missing receipt in a claimed slot
                    c.close(11);
                }
                _ => unreachable!(),
            }
            assert_eq!(c.verdict(), Verdict::Mismatched);
            assert_eq!(delivery.first_rejection.get(), Some(reason));
            assert_eq!(
                delivery.accepted_edges.get(),
                if index == 7 { 2 } else { 0 }
            );
        }
    }

    #[test]
    fn paired_receipt_absence_partial_and_late_scope_loss_keep_status_separate() {
        for reason in [
            Rejection::NoPair,
            Rejection::ScopeLost,
            Rejection::QueueLimit,
        ] {
            let (c, delivery) = paired();
            deliver(&c, fields(false), true, 19);
            assert_eq!(c.verdict(), Verdict::Absent);
            delivery.note(reason);
            c.stop();
            assert!(!c.enter(fields(true)));
            assert_eq!(delivery.complete(Verdict::Absent), Verdict::Absent);
            delivery.note(Rejection::CallbackUnwind);
            assert_eq!(
                delivery.failure_line(false).unwrap(),
                format!(
                    "union_tap_host_delivery_v1 status=absent first_rejection=Some({reason:?}) accepted_edges=1"
                )
            );
        }
        let (c, delivery) = paired();
        deliver(&c, fields(false), true, 19);
        deliver(&c, fields(true), true, 20);
        assert_eq!(c.verdict(), Verdict::Mismatched);
        delivery.note(Rejection::ScopeLost);
        c.stop();
        delivery.complete(Verdict::Absent);
        assert_eq!(
            delivery.failure_line(false).unwrap(),
            "union_tap_host_delivery_v1 status=absent first_rejection=Some(WrongMarker) accepted_edges=1"
        );
    }

    #[test]
    fn paired_receipt_queue_buckets_keep_pointer_moves_rejected() {
        for reason in [
            Rejection::ControlQueue,
            Rejection::ForeignInputWindow,
            Rejection::unexpected_input(0x0200),
            Rejection::unexpected_input(0x00a0),
            Rejection::unexpected_input(0x0201),
        ] {
            let (c, delivery) = paired();
            delivery.note(reason);
            c.stop();
            delivery.complete(Verdict::Mismatched);
            assert_eq!(delivery.first_rejection.get(), Some(reason));
            assert_eq!(delivery.accepted_edges.get(), 0);
        }
        assert_eq!(Rejection::unexpected_input(0x0200), Rejection::MouseMove);
        assert_eq!(
            Rejection::unexpected_input(0x00a0),
            Rejection::NonclientMouseMove
        );
        assert_eq!(
            Rejection::unexpected_input(0x0201),
            Rejection::UnexpectedInput
        );
    }

    #[test]
    fn paired_receipt_only_reports_failed_runs_with_actual_observation_entry() {
        let delivery = PairedDelivery::default();
        assert_eq!(delivery.failure_line(false), None);
        delivery.begin();
        assert_eq!(
            delivery.failure_line(false).unwrap(),
            "union_tap_host_delivery_v1 status=unobserved first_rejection=None accepted_edges=0"
        );
        let (c, delivery) = paired();
        deliver(&c, fields(false), true, 19);
        deliver(&c, fields(true), true, 19);
        assert_eq!(c.verdict(), Verdict::Matched);
        c.stop();
        delivery.complete(c.verdict());
        assert_eq!(delivery.failure_line(true), None);
        assert_eq!(
            delivery.failure_line(false).unwrap(),
            "union_tap_host_delivery_v1 status=matched first_rejection=None accepted_edges=2"
        );
    }
}
