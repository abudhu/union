// Included once by probe.m, after the focus mailbox and viewer declarations.
// Only the explicit input lab and paired control window own this delegate. Events never
// retain a Rust address; the main thread copies one bounded turn after dispatch.
typedef struct {
    uint32_t kind, code, modifiers, scalar;
    int32_t x, y, dx, dy;
} ImageEvent;
typedef struct {
    uint64_t owned, returning, waiting;
    uint32_t count, hasPrior, restoreAttempted, restoreRequested;
    uint32_t resumed, keyWindowLosses, pauseCut;
    ImageEvent events[64];
} ImageBatch;

typedef enum {
    ImageOutside, ImageBlocked, ImageActivating, ImageOwned, ImageReturning, ImageWaiting,
    ImagePaused, ImageClickable, ImageClickDown
} ImagePhase;
typedef struct {
    ImagePhase phase;
    uint64_t episode;
    UnionFocusStamp stamp;
    NSTimeInterval deadline;
} ImageFocus;

// A crossing during settlement is permanent evidence against the old return,
// even when a subsequent observation in the same pump is outside again.
static void image_observe(ImageFocus *focus, BOOL valid, BOOL owned, BOOL inside,
                          BOOL buttons, UnionFocusStamp stamp, NSTimeInterval now) {
    // A veto, menu, resize or new picture must not turn an explicit pause
    // into an ordinary disarmed viewport. Only a clean exit or menu rearm can.
    if (focus->phase == ImagePaused) return;
    if (!valid) { focus->phase = ImageBlocked; return; }
    if (focus->phase == ImageBlocked || focus->phase == ImageOutside) {
        if (inside && buttons) focus->phase = ImageBlocked;
        else if (!inside && !buttons) focus->phase = ImageOutside;
        return;
    }
    if (stamp.foreign != focus->stamp.foreign) { focus->phase = ImageBlocked; return; }
    if (focus->phase == ImageActivating) {
        if (!inside || buttons || now >= focus->deadline) focus->phase = ImageBlocked;
        else if (owned) {
            focus->phase = ImageOwned;
            focus->stamp = stamp;
        }
        return;
    }
    if (!owned || stamp.epoch != focus->stamp.epoch) focus->phase = ImageBlocked;
    else if (focus->phase == ImageClickable || focus->phase == ImageClickDown) {
        if (!inside) focus->phase = buttons || focus->phase == ImageClickDown ? ImageBlocked : ImageOutside;
    } else if (focus->phase == ImageWaiting) {
        if (buttons) focus->phase = ImageBlocked;
        else if (!inside) focus->phase = ImageOutside;
    } else if (focus->phase == ImageReturning) {
        if (buttons || now >= focus->deadline) focus->phase = ImageBlocked;
        else if (inside) focus->phase = ImageOutside; // A fresh move may start a new episode.
    } else if (!inside) {
        focus->phase = buttons ? ImageBlocked : ImageReturning;
        focus->deadline = now + 0.25;
    }
}

// Preserve only the already-active local hover. No AppKit activation or
// synthetic movement. A new episode cannot forward anything before its ACK.
static void image_wait(ImageFocus *focus, uint64_t previous, BOOL idle) {
    if (focus->phase == ImagePaused) return;
    if (focus->phase == ImageWaiting && idle) return;
    if (focus->phase == ImageOwned && previous && previous == focus->episode && idle)
        focus->phase = ImageWaiting;
    else focus->phase = ImageBlocked;
}

static BOOL image_resume(ImageFocus *focus) {
    if (focus->phase != ImageWaiting || focus->episode == UINT64_MAX) return NO;
    focus->episode++;
    focus->phase = ImageOwned;
    return YES;
}

// Waiting still observes the existing owner, but a new crossing must
// originate after the picture became fresh, not during the paused interval.
static BOOL image_can_enter(BOOL showing, BOOL waiting, NSTimeInterval shownAt, NSTimeInterval eventAt) {
    return showing && !waiting && eventAt >= shownAt;
}

// One legacy line is one detent; precise deltas are points (40 per detent).
// Preserve the OS scroll preference, retaining sub-unit residues per episode.
static BOOL image_scroll(double delta, BOOL precise, double *residue, int32_t *units) {
    double scaled = delta * (precise ? 3.0 : 120.0) + *residue;
    if (!isfinite(scaled) || fabs(scaled) > 12000) return NO;
    *units = (int32_t)scaled;
    *residue = scaled - *units;
    return YES;
}

// AppKit positive X scrolls left, Windows positive HWHEEL scrolls right.
static BOOL image_wheels(double x, double y, BOOL precise, double *rx, double *ry, ImageEvent *event) {
    return image_scroll(-x, precise, rx, &event->dx) && image_scroll(y, precise, ry, &event->dy);
}

@interface UnionImageInput : UnionDisplay {
@public
    NSWindow *window;
    UnionKeyboardView *view;
    NSRunningApplication *current, *prior;
    UnionFocusTransitions *mailbox;
    id observer, resignObserver;
    NSRect layoutAtEntry;
    NSTrackingArea *tracking;
    ImageMap map;
    ImageFocus focus;
    ImageBatch batch;
    uint64_t ready, resumedEpisode;
    uint32_t keyWindowLosses;
    uint8_t localCursor;
    BOOL showing, scrolling, pauseDown, resuming, waitingForPicture, waitingForRestart, localClick;
    BOOL drainPending;
    BOOL awaitingDesktopEntry;
    CATextLayer *handoffNotice;
    BOOL openMoonlightPending, handoffReported;
    // The keyboard client drops its ledger on cancellation, not physical up.
    uint64_t heldKeys[2];
    BOOL pausePointKnown;
    NSPoint pausePoint;
    NSInteger clickNumber;
    NSTimeInterval shownAt, armedAt, rearmUntil, clickAt;
    double residueX, residueY;
}
- (void)sample;
- (BOOL)dispatch:(NSEvent *)event;
- (void)invalidate;
@end

// Offer only the local app, never a URL or command supplied by the host.
static NSURL *moonlight_application(void) {
    NSBundle *app = [NSBundle bundleWithPath:@"/Applications/Moonlight.app"];
    return [app.bundleIdentifier isEqualToString:@"com.moonlight-stream.Moonlight"] ? app.bundleURL : nil;
}

@implementation UnionImageInput
- (NSMenu *)installInMenu:(NSMenu *)main {
    NSMenu *menu = [super installInMenu:main];
    [menu addItem:NSMenuItem.separatorItem];
    [menu addItemWithTitle:@"Pause for Another App" action:@selector(pauseForAnotherApp:) keyEquivalent:@""].target = self;
    if (moonlight_application())
        [menu addItemWithTitle:@"Pause and Open Moonlight" action:@selector(pauseForMoonlight:) keyEquivalent:@""].target = self;
    NSMenuItem *resume = [menu addItemWithTitle:@"Resume Control on Next Move"
                                        action:@selector(rearmControl:) keyEquivalent:@""];
    resume.target = self;
    return menu;
}
- (void)menuWillOpen:(NSMenu *)menu { (void)menu; [self invalidate]; }
- (void)pauseControl {
    openMoonlightPending = NO;
    // This cut survives invalidation and even a same-turn clean exit.
    pausePointKnown = NO;
    batch.pauseCut = 1;
    focus.phase = ImagePaused;
    [self invalidate];
}
- (void)pauseForAnotherApp:(id)sender {
    (void)sender;
    handoffReported = NO;
    [self pauseControl];
    if (handoffNotice) return;
    handoffNotice = [CATextLayer layer];
    handoffNotice.actions = @{@"bounds":NSNull.null, @"position":NSNull.null, @"hidden":NSNull.null,
                              @"contentsScale":NSNull.null, kCAOnOrderIn:NSNull.null, kCAOnOrderOut:NSNull.null};
    handoffNotice.zPosition = 3;
    handoffNotice.backgroundColor = [NSColor colorWithWhite:0.08 alpha:0.92].CGColor;
    handoffNotice.foregroundColor = NSColor.whiteColor.CGColor;
    handoffNotice.cornerRadius = 10;
    handoffNotice.fontSize = 15;
    handoffNotice.alignmentMode = kCAAlignmentCenter;
    handoffNotice.wrapped = YES;
    handoffNotice.string = @"Input and clipboard paused\nDisplay → Resume Control on Next Move";
    [self refresh];
}
- (void)pauseForMoonlight:(id)sender {
    [self pauseForAnotherApp:sender];
    openMoonlightPending = YES;
}
- (void)openMoonlight {
    NSURL *app = moonlight_application();
    if (app) [NSWorkspace.sharedWorkspace openApplicationAtURL:app
        configuration:NSWorkspaceOpenConfiguration.configuration completionHandler:nil];
    else NSBeep();
}
- (void)refresh {
    [super refresh];
    if (!handoffNotice) return;
    CALayer *backing = view.layer;
    if (handoffNotice.superlayer != backing) [backing addSublayer:handoffNotice];
    if (handoffNotice.hidden != (desktopMask != nil)) handoffNotice.hidden = desktopMask != nil;
    CGFloat scale = window.backingScaleFactor;
    if (handoffNotice.contentsScale != scale) handoffNotice.contentsScale = scale;
    NSRect bounds = view.bounds;
    CGFloat width = MIN(360, MAX(0, NSWidth(bounds) - 16));
    CGFloat height = width < 320 ? 68 : 44;
    NSRect frame = NSMakeRect(round(NSMidX(bounds) - width / 2),
        view.flipped ? NSMinY(bounds) + 12 : NSMaxY(bounds) - height - 12, width, height);
    if (!NSEqualRects(handoffNotice.frame, frame)) handoffNotice.frame = frame;
}
- (void)rearmControl:(id)sender {
    (void)sender;
    if (desktopMask) return;
    openMoonlightPending = NO;
    // A full-screen picture may have no reachable outside edge. The gesture
    // itself never enters, activates, grants control or forwards a click.
    [self invalidate];
    shownAt = NSProcessInfo.processInfo.systemUptime;
    if (window.keyWindow && matched && !transitioning) rearmUntil = shownAt + 5;
}
// Values are the local ABI of union_core::wire::CursorShape. AppKit moves
// the pointer independently; never warp, hide or install a global event tap.
- (void)updateCursor:(uint8_t)shape {
    if (!shape && !localCursor) return;
    NSCursor *cursor;
    switch (shape) {
        case 2: cursor = NSCursor.IBeamCursor; break;
        case 3: cursor = NSCursor.pointingHandCursor; break;
        case 4: cursor = NSCursor.crosshairCursor; break;
        case 5: cursor = NSCursor.resizeLeftRightCursor; break;
        case 6: cursor = NSCursor.resizeUpDownCursor; break;
        case 7: cursor = NSCursor.operationNotAllowedCursor; break;
        default: cursor = NSCursor.arrowCursor; break;
    }
    if (NSApp.active && NSCursor.currentCursor != cursor) [cursor set];
    localCursor = shape;
}
- (void)invalidate {
    awaitingDesktopEntry = NO;
    if (focus.phase != ImagePaused) focus.phase = ImageBlocked;
    if (view.layer.borderWidth) view.layer.borderWidth = 0;
    rearmUntil = 0;
    [self updateCursor:0];
    prior = nil;
    batch.count = 0;
    ready = 0;
    resuming = drainPending = NO;
    if (view.acceptingKeys) [view cancelKeys];
}
- (void)windowDidChangeOcclusionState:(NSNotification *)note {
    (void)note;
    if (!(window.occlusionState & NSWindowOcclusionStateVisible)) [self invalidate];
}
- (void)windowDidResignKey:(NSNotification *)note {
    (void)note;
    // Count actual AppKit notifications during control/renewal, not a
    // cooperative handoff or every pump while another window is key.
    if (focus.phase == ImageOwned || focus.phase == ImageWaiting) ++keyWindowLosses;
    pauseDown = NO;
    [self invalidate];
}
- (BOOL)stillHeld:(CGKeyCode)code {
    return CGEventSourceKeyState(kCGEventSourceStateCombinedSessionState, code);
}
- (void)reconcileHeldKeys {
    // AppKit menu tracking or another app may consume a release. Only check keys whose
    // down edge we already received in this window, never scan the keyboard.
    for (unsigned word = 0; word < 2; ++word) {
        for (uint64_t mask = heldKeys[word]; mask; mask &= mask - 1) {
            unsigned bit = __builtin_ctzll(mask);
            CGKeyCode code = (CGKeyCode)(word * 64 + bit);
            if (![self stillHeld:code]) {
                heldKeys[word] &= ~(UINT64_C(1) << bit);
                if (code == focus_escape_key_code) pauseDown = NO;
            }
        }
    }
}
- (void)windowDidBecomeKey:(NSNotification *)note { (void)note; [self reconcileHeldKeys]; }
- (void)menuDidClose:(NSMenu *)menu { (void)menu; [self reconcileHeldKeys]; }
- (void)observePauseAt:(NSPoint)screen outside:(BOOL)outside {
    if (handoffNotice) return; // Only an explicit menu rearm may end a handoff.
    // A mode switch can put a stationary pointer in the letterbox. Require
    // motion under the new mapping, not just a new hit-test result.
    if (pausePointKnown && outside && !NSEqualPoints(screen, pausePoint)) focus.phase = ImageOutside;
    pausePointKnown = YES;
    pausePoint = screen;
}
- (void)windowWillMove:(NSNotification *)note { (void)note; [self invalidateMapping]; }
- (void)windowDidMove:(NSNotification *)note { (void)note; [self invalidateMapping]; }
- (void)windowWillStartLiveResize:(NSNotification *)note { (void)note; [self invalidateMapping]; }
- (void)invalidateMapping {
    [super invalidateMapping];
    pausePointKnown = NO;
    [self invalidate];
    shownAt = NSProcessInfo.processInfo.systemUptime;
    scrolling = NO;
    residueX = residueY = 0;
}
- (ImagePoint)point:(NSPoint)location {
    NSRect bounds = view.bounds;
    NSPoint p = [view convertPoint:location fromView:nil];
    return display_point(layout, map, p.x - NSMinX(bounds),
                         view.flipped ? p.y - NSMinY(bounds) : NSMaxY(bounds) - p.y);
}
- (BOOL)keyboardIdle {
    return !pauseDown && !heldKeys[0] && !heldKeys[1] && [view idleForHover];
}
- (void)waitForPicture {
    // A second gap can interrupt a renewal before its ACK. In that case
    // the strict pre-green drain has been guarding this episode throughout;
    // an ordinary entry without a previous grant has no such evidence.
    if (waitingForRestart) {
        prior = nil;
        rearmUntil = 0;
    }
    // A local focus click also uses the strict pre-green drain. It is
    // not an automatic renewal of a previously granted hover.
    BOOL click = resuming && resumedEpisode != focus.episode;
    image_wait(&focus, resuming ? focus.episode : ready, !click && [self keyboardIdle]);
    resuming = NO;
    if (focus.phase == ImageBlocked) [self invalidate];
    // Neither a fractional delta nor the rest of a phased gesture may
    // cross the gap. Only a new Began after green can admit its tail.
    scrolling = NO;
    residueX = residueY = 0;
}
// Called only after a neutral sample inside the already focused, uncovered
// picture. Fence queued events at this observation, not at the earlier resize.
- (void)offerClickAt:(NSTimeInterval)now stamp:(UnionFocusStamp)stamp content:(NSRect)content {
    if (focus.phase != ImageBlocked || !showing || waitingForPicture || !matched || transitioning ||
        ready || rearmUntil || resuming || ![self keyboardIdle]) return;
    focus.phase = ImageClickable;
    focus.stamp = stamp;
    layoutAtEntry = content;
    clickAt = now;
}
// Only a restart wait can observe a blank viewport, and only Sharp's
// deliberately detached swap chain may lack its layer during removal.
- (BOOL)canObservePicture:(BOOL)hasLayer {
    if (!showing || minimized) return NO;
    if (waitingForRestart && focus.phase == ImageWaiting && layout.source.width > 0)
        return hasLayer || (awaitingSource && layout.mode == DisplaySharp);
    return matched && !awaitingSource && hasLayer;
}
- (void)sample {
    CALayer *layer = [self pictureLayer];
    if (![self canObservePicture:layer != nil] || transitioning || !view.layer ||
        window.delegate != self || window.contentView != view ||
        view.window != window || window.inLiveResize || !window.visible ||
        !(window.occlusionState & NSWindowOcclusionStateVisible) || window.backingScaleFactor != layout.scale ||
        !NSEqualRects(view.bounds, layout.bounds) ||
        (layer && (layer.superlayer != view.layer || !NSEqualRects(layer.frame, layout.frame)))) {
        [self invalidate]; return;
    }
    if (focus.phase != ImageOutside && focus.phase != ImageBlocked && focus.phase != ImagePaused &&
        !NSEqualRects(layoutAtEntry, live_content_on_screen(window, view))) {
        [self invalidate]; return;
    }
    NSPoint screen = NSEvent.mouseLocation;
    ImagePoint point = [self point:[window convertPointFromScreen:screen]];
    BOOL covered = point.hit && [NSWindow windowNumberAtPoint:screen belowWindowWithWindowNumber:0] != window.windowNumber;
    BOOL owned = NSApp.active && NSApp.keyWindow == window && window.keyWindow &&
        window.firstResponder == view && [NSWorkspace.sharedWorkspace.frontmostApplication isEqual:current];
    NSUInteger buttons = NSEvent.pressedMouseButtons;
    NSTimeInterval now = NSProcessInfo.processInfo.systemUptime;
    if (rearmUntil && now >= rearmUntil) rearmUntil = 0;
    UnionFocusStamp stamp = {0};
    BOOL valid = !covered && focus_transition_stamp(mailbox, &stamp);
    if (focus.phase == ImagePaused)
        [self observePauseAt:screen outside:valid && !point.hit && !buttons];
    BOOL clicking = focus.phase == ImageClickable || focus.phase == ImageClickDown;
    if (focus.phase == ImageWaiting || resuming || clicking) {
        if (buttons) awaitingDesktopEntry = NO; // A held primary button is not motion consent.
        if ((buttons & (clicking ? ~1UL : ~0UL)) || (NSEvent.modifierFlags & ~NX_NONCOALSESCEDMASK) ||
            ![self keyboardIdle] || (resuming && !point.hit)) { [self invalidate]; return; }
    } else if (focus.phase == ImageBlocked && valid && owned && point.hit && !buttons &&
               !(NSEvent.modifierFlags & ~NX_NONCOALSESCEDMASK)) {
        [self offerClickAt:now stamp:stamp content:live_content_on_screen(window, view)];
    }
    image_observe(&focus, valid, owned, point.hit, buttons != 0, stamp, now);
    if (focus.phase != ImageOwned || ready != focus.episode) {
        batch.count = 0;
        if (view.acceptingKeys) { view.acceptingKeys = NO; [view cancelKeys]; }
    }
    if (focus.phase == ImageBlocked || focus.phase == ImageOutside) {
        awaitingDesktopEntry = NO;
        prior = nil;
        resuming = NO;
    }
}
- (BOOL)append:(ImageEvent)value {
    if (focus.phase != ImageOwned || ready != focus.episode || value.kind == 5 || batch.count == 64) {
        [self invalidate]; return NO;
    }
    if ((value.kind == 6 || value.kind == 10) && batch.count && batch.events[batch.count - 1].kind == value.kind &&
        batch.events[batch.count - 1].code == value.code && batch.events[batch.count - 1].modifiers == value.modifiers)
        batch.events[batch.count - 1] = value;
    else batch.events[batch.count++] = value;
    return YES;
}
- (void)enter {
    if (NSEvent.pressedMouseButtons || (NSEvent.modifierFlags & ~NX_NONCOALSESCEDMASK) ||
        ![self keyboardIdle] || focus.episode == UINT64_MAX) { [self invalidate]; return; }
    NSPoint screen = NSEvent.mouseLocation;
    if (![self point:[window convertPointFromScreen:screen]].hit ||
        [NSWindow windowNumberAtPoint:screen belowWindowWithWindowNumber:0] != window.windowNumber) return;
    if (!focus_transition_stamp(mailbox, &focus.stamp)) { [self invalidate]; return; }
    NSRunningApplication *front = NSWorkspace.sharedWorkspace.frontmostApplication;
    prior = !NSApp.active && eligible_prior(front, current) && front.active ? front : nil;
    layoutAtEntry = live_content_on_screen(window, view);
    focus.episode++;
    focus.phase = ImageActivating;
    focus.deadline = NSProcessInfo.processInfo.systemUptime + 0.5;
    residueX = residueY = 0;
    scrolling = NO;
    if (![window makeFirstResponder:view]) { [self invalidate]; return; }
    if (!NSApp.active) [NSApp activate];
    [window makeKeyAndOrderFront:nil];
}
// The entry gesture is local only. Both click and post-reveal motion
// require the same empty drain and fresh grant before input can flow.
- (void)requestFocusedEntry {
    awaitingDesktopEntry = NO;
    focus.phase = ImageOwned;
    focus.episode++;
    resuming = YES;
    residueX = residueY = 0;
    scrolling = NO;
}
- (BOOL)neutralRearm:(NSEventModifierFlags)flags {
    NSEventModifierFlags held = NSEventModifierFlagShift | NSEventModifierFlagControl |
        NSEventModifierFlagOption | NSEventModifierFlagCommand | NSEventModifierFlagFunction;
    return !NSEvent.pressedMouseButtons && !((flags | NSEvent.modifierFlags) & held) && [self keyboardIdle];
}
- (BOOL)dispatch:(NSEvent *)event {
    NSEventType type = event.type;
    BOOL key = type == NSEventTypeKeyDown || type == NSEventTypeKeyUp || type == NSEventTypeFlagsChanged;
    BOOL move = type == NSEventTypeMouseMoved || type == NSEventTypeMouseEntered;
    BOOL down = type == NSEventTypeLeftMouseDown || type == NSEventTypeRightMouseDown || type == NSEventTypeOtherMouseDown;
    BOOL up = type == NSEventTypeLeftMouseUp || type == NSEventTypeRightMouseUp || type == NSEventTypeOtherMouseUp;
    BOOL drag = type == NSEventTypeLeftMouseDragged || type == NSEventTypeRightMouseDragged || type == NSEventTypeOtherMouseDragged;
    BOOL wheel = type == NSEventTypeScrollWheel;
    BOOL exit = type == NSEventTypeMouseExited;
    if (!key && !move && !down && !up && !drag && !wheel && !exit) return NO;
    if (rearmUntil && (key || down || up || drag || wheel)) rearmUntil = 0;
    if (event.window != window) {
        if (key || down || up || drag || wheel || focus.phase == ImageClickDown ||
            ((move || exit) && (focus.phase == ImageWaiting || resuming))) [self invalidate];
        return NO;
    }
    if ((exit || type == NSEventTypeMouseEntered) && event.trackingArea != tracking) return NO;
    BOOL keyEdge = key && type != NSEventTypeFlagsChanged;
    uint16_t code = keyEdge ? event.keyCode : 0;
    if (keyEdge && code < 128) {
        uint64_t bit = UINT64_C(1) << (code % 64);
        if (type == NSEventTypeKeyDown) heldKeys[code / 64] |= bit;
        else heldKeys[code / 64] &= ~bit;
    }
    if (keyEdge && code == focus_escape_key_code) {
        if (pauseDown && (type == NSEventTypeKeyUp || event.isARepeat)) {
            if (type == NSEventTypeKeyUp) pauseDown = NO;
            return YES;
        }
        if (type == NSEventTypeKeyDown && !event.isARepeat) pauseDown = NO;
        NSEventModifierFlags chord = NSEventModifierFlagControl | NSEventModifierFlagOption;
        if (type == NSEventTypeKeyDown && !event.isARepeat && (event.modifierFlags & chord) == chord) {
            pauseDown = YES;
            [self pauseControl];
            return YES;
        }
    }
    // Keep local shortcuts, window controls and physical key releases
    // working, but never hit-test or start an entry against the mask.
    if (desktopMask) {
        if (type == NSEventTypeLeftMouseDown) localClick = YES;
        return NO;
    }
    ImagePoint p = key || exit ? (ImagePoint){0} : [self point:event.locationInWindow];
    if (type == NSEventTypeLeftMouseDown && p.hit &&
        (focus.phase != ImageOwned || ready != focus.episode || resuming || event.timestamp < armedAt))
        localClick = YES;
    if (focus.phase == ImageWaiting || resuming) {
        // Drop in-picture motion and scroll (including inertia) without
        // staging deltas. Even a since-released button or modifier vetoes.
        if ((!move && !wheel) || !p.hit || union_key_modifiers(event)) [self invalidate];
        return NO;
    }
    // An AppKit backlog can outlive the bounded masked drain. Old edges
    // cannot start an entry or consume the fresh motion opportunity.
    if (awaitingDesktopEntry && event.timestamp < shownAt) {
        // A key pair can straddle the 32-event masked drain. A stale
        // down must neither strand the hover nor hide a still-held key.
        // The explicit pause chord has already won above.
        if (keyEdge && code < 128) {
            uint64_t bit = UINT64_C(1) << (code % 64);
            if ([self stillHeld:code]) heldKeys[code / 64] |= bit;
            else heldKeys[code / 64] &= ~bit;
        }
        return NO;
    }
    if (awaitingDesktopEntry && focus.phase == ImageClickable && type == NSEventTypeMouseMoved &&
        p.hit && (event.deltaX || event.deltaY) && !union_key_modifiers(event) &&
        image_can_enter(showing, waitingForPicture, clickAt, event.timestamp) &&
        focus.episode != UINT64_MAX && !ready && [self keyboardIdle]) {
        [self requestFocusedEntry];
        return YES;
    }
    if (focus.phase == ImageClickDown || (focus.phase == ImageClickable && !move)) {
        BOOL press = focus.phase == ImageClickable;
        if (type != (press ? NSEventTypeLeftMouseDown : NSEventTypeLeftMouseUp) ||
            !p.hit || !matched || transitioning || ready || ![self keyboardIdle] ||
            !image_can_enter(showing, waitingForPicture, clickAt, event.timestamp) ||
            event.clickCount != 1 || union_key_modifiers(event) || focus.episode == UINT64_MAX ||
            (!press && event.eventNumber != clickNumber)) {
            [self invalidate]; return NO;
        }
        if (press) {
            focus.phase = ImageClickDown;
            clickNumber = event.eventNumber;
            clickAt = event.timestamp;
        } else {
            [self requestFocusedEntry];
        }
        return YES;
    }
    if (focus.phase == ImageReturning && (p.hit || key || down || up || drag || wheel)) {
        [self invalidate];
        if (move && p.hit) focus.phase = ImageOutside;
    }
    if ((focus.phase == ImageOutside || focus.phase == ImageActivating) && p.hit && (drag || down || up)) {
        [self invalidate]; return NO;
    }
    if (rearmUntil && move && p.hit && event.timestamp >= shownAt) {
        if (handoffNotice && (type != NSEventTypeMouseMoved || !(event.deltaX || event.deltaY))) return NO;
        BOOL eligible = NSProcessInfo.processInfo.systemUptime < rearmUntil && matched && !transitioning &&
            window.keyWindow && NSApp.active && [self neutralRearm:event.modifierFlags] &&
            image_can_enter(showing, waitingForPicture, shownAt, event.timestamp);
        rearmUntil = 0;
        if (!eligible) { [self invalidate]; return NO; }
        focus.phase = ImageOutside;
    }
    if (focus.phase == ImageOutside && move && p.hit &&
        image_can_enter(showing, waitingForPicture, shownAt, event.timestamp)) {
        if (union_key_modifiers(event)) [self invalidate];
        else [self enter];
        if (handoffNotice) {
            if (focus.phase == ImageActivating) {
                [handoffNotice removeFromSuperlayer];
                handoffNotice = nil;
            } else [self pauseControl];
        }
        return NO;
    }
    if (focus.phase == ImageActivating && (exit || (!key && !p.hit))) [self invalidate];
    if (focus.phase != ImageOwned) return NO;
    if (!key && !p.hit) {
        if (!move && !exit) [self invalidate];
        else { focus.phase = ImageReturning; focus.deadline = NSProcessInfo.processInfo.systemUptime + 0.25; }
        return NO;
    }
    if (ready != focus.episode) return NO;
    if (event.timestamp < armedAt) {
        if (focus.episode == resumedEpisode && ((!move && !wheel) || union_key_modifiers(event)))
            [self invalidate];
        else if (wheel) {
            scrolling = NO;
            residueX = residueY = 0;
        }
        return NO;
    }
    if (key) {
        __weak UnionImageInput *weak = self;
        view.keySink = ^BOOL(uint32_t kind, uint16_t code, uint8_t modifiers, uint32_t scalar) {
            return [weak append:(ImageEvent){kind, code, modifiers, scalar, 0, 0, 0, 0}];
        };
        @try { return [view routeKey:event]; }
        @finally { view.keySink = nil; }
    }
    // A double-click can straddle the ACK. Keep the rest of that gesture
    // local, including a drag/up, until an independent left press.
    if (localClick && (type == NSEventTypeLeftMouseDown || type == NSEventTypeLeftMouseUp ||
                       type == NSEventTypeLeftMouseDragged)) {
        if (type != NSEventTypeLeftMouseDown || event.clickCount != 1) return YES;
        localClick = NO;
    }
    // A drag maps to a pointer on the wire, but must not coalesce into
    // neutral motion if the picture expires before Rust accepts this batch.
    ImageEvent value = {.kind = drag ? 10 : 6, .x = p.x, .y = p.y, .modifiers = union_key_modifiers(event)};
    if (down || up || drag) {
        NSInteger button = event.buttonNumber;
        if (button < 0 || button > 4) { [self invalidate]; return NO; }
        if (!drag) value.kind = down ? 7 : 8;
        value.code = (uint32_t)button;
    } else if (wheel) {
        if (event.phase & NSEventPhaseBegan) scrolling = YES;
        if (!scrolling && (event.momentumPhase || event.phase)) return YES;
        value.kind = 9;
        if (!image_wheels(event.scrollingDeltaX, event.scrollingDeltaY, event.hasPreciseScrollingDeltas,
                          &residueX, &residueY, &value)) {
            [self invalidate]; return NO;
        }
        if (!value.dx && !value.dy) return YES;
    }
    return [self append:value];
}
@end

// Both the queue peek and the cooperative yield can service AppKit work.
// Recheck the same target, deadline, ownership and pointer after each one.
static BOOL image_return_eligible(UnionImageInput *input, uint64_t episode, NSRunningApplication *target) {
    BOOL clear = ![NSApp nextEventMatchingMask:NSEventMaskAny untilDate:NSDate.distantPast
                                        inMode:NSDefaultRunLoopMode dequeue:NO];
    BOOL eligible = clear && eligible_prior(target, input->current);
    [input sample];
    return eligible && input->focus.phase == ImageReturning &&
           input->focus.episode == episode && input->prior == target;
}

static BOOL attach_image_input(UnionProbeWindow *p, ImageMap map) {
    UnionImageInput *input = [UnionImageInput new];
    if (!input || !map || p.window.delegate) return NO;
    p->imageInput = input;
    p.display = input;
    input->map = map;
    input->window = p.window;
    input->view = (UnionKeyboardView *)p.window.contentView;
    input->focus.phase = ImageBlocked;
    input->current = NSRunningApplication.currentApplication;
    input->mailbox = [UnionFocusTransitions new];
    input->tracking = [[NSTrackingArea alloc] initWithRect:NSZeroRect options:NSTrackingMouseEnteredAndExited |
        NSTrackingMouseMoved | NSTrackingActiveAlways | NSTrackingEnabledDuringMouseDrag | NSTrackingInVisibleRect
        owner:input->view userInfo:nil];
    if (!input->tracking || !input->mailbox || !input->current) return NO;
    [input->view addTrackingArea:input->tracking];
    p.window.delegate = input;
    p.window.acceptsMouseMovedEvents = YES;
    input->observer = [NSWorkspace.sharedWorkspace.notificationCenter addObserverForName:NSWorkspaceDidActivateApplicationNotification
        object:nil queue:nil usingBlock:focus_workspace_callback(input->mailbox, input->current)];
    UnionFocusTransitions *transitions = input->mailbox;
    input->resignObserver = [NSNotificationCenter.defaultCenter
        addObserverForName:NSApplicationWillResignActiveNotification object:NSApp queue:nil
        usingBlock:^(NSNotification *note) {
            (void)note;
            if (focus_observer_enter(transitions)) focus_observer_finish(transitions, YES);
        }];
    return input->observer && input->resignObserver;
}

static int32_t detach_image_input(UnionProbeWindow *p) {
    UnionImageInput *input = p->imageInput;
    p->imageInput = nil;
    focus_observer_stop(input->mailbox);
    int32_t result = 0;
    @try { if (input->observer) [NSWorkspace.sharedWorkspace.notificationCenter removeObserver:input->observer]; }
    @catch (NSException *e) { (void)e; result = -2; }
    @try { if (input->resignObserver) [NSNotificationCenter.defaultCenter removeObserver:input->resignObserver]; }
    @catch (NSException *e) { (void)e; result = -2; }
    if (!focus_observer_drained(input->mailbox)) result = -3;
    @try { input->window.delegate = nil; }
    @catch (NSException *e) { (void)e; result = -2; }
    @try { [input->view cancelKeys]; }
    @catch (NSException *e) { (void)e; result = -2; }
    @try { if (input->tracking) [input->view removeTrackingArea:input->tracking]; }
    @catch (NSException *e) { (void)e; result = -2; }
    return result;
}
