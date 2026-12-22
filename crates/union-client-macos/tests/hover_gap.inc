@interface HoverWheelEvent : ViewerClickEvent
@property NSEventPhase phase, momentumPhase;
@property CGFloat scrollingDeltaX, scrollingDeltaY;
@property BOOL hasPreciseScrollingDeltas;
@end
@implementation HoverWheelEvent
@end

// Exercise the display's real dirty/refresh path without AppKit windows,
// renderer work, a live pointer or keyboard sampling.
@interface HoverWindow : FocusTestWindow
@property NSWindowCollectionBehavior collectionBehavior;
@property CGFloat backingScaleFactor;
@end
@implementation HoverWindow
@end

@interface HoverLayer : UnionTestChromeLayer
@property float opacity;
@property CGFloat contentsScale;
@property(copy) AVLayerVideoGravity videoGravity;
@property CAAutoresizingMask autoresizingMask;
@property(copy) NSDictionary *actions;
@end
@implementation HoverLayer
@end

@interface HoverInput : ImageClickInput
@end
@implementation HoverInput
- (void)sample {
    if ([self canObservePicture:[self pictureLayer] != nil]) [super sample];
    else [self invalidate];
}
@end

@interface HoverSharpQueue : UnionSharpQueue
@end
@implementation HoverSharpQueue
- (BOOL)attach:(CALayer *)parent layout:(DisplayLayout)d {
    (void)parent;
    check(d.mode == DisplaySharp && d.source.width, "reattach only a configured Sharp surface");
    _surface = (id)[TestSurface new];
    return YES;
}
@end

// Detached layers only. The keyboard client has no backing window; replacing
// this layer simulates AppKit rebuilding the content during a chrome change.
@interface PauseKeyboard : UnionTestKeyboard
@property(strong) CALayer *backing;
@end
@implementation PauseKeyboard
- (CALayer *)layer { return self.backing; }
@end

@interface PauseInput : HoverInput
@property unsigned entries, launches;
@property BOOL admitEntry;
@end
@implementation PauseInput
- (void)sample {
    [super sample];
    if ((focus.phase == ImageClickable || resuming) && ![self keyboardIdle]) [self invalidate];
    if (self.inside && window.keyWindow)
        [self offerClickAt:shownAt stamp:(UnionFocusStamp){0} content:view.bounds];
}
- (void)openMoonlight { ++_launches; }
- (BOOL)neutralRearm:(NSEventModifierFlags)flags { return !flags && [self keyboardIdle]; }
- (void)enter {
    ++_entries;
    if (_admitEntry) {
        focus.episode++;
        focus.phase = ImageActivating;
        focus.deadline = 1;
    }
}
@end

// Exercise the actual input owner and detached layers without NSApplication.
// The inactive AV layer has no authority over the visible Sharp surface.
@interface ChromeVideo : CALayer
@property(copy) AVLayerVideoGravity videoGravity;
@end
@implementation ChromeVideo
@end

@interface ChromeQueue : UnionSharpQueue
@property unsigned attachments;
@property BOOL reject;
@end
@implementation ChromeQueue
- (BOOL)attach:(CALayer *)parent layout:(DisplayLayout)d {
    ++_attachments;
    if (!parent || _reject) return NO;
    [self detach];
    _surface = (id)[CALayer layer];
    _surface.frame = d.frame;
    [parent addSublayer:_surface];
    return YES;
}
@end

@interface ChromeKeyboard : PauseKeyboard
@end
@implementation ChromeKeyboard
- (NSRect)convertRect:(NSRect)rect toView:(NSView *)other { (void)other; return rect; }
- (BOOL)wantsLayer { return YES; }
@end

static void test_fitted_chrome(void) {
    for (unsigned right = 0; right < 2; ++right) {
        UnionProbeWindow *p = [UnionProbeWindow new];
        UnionTestChromeWindow *w = [UnionTestChromeWindow new];
        w.visible = YES;
        w.title = @"Union";
        w.backingScaleFactor = right ? 1 : 2;
        UnionTestScreen *screen = [UnionTestScreen new];
        screen.visibleFrame = NSMakeRect(-5120, 70, 5120, 1410);
        w.screen = (id)screen;
        ChromeKeyboard *keyboard = [[ChromeKeyboard alloc] initWithFrame:NSMakeRect(0, 0, 2560, 1410)];
        keyboard.backing = [CALayer layer];
        w.contentView = keyboard;
        NSRect half = NSMakeRect(right ? -2560 : -5120, 70, 2560, 1410);
        [w setFrame:half display:NO];
        p.window = (id)w;
        p.layer = (id)[ChromeVideo layer];
        [keyboard.backing addSublayer:p.layer];
        p.fillsUsableHeight = YES;
        UnionImageInput *input = [UnionImageInput new];
        p.display = p->imageInput = input;
        input->window = p.window;
        input->view = keyboard;
        ChromeQueue *queue = [ChromeQueue new];
        input->sharp = queue;
        check([input attach:p mode:DisplaySharp], "offscreen interactive window attached");
        NSSize pixels = NSMakeSize(2496, 1664);
        [input setSource:pixels];
        check(NSEqualRects(w.frame, half), "no AppKit mutation at renderer admission");
        [input refresh];
        NSRect fitted = NSMakeRect(right ? -2115 : -5120, 70, 2115, 1410);
        check(NSEqualRects(w.frame, fitted) && NSEqualRects(input->layout.frame, keyboard.bounds),
              "remove both side bars while preserving all rows and the selected outer edge");
        input->matched = YES;
        input->focus = (ImageFocus){ImageOwned, 7, {0}, 0};
        input->ready = 7;
        input->batch.count = 1;
        keyboard.acceptingKeys = YES;
        w.replaceView = YES;
        w.keyWindow = YES;
        w.firstResponder = keyboard;
        unsigned previous = queue.attachments;
        toggle_live_chrome(p);
        check(w.visible && window_pump_result(p) == 0 &&
              w.styleMask == (titled_style | NSWindowStyleMaskMiniaturizable) &&
              w.contentView == keyboard && w.firstResponder == keyboard &&
              input->focus.phase == ImageBlocked && !input->matched &&
              !keyboard.acceptingKeys && !input->ready && !input->batch.count,
              "title-bar rebuild keeps the keyboard client but retires its old grant and batch");
        check(queue.attachments == previous + 1 && queue.surface.superlayer == keyboard.backing &&
              NSEqualRects(queue.surface.frame, input->layout.frame) &&
              fabs(NSWidth(input->layout.frame) - NSWidth(keyboard.bounds)) <= 1 &&
              fabs(NSHeight(input->layout.frame) - NSHeight(keyboard.bounds)) <= 1,
              "resize callbacks cannot attach a swap chain to a temporary backing or leave wide bars");
        // A fractional title inset can clip the last backing pixel. Use
        // the actual reachable edge, not a point beyond the viewport.
        DisplayLayout d = input->layout;
        ImagePoint edge = display_point(d, NULL, MIN(NSWidth(d.bounds), NSMaxX(d.image) / d.scale),
                                        MIN(NSHeight(d.bounds), NSMaxY(d.image) / d.scale));
        check(!display_point(d, NULL, NSWidth(d.bounds) + 0.01, 0).hit &&
              !display_point(d, NULL, 0, NSHeight(d.bounds) + 0.01).hit,
              "out-of-window pointer positions are never admitted after fitting");
        check(edge.hit && edge.x == 2495 && edge.y == 1663, "titled raster still reaches the Surface taskbar corner");
        input->matched = YES;
        input->focus = (ImageFocus){ImageOwned, 8, {0}, 0};
        input->ready = 8;
        input->batch.count = 1;
        input->showing = YES;
        keyboard.acceptingKeys = YES;
        [input windowWillMiniaturize:[NSNotification notificationWithName:NSWindowWillMiniaturizeNotification object:w]];
        w.visible = NO;
        check(window_pump_result(p) == 0 && !input->ready && !input->batch.count && !keyboard.acceptingKeys &&
              input->focus.phase == ImageBlocked && !input->matched,
              "minimize revokes the current grant and queued edges without ending playback");
        input->matched = YES;
        check(![input canObservePicture:YES], "minimized frames cannot grant keyboard or mouse control");
        w.visible = YES;
        [input windowDidDeminiaturize:[NSNotification notificationWithName:NSWindowDidDeminiaturizeNotification object:w]];
        check(window_pump_result(p) == 0 && !input->matched && input->focus.phase == ImageBlocked &&
              !keyboard.acceptingKeys, "restore needs a matching picture and a new input episode");
        toggle_live_chrome(p);
        check(w.visible && NSEqualRects(w.frame, fitted) && NSEqualRects(queue.surface.frame, keyboard.bounds),
              "removing the title bar recovers full picture size without accumulating shrinkage");
        [input retireSource];
        [input setSource:pixels];
        [input refresh];
        check(NSEqualRects(w.frame, fitted), "same-aperture successor does not resize the viewer");
        NSRect floating = NSMakeRect(-1920, 340, 1200, 600);
        [w setFrame:floating display:NO];
        [input windowDidEndLiveResize:[NSNotification notificationWithName:NSWindowDidEndLiveResizeNotification object:w]];
        check(NSWidth(w.frame) == 900, "floating view trims the empty width");
        w.keyWindow = NO;
        toggle_live_chrome(p);
        NSRect saved = [input fittingEnvelope];
        check(!w.firstResponder && NSWidth(saved) == 1200 && NSHeight(saved) == 600 + test_title_height &&
              NSWidth(w.frame) == 900, "the unfitted floating envelope survives without stealing focus");
        toggle_live_chrome(p);
        check(NSEqualRects([input fittingEnvelope], floating), "floating title changes preserve Pixel Perfect space");
        queue.reject = YES;
        toggle_live_chrome(p);
        check(!w.visible && window_pump_result(p) == -14, "Metal binding failure survives title change");
    }
}
static void test_desktop_pause(void) {
    UnionProbeWindow *p = [UnionProbeWindow new];
    HoverWindow *window = [HoverWindow new];
    window.visible = YES;
    window.backingScaleFactor = 1;
    p.window = (id)window;
    p.layer = (id)[HoverLayer new];
    PauseKeyboard *keyboard = [[PauseKeyboard alloc] initWithFrame:NSMakeRect(0, 0, 560, 320)];
    keyboard.backing = [CALayer layer];
    window.contentView = keyboard;
    PauseInput *input = [PauseInput new];
    p.display = p->imageInput = input;
    input->window = p.window;
    input->view = keyboard;
    input->mailbox = [UnionFocusTransitions new];
    check([input attach:p mode:DisplayPixel], "attached the offscreen pause display");
    NSSize source = NSMakeSize(640, 480);
    [input setSource:source];
    [input refresh];
    input.inside = input->showing = input->matched = YES;
    input->focus = (ImageFocus){ImageOwned, 7, {0}, 0};
    input->ready = 7;
    input->prior = (id)[FocusTestRunningApp new];
    input->scrolling = keyboard.acceptingKeys = YES;
    input->residueY = 0.5;
    [input append:(ImageEvent){.kind = 7}];

    ImageTestApp *app = [ImageTestApp new];
    app.viewerOwner = p;
    app.sent = [NSMutableArray array];
    focus_pump_application = (id)app;
    NSPoint hit = NSMakePoint(260, 140);
    ViewerClickEvent *move = viewer_click(p.window, NSEventTypeMouseMoved, hit);
    ViewerClickEvent *down = viewer_click(p.window, NSEventTypeLeftMouseDown, hit);
    ViewerClickEvent *up = viewer_click(p.window, NSEventTypeLeftMouseUp, hit);
    down.eventNumber = up.eventNumber = 17;
    __block ImageBatch batch = {0};
    void (^turn)(int32_t, NSArray *) = ^(int32_t gate, NSArray *events) {
        app.pumpEvents = events;
        app.dequeues = 0;
        uint64_t old = gate == 4 ? input->focus.episode : 0;
        check(!union_input_window_pump((__bridge void *)p, gate, old, old, 0, &batch) &&
              !batch.count && !batch.waiting && !batch.resumed && !batch.returning &&
              !batch.restoreAttempted && !keyboard.acceptingKeys && !input->ready,
              "desktop interruption never forwards, renews or restores an old episode");
    };

    turn(4, @[down, up, move]);
    CALayer *mask = input->desktopMask;
    CATextLayer *notice = (id)mask.sublayers.firstObject;
    check(!window.keyWindow && mask.superlayer == keyboard.backing && !mask.hidden &&
          mask.opacity == 1 && CGColorGetAlpha(mask.backgroundColor) == 1 &&
          NSEqualRects(mask.frame, keyboard.bounds) && [notice.string length] &&
          !batch.owned && !input->prior && !input->scrolling && !input->residueY,
          "the unfocused viewer covers the whole stale picture and revokes control");
    window.keyWindow = YES;
    [input rearmControl:nil];
    turn(0, @[move]);
    check(!input->rearmUntil && input->desktopMask == mask, "menu rearm and unavailable cannot bypass pause");
    input->sharp = [ChromeQueue new];
    [input changeMode:DisplaySharp pan:NSZeroPoint];
    [input retireSource];
    [input->sharp detach];
    turn(3, @[down, up]);
    check(!input->sharp.surface && mask.superlayer == keyboard.backing && !batch.owned,
          "the mask survives renderer retirement, including a detached Sharp surface");
    keyboard.backing = [CALayer layer];
    [keyboard setFrameSize:NSMakeSize(720, 420)];
    window.backingScaleFactor = 2;
    [input windowGeometryChanged];
    [input setSource:source];
    turn(2, @[]);
    CALayer *raster = [CALayer layer];
    [keyboard.backing addSublayer:raster];
    input->matched = YES;
    turn(4, @[move]);
    check(input->sharp.surface && mask.superlayer == raster.superlayer && mask.zPosition > raster.zPosition &&
          NSEqualRects(mask.frame, keyboard.bounds) && notice.contentsScale == 2 && !input.entries,
          "resize, new backing and a matching replacement picture cannot expose or activate the desktop");

    input->matched = NO;
    for (unsigned n = 0; n < 3; ++n) {
        turn(5, @[down, up, move]);
        check(mask.superlayer == keyboard.backing && input->sharp.surface.superlayer == mask.superlayer &&
              input->sharp.surface.zPosition > mask.zPosition && mask.zPosition > raster.zPosition &&
              !input->matched && !batch.owned && !input.entries,
              "post-flush Metal can present without window damage, other rasters and input stay fenced");
        bool timely = true;
        check(!union_input_window_reveal((__bridge void *)p, DisplaySharp, focus_test_timely, &timely),
              "preview is not a presentation receipt");
        turn(4, @[]);
        check(input->sharp.surface.zPosition < mask.zPosition, "repeat pause covers immediately");
    }
    turn(5, @[]);

    void (^reveal)(void) = ^{
        bool fresh = true;
        input->matched = YES;
        check(union_input_window_reveal((__bridge void *)p, DisplaySharp, focus_test_timely, &fresh) == 1,
              "fresh observed raster survives dispatch");
    };
    turn(1, @[down, up, move]);
    bool fresh = false;
    check(!union_input_window_reveal((__bridge void *)p, DisplaySharp, focus_test_timely, &fresh)
          && input->desktopMask, "expired picture stays covered after menu tracking");
    fresh = true;
    check(!union_input_window_reveal((__bridge void *)p, DisplayFit, focus_test_timely, &fresh)
          && input->desktopMask, "a different renderer cannot commit this reveal");
    [input windowWillMiniaturize:[NSNotification notificationWithName:NSWindowWillMiniaturizeNotification object:window]];
    window.visible = NO;
    input->matched = YES;
    turn(5, @[down, up, move]);
    check(input->sharp.surface.zPosition < mask.zPosition &&
          !union_input_window_reveal((__bridge void *)p, DisplaySharp, focus_test_timely, &fresh) &&
          input->desktopMask && !batch.owned, "a minimized desktop return stays covered and cannot resume input");
    window.visible = YES;
    [input windowDidDeminiaturize:[NSNotification notificationWithName:NSWindowDidDeminiaturizeNotification object:window]];
    check(!union_input_window_reveal((__bridge void *)p, DisplaySharp, focus_test_timely, &fresh) &&
          input->desktopMask, "restore cannot use the observation from before the window returned");
    [input invalidateMapping];
    check(!union_input_window_reveal((__bridge void *)p, DisplaySharp, focus_test_timely, &fresh)
          && input->desktopMask, "a resize invalidates the observed raster");
    reveal();
    check(!mask.superlayer && !input->desktopMask && input->sharp.surface.zPosition == 0 &&
          !batch.owned && input->focus.episode == 7,
          "only Fresh uncovers the picture, without using the queued click");
    move.timestamp = input->shownAt + 0.1;
    turn(1, @[down, up, move]); // Old click timestamps, fresh motion within the image.
    check(!batch.owned && !input.entries, "neither delayed edges nor stationary hover restart control");
    // A real pointer move inside the already focused picture can request
    // control. The activating motion itself never enters the input queue.
    move.deltaX = 2;
    move.timestamp = input->shownAt - 0.01;
    turn(1, @[move]);
    check(!batch.owned, "motion queued under the cover is stale");
    FocusTestEvent *oldDown = focus_test_event(p.window, NSEventTypeKeyDown, 0, NO);
    FocusTestEvent *oldUp = focus_test_event(p.window, NSEventTypeKeyUp, 0, NO);
    oldDown.physicalKey = oldUp.physicalKey = kVK_ANSI_A;
    oldDown.timestamp = oldUp.timestamp = input->shownAt - 0.01;
    turn(1, @[oldDown, oldUp]);
    check(!batch.owned && input->awaitingDesktopEntry,
          "a released key queued behind the masked drain does not strand reentry");
    move.timestamp = input->shownAt + 0.1;
    turn(1, @[move]);
    check(batch.owned == 8 && !input.entries && input->resuming,
          "fresh motion after desktop reveal requests a new local lease");
    app.pumpEvents = @[];
    check(!union_input_window_pump((__bridge void *)p, 1, 8, 0, 0, &batch) &&
          !keyboard.acceptingKeys && !batch.count, "return grant drains before arming");
    check(!union_input_window_pump((__bridge void *)p, 1, 8, 0, 0, &batch) &&
          keyboard.acceptingKeys && !batch.count, "return grant accepts new keyboard events");
    move.timestamp = input->armedAt + 0.01;
    app.pumpEvents = @[move];
    app.dequeues = 0;
    check(!union_input_window_pump((__bridge void *)p, 1, 8, 0, 0, &batch) &&
          batch.count == 1 && batch.events[0].kind == 6,
          "only new motion after the grant reaches the returning desktop");
    turn(4, @[]);
    turn(1, @[]);
    reveal();
    move.timestamp = input->shownAt + 0.1;
    down.timestamp = move.timestamp + 0.1;
    up.timestamp = down.timestamp + 0.1;
    turn(1, @[down, up]);
    check(batch.owned == 9 && !input.entries, "a new complete local click requests a distinct non-resumed lease");
    turn(4, @[]);
    turn(1, @[]);
    reveal();
    check(!batch.owned && !input->resuming, "a pause also cancels a click awaiting its grant");
    input.inside = NO;
    turn(1, @[]);
    input.inside = YES;
    move.timestamp = input->shownAt + 0.1;
    turn(1, @[move]);
    check(input.entries == 1, "a clean exit and new crossing can start a normal entry");

    input->focus.phase = ImageWaiting;
    turn(4, @[]);
    turn(1, @[]);
    reveal();
    check(!batch.owned && input->focus.episode == 9, "a previously renewable gap is permanently vetoed");
    input.keyDown = YES;
    move.timestamp = input->shownAt + 0.1;
    turn(1, @[oldDown, move]);
    check(!batch.owned && ![input keyboardIdle], "a physically held key vetoes fresh entry");
    input.keyDown = NO;
    turn(1, @[oldUp]);
    input->focus.phase = ImageReturning;
    input->prior = (id)[FocusTestRunningApp new];
    turn(4, @[focus_test_event(p.window, NSEventTypeKeyDown, test_pause_chord, NO),
              focus_test_event(p.window, NSEventTypeKeyUp, 0, NO)]);
    check(batch.pauseCut, "a masked pause chord still cuts clipboard sharing");
    turn(1, @[]);
    check(!batch.pauseCut, "the explicit cut is reported once, not on every paused turn");
    reveal();
    down.timestamp = input->shownAt + 0.1;
    up.timestamp = down.timestamp + 0.1;
    move.timestamp = up.timestamp + 0.1;
    turn(1, @[down, up, move]);
    check(input->focus.phase == ImagePaused && !batch.owned && !app.yieldedTo,
          "the local escape chord wins over desktop recovery and an explicit click");

    // A companion handoff is sticky even when another Mac app covers the
    // viewer, the pointer crosses it, or Windows changes desktops again.
    input->focus.phase = ImageOwned;
    input->ready = input->focus.episode;
    keyboard.acceptingKeys = YES;
    [input append:(ImageEvent){.kind = 7}];
    [input pauseForAnotherApp:nil];
    check(!input->ready && !input->batch.count && !keyboard.acceptingKeys && input->batch.pauseCut,
          "handoff drops pending clicks and cuts keyboard and clipboard authority");
    [input observePauseAt:NSMakePoint(1, 2) outside:YES];
    [input observePauseAt:NSMakePoint(2, 3) outside:YES];
    turn(1, @[down, up, move]);
    check(!batch.owned && input->focus.phase == ImagePaused && input.entries == 1 &&
          input->handoffNotice.superlayer == keyboard.backing && batch.pauseCut,
          "crossing and clicking during a handoff cannot take control back");
    turn(4, @[]);
    [input rearmControl:nil];
    check(!input->rearmUntil && input->handoffNotice, "no companion rearm through the desktop mask");
    turn(1, @[]);
    reveal();
    turn(1, @[move, down, up]);
    check(!batch.owned && !input->awaitingDesktopEntry && input->focus.phase == ImagePaused &&
          input->handoffNotice && !input->handoffNotice.hidden, "desktop reveal preserves explicit handoff");
    [input rearmControl:nil];
    move.timestamp = input->shownAt - 1;
    turn(1, @[move]);
    check(input->rearmUntil && input->handoffNotice && !batch.owned,
          "a pre-menu move cannot consume a deliberate rearm");
    [input invalidateMapping];
    check(!input->rearmUntil && input->handoffNotice, "remapping cancels rearm, not the pause");
    p.liveMenu = (id)[NSObject new];
    app.active = YES;
    [input pauseForMoonlight:nil];
    turn(4, @[]);
    check(batch.pauseCut && !input.launches, "return clipboard and input cut before opening the companion");
    turn(4, @[]);
    turn(4, @[]);
    check(input.launches == 1 && !batch.owned, "one local request opens at most once during the mask");
    turn(1, @[]);
    reveal();
    [input pauseForMoonlight:nil];
    turn(1, @[]);
    app.active = NO;
    turn(1, @[]);
    app.active = YES;
    turn(1, @[]);
    check(input.launches == 1 && input->handoffNotice, "lost focus cancels launch, not the pause");
    [input rearmControl:nil];
    move.timestamp = input->shownAt + 0.1;
    move.deltaX = 0;
    turn(1, @[move]);
    check(input->handoffNotice && input->rearmUntil && !batch.owned, "stationary move does not arm control");
    move.deltaX = 2;
    turn(1, @[move]);
    check(input->handoffNotice && !input->rearmUntil && !batch.owned, "failed activation stays paused");
    input.admitEntry = YES;
    [input rearmControl:nil];
    move.timestamp = input->shownAt + 0.1;
    turn(1, @[move]);
    check(batch.owned == 10 && !input->handoffNotice && !batch.count && !batch.resumed,
          "only a deliberate fresh move requests a new grant without sending the motion");
    [input pauseForAnotherApp:nil];
    FocusTestEvent *close = focus_test_event(p.window, NSEventTypeKeyDown, NSEventModifierFlagCommand, NO);
    close.physicalKey = kVK_ANSI_W;
    app.duringSend = ^(NSEvent *event) { if (event == (id)close) window.visible = NO; };
    app.pumpEvents = @[close];
    app.dequeues = 0;
    check(union_input_window_pump((__bridge void *)p, 4, 0, 0, 0, &batch) == -2 &&
          !window.visible && input->focus.phase == ImagePaused,
          "Command-W still reaches local window handling through both pauses");
    focus_pump_application = nil;
}

static void test_restart_hover(void) {
    UnionProbeWindow *p = [UnionProbeWindow new];
    HoverWindow *window = [HoverWindow new];
    window.backingScaleFactor = 1;
    window.visible = window.keyWindow = YES;
    p.window = (id)window;
    ImageTestApp *app = [ImageTestApp new];
    app.viewerOwner = p;
    app.sent = [NSMutableArray array];
    HoverInput *input = [HoverInput new];
    p.display = p->imageInput = input;
    input->window = p.window;
    PauseKeyboard *keyboard = [[PauseKeyboard alloc] initWithFrame:NSMakeRect(0, 0, 100, 80)];
    keyboard.backing = [CALayer layer];
    input->view = keyboard;
    window.contentView = input->view;
    input->mailbox = [UnionFocusTransitions new];
    HoverLayer *layer = [HoverLayer new];
    layer.renderer = [UnionTestRenderer new];
    p.layer = (id)layer;
    check([input attach:p mode:DisplayPixel], "attached the synthetic input display");
    NSSize source = NSMakeSize(200, 100);
    NSPoint pan = NSMakePoint(12, 5);
    [input setSource:source];
    [input changeMode:DisplayPixel pan:pan];
    input.inside = input->matched = input->showing = YES;
    input->focus = (ImageFocus){ImageOwned, 7, {0}, 0};
    input->ready = 7;
    input->view.acceptingKeys = YES;
    input->prior = (id)[FocusTestRunningApp new];
    NSPoint hit = NSMakePoint(50, 40);
    ViewerClickEvent *move = viewer_click(p.window, NSEventTypeMouseMoved, hit);
    focus_pump_application = (id)app;
    __block ImageBatch batch = {0};
    void (^turn)(int32_t, uint64_t, NSArray *) = ^(int32_t gate, uint64_t ready, NSArray *events) {
        app.pumpEvents = events;
        app.dequeues = 0;
        check(!union_input_window_pump((__bridge void *)p, gate, ready, 0, 0, &batch) && !batch.count,
              "neither the blank interval nor its new grant replays input");
    };

    check(initial_display_mode(YES, YES, nil) == DisplaySharp &&
          initial_display_mode(YES, NO, nil) == DisplayFit && initial_display_mode(NO, YES, nil) == DisplayFit &&
          initial_display_mode(YES, YES, @(DisplayFit)) == DisplayFit &&
          initial_display_mode(YES, YES, @(DisplayPixel)) == DisplayPixel,
          "interactive app starts sharp without overriding a saved display mode");
    check(!union_input_window_pump((__bridge void *)p, 1, 7, 0, 7, &batch) &&
          CGColorEqualToColor(input->view.layer.borderColor, NSColor.systemRedColor.CGColor) &&
          input->view.acceptingKeys && !batch.count, "a cursor warning does not revoke ownership");
    turn(1, 7, @[]);
    check(CGColorEqualToColor(input->view.layer.borderColor, NSColor.systemGreenColor.CGColor),
          "a confirmed pointer restores the grant cue");
    // The renderer may start removal *before* the next event turn.
    p.stream = YES;
    destroy_faults = 0;
    check(union_window_stream_flush((__bridge void *)p) == 1 && !input->matched &&
          input->awaitingSource && CGSizeEqualToSize(input->layout.source, source),
          "removal hides the raster without erasing the last hit-test mapping");
    p.stream = NO; // No run-loop service in this deterministic event source.
    turn(3, 0, @[move]);
    check(batch.waiting == 7 && !batch.owned && !input->ready && !input->view.acceptingKeys &&
          !input->prior, "only neutral intent survives the first retirement turn");
    check(![input canObservePicture:NO], "an unexpected missing AV layer still vetoes the wait");
    if (layer.renderer.pendingRemoval) layer.renderer.pendingRemoval();
    p.stream = YES;
    check(!union_window_stream_flush((__bridge void *)p), "the asynchronous removal completed");
    p.stream = NO;
    turn(3, 0, @[]);
    [input setSource:source];
    turn(3, 0, @[move]);
    check(batch.waiting == 7 && !batch.resumed && !input->matched &&
          !input->awaitingSource && NSEqualPoints(input->layout.pan, pan),
          "a same-size successor without a displayed image leaves the exact crop disarmed");
    input->matched = YES;
    turn(1, 0, @[move]);
    check(batch.resumed && batch.owned == 8 && !batch.waiting && !input->view.acceptingKeys,
          "the observed successor starts a distinct request, not a grant");
    turn(1, 8, @[move]);
    check(input->resuming && !input->view.acceptingKeys, "the new ACK drains queued motion");
    turn(1, 8, @[]);
    check(!input->resuming && input->view.acceptingKeys, "only the clean second turn is green");

    input->sharp = [HoverSharpQueue new];
    [input changeMode:DisplaySharp pan:NSZeroPoint];
    input->focus.phase = ImageOwned;
    input->ready = 8;
    input->matched = YES;
    CAMetalLayer *old = input->sharp.surface;
    [input retireSource];
    [input->sharp detach];
    turn(3, 0, @[]);
    check(batch.waiting == 8 && old && !input->sharp.surface,
          "the detached Sharp layer grants neither a retained image nor control");
    [input setSource:source];
    turn(3, 0, @[]);
    check(batch.waiting == 8 && !input->matched && input->sharp.surface && input->sharp.surface != old,
          "a new Sharp surface preserves only the neutral wait, not presentation evidence");

    enum { Exit, FocusChange, Pause, Key, Button, Drag, Resize, PendingClick, ClickAck, SourceChange, Close, Vetoes };
    for (unsigned kind = Exit; kind < Vetoes; ++kind) {
        [input invalidate];
        input->heldKeys[0] = input->heldKeys[1] = 0;
        input->pauseDown = NO;
        input->mailbox = [UnionFocusTransitions new];
        input->focus = (ImageFocus){ImageOwned, 8, {0}, 0};
        input->ready = 8;
        input->matched = YES;
        if (kind == PendingClick) input->focus.phase = ImageClickDown;
        if (kind == ClickAck) {
            input->resuming = YES;
            input->resumedEpisode = 7;
        }
        if (kind == Key) input->heldKeys[0] = 1;
        turn(3, 0, @[]);
        NSArray *edges = @[];
        if (kind == Exit) input.inside = NO;
        if (kind == FocusChange && focus_observer_enter(input->mailbox))
            focus_observer_finish(input->mailbox, YES);
        if (kind == Pause) edges = @[focus_test_event(p.window, NSEventTypeKeyDown, test_pause_chord, NO)];
        if (kind == Button) edges = @[viewer_click(p.window, NSEventTypeLeftMouseDown, hit),
                                     viewer_click(p.window, NSEventTypeLeftMouseUp, hit)];
        if (kind == Drag) edges = @[viewer_click(p.window, NSEventTypeRightMouseDragged, hit), move];
        if (kind == Resize) [input invalidateMapping];
        if (kind == SourceChange) {
            [input retireSource];
            [input setSource:NSMakeSize(200, 110)];
        }
        if (kind == Close) {
            p.launched = YES;
            [input windowWillClose:[NSNotification notificationWithName:NSWindowWillCloseNotification object:p.window]];
            check(union_input_window_pump((__bridge void *)p, 3, 0, 0, 0, &batch) == -5 &&
                  input->focus.phase == ImageBlocked && !input->view.acceptingKeys,
                  "a close while awaiting a restart disconnects without resurrecting the old grant");
            continue;
        }
        turn(3, 0, edges);
        check(!batch.waiting, "a veto is visible to the scheduler before any successor appears");
        input.inside = input->matched = YES;
        turn(1, 0, @[]);
        check(!batch.resumed && !batch.owned && !input->view.acceptingKeys &&
              (kind != Pause || input->focus.phase == ImagePaused),
              "returning to the old pointer, focus or raster never resurrects a vetoed restart");
    }
    focus_pump_application = nil;
}

static void test_hover_gap(void) {
    UnionProbeWindow *p = [UnionProbeWindow new];
    FocusTestWindow *window = [FocusTestWindow new];
    window.visible = window.keyWindow = YES;
    p.window = (id)window;
    ImageTestApp *app = [ImageTestApp new];
    app.viewerOwner = p;
    app.sent = [NSMutableArray array];
    ImageClickInput *input = [ImageClickInput new];
    p->imageInput = input;
    input->window = p.window;
    input->view = [UnionTestKeyboard new];
    input->mailbox = [UnionFocusTransitions new];
    input->layout = display_layout(DisplayPixel, NSMakeRect(0, 0, 100, 80), 1, NSMakeSize(100, 80), NSZeroPoint);
    input.inside = input->matched = input->showing = YES;
    input->focus = (ImageFocus){ImageOwned, 7, {0}, 0};
    input->ready = 7;
    NSPoint hit = NSMakePoint(50, 40);
    ViewerClickEvent *move = viewer_click(p.window, NSEventTypeMouseMoved, hit);
    HoverWheelEvent *wheel = [HoverWheelEvent new];
    wheel.type = NSEventTypeScrollWheel;
    wheel.window = p.window;
    wheel.locationInWindow = hit;
    wheel.hasPreciseScrollingDeltas = YES;
    wheel.phase = NSEventPhaseBegan;
    wheel.scrollingDeltaY = 0.25;
    check([input dispatch:(id)wheel] && input->scrolling && input->residueY > 0,
          "a live trackpad gesture has fractional movement before the gap");
    focus_pump_application = (id)app;
    __block ImageBatch batch = {0};
    void (^turn)(int32_t, uint64_t, NSArray *) = ^(int32_t gate, uint64_t ready, NSArray *events) {
        app.pumpEvents = events;
        app.dequeues = 0;
        check(!union_input_window_pump((__bridge void *)p, gate, ready, 0, 0, &batch) && !batch.count,
              "paused motion, scroll and ACK turns produce no remote input");
    };
    wheel.phase = NSEventPhaseChanged;
    wheel.scrollingDeltaY = 10;
    turn(2, 0, @[move, wheel]);
    check(input->focus.phase == ImageWaiting && !input->ready && !input->scrolling && !input->residueY,
          "a picture gap discards the gesture and residue, not a neutral hover");
    wheel.phase = NSEventPhaseNone;
    wheel.momentumPhase = NSEventPhaseChanged;
    turn(1, 0, @[wheel]);
    check(batch.resumed && batch.owned == 8 && input->resuming, "inertia does not revoke a fresh renewal");
    turn(2, 0, @[wheel]);
    check(input->focus.phase == ImageWaiting && !input->resuming, "a second gap interrupts the ungranted renewal");
    NSMutableArray *burst = [NSMutableArray array];
    for (unsigned n = 0; n < 31; ++n) [burst addObject:move];
    turn(1, 0, burst);
    check(batch.resumed && batch.owned == 9, "31 neutral moves allow a distinct request");
    [burst addObject:move];
    turn(1, 9, burst);
    check(input->drainPending && input->resuming && !input->view.acceptingKeys,
          "exactly 32 moves during the ACK defer green, without canceling it");
    turn(1, 9, @[move]);
    check(!input->drainPending && !input->view.acceptingKeys && input->resuming,
          "the 33rd neutral move is drained before the next green turn");
    wheel.momentumPhase = NSEventPhaseNone;
    wheel.phase = NSEventPhaseBegan;
    turn(1, 9, @[wheel]);
    check(input->view.acceptingKeys && !input->scrolling, "a queued old Began cannot cross the green timestamp");
    wheel.timestamp = input->armedAt + 0.1;
    wheel.phase = NSEventPhaseChanged;
    [input dispatch:(id)wheel];
    wheel.phase = NSEventPhaseNone;
    wheel.momentumPhase = NSEventPhaseChanged;
    [input dispatch:(id)wheel];
    check(!input->batch.count, "neither touch nor momentum tails can continue a discarded gesture");
    wheel.momentumPhase = NSEventPhaseNone;
    wheel.phase = NSEventPhaseBegan;
    [input dispatch:(id)wheel];
    check(input->batch.count == 1 && input->batch.events[0].kind == 9 && input->batch.events[0].dy == 30,
          "only an independent scroll after green reaches the new episode");
    focus_pump_application = nil;

    ViewerClickEvent *drag = viewer_click(p.window, NSEventTypeRightMouseDragged, hit);
    drag.buttonNumber = 1;
    drag.timestamp = move.timestamp = wheel.timestamp;
    [input dispatch:(id)drag];
    [input dispatch:(id)move];
    check(input->batch.count == 3 && input->batch.events[1].kind == 10 && input->batch.events[1].code == 1,
          "an interrupted drag cannot be hidden by subsequent neutral motion");
    NSNotification *loss = [NSNotification notificationWithName:NSWindowDidResignKeyNotification object:p.window];
    [input windowDidResignKey:loss];
    [input windowDidResignKey:loss];
    focus_pump_application = (id)app;
    turn(1, 0, @[]);
    check(batch.keyWindowLosses == 1 && !batch.owned, "one key loss while owned, even between pumps");
    input->focus.phase = ImageReturning;
    [input windowDidResignKey:loss];
    turn(1, 0, @[]);
    check(batch.keyWindowLosses == 1, "an ordinary handoff is not a lost key window during control");
    input->focus.phase = ImageWaiting;
    input->ready = 0;
    turn(1, 0, burst);
    check(batch.waiting && !batch.resumed, "a full waiting turn does not acquire early");
    turn(1, 0, @[viewer_click(p.window, NSEventTypeLeftMouseDown, hit)]);
    check(!batch.waiting && !batch.resumed && !batch.owned && !input->view.acceptingKeys,
          "a button after the 32nd neutral move vetoes the entire wait");
    focus_pump_application = nil;
    ViewerClickEvent *modified = viewer_click(p.window, NSEventTypeScrollWheel, hit);
    modified.modifierFlags = NSEventModifierFlagOption;
    for (ViewerClickEvent *event in @[modified, viewer_click(nil, NSEventTypeScrollWheel, hit),
            viewer_click(p.window, NSEventTypeScrollWheel, NSMakePoint(-1, 40)),
            viewer_click(p.window, NSEventTypeLeftMouseDown, hit),
            viewer_click(p.window, NSEventTypeRightMouseDragged, hit)]) {
        [input invalidate];
        input->focus.phase = ImageWaiting;
        [input dispatch:(id)event];
        check(!image_resume(&input->focus), "modified, foreign, missed or pressed input still cancels hover");
    }
}
