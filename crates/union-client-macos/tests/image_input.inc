// No application, window, activation or event source. Use the native observer
// and the exact bounded staging object on both sides of a dispatch boundary.
@interface ImageFaultWindow : FocusTestWindow
@end
@implementation ImageFaultWindow
- (void)setDelegate:(id)delegate { (void)delegate; fault(); }
@end

@interface ImageTestApp : FocusTestApp
@property(weak) NSRunningApplication *yieldedTo;
@property(copy) void (^duringYield)(void);
@end
@implementation ImageTestApp
- (void)yieldActivationToApplication:(NSRunningApplication *)target {
    self.yieldedTo = target;
    if (_duringYield) _duringYield();
}
@end

@interface TestImageInput : UnionImageInput
@property BOOL inside;
@property BOOL reenterAtTerminalDrain;
@property unsigned reads;
@end
@implementation TestImageInput
- (void)sample {
    UnionFocusStamp stamp = {0};
    BOOL fresh = focus_transition_stamp(mailbox, &stamp);
    image_observe(&focus, fresh, YES, self.inside, NO, stamp, 0.1);
    if (++_reads == 4 && _reenterAtTerminalDrain)
        focus_test_schedule_pool_disposal(^{ self.inside = YES; });
}
@end

static void test_return_pump(void) {
    enum { CleanReturn, StaleEpisode, NewChoice, QueueNotEmpty, ReenterAtPeek, ReenterAtDispatch,
           ReenterAtDrain, TerminalDrain, ReenterAtYield, ChoiceAtYield, EventAtYield, TerminatedAtYield };
    for (unsigned kind = CleanReturn; kind <= TerminatedAtYield; kind++) {
        UnionProbeWindow *p = [UnionProbeWindow new];
        ImageTestApp *app = [ImageTestApp new];
        FocusTestWindow *window = [FocusTestWindow new];
        window.visible = YES;
        p.window = (id)window;
        TestImageInput *input = [TestImageInput new];
        p->imageInput = input;
        input->window = p.window;
        input.reenterAtTerminalDrain = kind == TerminalDrain;
        input->mailbox = [UnionFocusTransitions new];
        input->focus = (ImageFocus){ImageReturning, 9, {0}, 0.2};
        input->current = (id)[FocusTestRunningApp new];
        FocusTestRunningApp *previous = [FocusTestRunningApp new];
        input->prior = (id)previous;
        app.viewerOwner = p;
        app.sent = [NSMutableArray array];
        app.pumpEvents = @[focus_test_event(p.window, NSEventTypeAppKitDefined, 0, NO)];
        if (kind == QueueNotEmpty) app.pending = @[@"new focus choice"];
        app.duringSend = ^(NSEvent *event) {
            (void)event;
            if (kind == ReenterAtDispatch) input.inside = YES;
            focus_test_schedule_pool_disposal(^{ input.inside = kind == ReenterAtDrain; });
        };
        app.duringPeek = ^{
            if (kind == NewChoice && focus_observer_enter(input->mailbox))
                focus_observer_finish(input->mailbox, YES);
            if (kind == ReenterAtPeek) input.inside = YES;
        };
        __weak ImageTestApp *weakApp = app;
        app.duringYield = ^{
            check(!previous.activations, "yield must precede the activation request");
            if (kind == ReenterAtYield) input.inside = YES;
            if (kind == ChoiceAtYield && focus_observer_enter(input->mailbox))
                focus_observer_finish(input->mailbox, YES);
            if (kind == EventAtYield) weakApp.pending = @[@"user action"];
            if (kind == TerminatedAtYield) previous.terminated = YES;
        };
        ImageBatch batch = {0};
        focus_pump_application = (id)app;
        int32_t status = union_input_window_pump((__bridge void *)p, 1, 0, kind == StaleEpisode ? 8 : 9, 0, &batch);
        focus_pump_application = nil;
        check(status == 0 && app.sent.count == 1 && !batch.count && !batch.owned,
              "real viewer dispatch reaches a non-routing turn");
        check((kind == CleanReturn || kind >= ReenterAtYield) ? app.yieldedTo == (id)previous : !app.yieldedTo,
              "yield only to the released episode's exact prior app before requesting activation");
        check(previous.activations == (kind == CleanReturn) && batch.restoreAttempted == previous.activations &&
              batch.restoreRequested == previous.activations,
              "only the current clean settled exit can request cooperative activation");
    }
}

// Gate real queue turns with a blocked worker; no GPU, window or display.
@interface DelayedPass : NSObject {
@public
    dispatch_semaphore_t permit;
}
@end
@implementation DelayedPass
- (int32_t)draw:(CVPixelBufferRef)source into:(id<MTLTexture>)target {
    if (NSThread.isMainThread || !target || !source ||
        dispatch_semaphore_wait(permit, dispatch_time(DISPATCH_TIME_NOW, 2*NSEC_PER_SEC))) return -3;
    return 0;
}
@end
@interface TestDrawable : NSObject
@property CFTimeInterval presentedTime;
@property BOOL submitted;
@property(copy) MTLDrawablePresentedHandler handler;
@end
@implementation TestDrawable
- (void)addPresentedHandler:(MTLDrawablePresentedHandler)handler { self.handler = handler; }
- (void)complete:(CFTimeInterval)time {
    self.presentedTime = time;
    self.handler((id)self);
    self.handler = nil;
}
- (id<MTLTexture>)texture { return (id)self; }
- (void)present { self.submitted = YES; }
@end
@interface TestSurface : NSObject
@property TestDrawable *drawing;
@end
@implementation TestSurface
- (id<CAMetalDrawable>)nextDrawable { return (id)self.drawing; }
- (void)removeFromSuperlayer {}
@end
@interface ScaleTestQueue : UnionSharpQueue
- (void)use:(DelayedPass *)filter surface:(TestSurface *)layer;
- (BOOL)settled;
@end
@implementation ScaleTestQueue
- (void)use:(DelayedPass *)filter surface:(TestSurface *)layer {
    pass = (id)filter;
    _surface = (id)layer;
}
- (BOOL)settled { return dispatch_group_wait(work, dispatch_time(DISPATCH_TIME_NOW, 2*NSEC_PER_SEC)) == 0; }
@end

static void test_async_scale(void) {
    // Like VideoToolbox output. AVFoundation may report the visible picture
    // through a different CVPixelBuffer over the same surface.
    CFDictionaryRef shared = (__bridge CFDictionaryRef)
        @{(__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey:@{}};
    CVPixelBufferRef image = NULL, displayed = NULL;
    if (CVPixelBufferCreate(NULL, 32, 32, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, shared, &image) ||
        CVPixelBufferCreateWithIOSurface(NULL, CVPixelBufferGetIOSurface(image), NULL, &displayed) ||
        displayed == image) {
        check(NO, "synthetic scale source and its second wrapper"); return;
    }
    DelayedPass *filter = [DelayedPass new];
    filter->permit = dispatch_semaphore_create(0);
    ScaleTestQueue *queue = [ScaleTestQueue new];
    TestSurface *first = [TestSurface new], *second = [TestSurface new];
    second.drawing = [TestDrawable new];
    [queue use:filter surface:first];
    PictureStamp one = {1, 11, DisplayFit}, two = {2, 22, DisplayPixel};
    PictureStamp three = {3, 33, DisplayPixel}, four = {4, 44, DisplayPixel};
    UnionDisplay *display = [UnionDisplay new];
    CVPixelBufferRef newer = NULL;
    check(!CVPixelBufferCreate(NULL, 32, 32, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, shared, &newer),
          "second same-size AV submission");
    [display submittedBuffer:image stamp:one];
    [display submittedBuffer:newer stamp:two];
    check([display stampForBuffer:displayed].number == 1, "Fit first observed after a mode switch");
    for (unsigned n = 3; n <= 4; ++n) {
        CVPixelBufferRef pending = NULL;
        check(!CVPixelBufferCreate(NULL, 32, 32, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, shared, &pending),
              "distinct AV candidate while the previous raster remains visible");
        [display submittedBuffer:pending stamp:n == 3 ? three : four];
        CVPixelBufferRelease(pending);
    }
    PictureStamp old = [display stampForBuffer:displayed];
    check(old.number == 1 && old.receivedNS == 11 && old.mode == DisplayFit,
          "turnover cannot evict the visible AV raster or change its receipt or mode");
    check([display stampForBuffer:newer].number == 2 && [display stampForBuffer:newer].mode == DisplayPixel,
          "the next visible raster has its own mode");
    [display clearSubmissions];
    check(![display stampForBuffer:displayed].number && ![display stampForBuffer:newer].number,
          "flush retires visible and pending AV identities");
    CVPixelBufferRelease(displayed);
    CVPixelBufferRelease(newer);
    check([queue poll:image stamp:one] == 2 && [queue settled] && [queue poll:image stamp:one] == 3 &&
          ![queue observation].number, "drawable exhaustion ends the job without a presentation");
    first.drawing = [TestDrawable new];
    check([queue poll:image stamp:one] == 2 && [queue poll:image stamp:one] == 1 && ![queue discardUntil:DISPATCH_TIME_NOW],
          "no presentation or successful flush while GPU work is pending");
    [queue detach];
    dispatch_semaphore_signal(filter->permit);
    check([queue settled], "worker can finish after detaching the destination");
    [queue use:filter surface:second];
    check([queue poll:image stamp:one] == 2 && !first.drawing.submitted, "an old layer cannot present after resize");
    dispatch_semaphore_signal(filter->permit);
    check([queue settled] && !second.drawing.submitted && ![queue observation].number,
          "a worker cannot present outside an authorized turn");
    check([queue poll:image stamp:one] == 0 && second.drawing.submitted && ![queue observation].number,
          "submission alone cannot arm input");
    TestDrawable *earlier = second.drawing;
    TestDrawable *late = [TestDrawable new];
    second.drawing = late;
    dispatch_semaphore_signal(filter->permit);
    check([queue poll:image stamp:two] == 2 && [queue settled] && [queue poll:image stamp:two] == 0 &&
          ![queue observation].number, "two outstanding draws do not prove presentation");
    TestDrawable *newest = [TestDrawable new];
    second.drawing = newest;
    dispatch_semaphore_signal(filter->permit);
    check([queue poll:image stamp:three] == 2 && [queue settled] && [queue poll:image stamp:three] == 0,
          "a third submission does not retire an outstanding notification");
    [earlier complete:9];
    check([queue observation].number == 1 && [queue observation].receivedNS == 11,
          "late presentation survives more than two pending draws");
    [newest complete:11];
    [late complete:10];
    check([queue observation].number == 3, "late callbacks never move presentation backward");
    TestDrawable *dropped = [TestDrawable new];
    second.drawing = dropped;
    dispatch_semaphore_signal(filter->permit);
    check([queue poll:image stamp:four] == 2 && [queue settled] && [queue poll:image stamp:four] == 0,
          "a skipped frame may reach submission");
    [dropped complete:0];
    check([queue observation].number == 3, "skipped drawable cannot advance the receipt");
    TestDrawable *delayed = [TestDrawable new];
    second.drawing = delayed;
    dispatch_semaphore_signal(filter->permit);
    check([queue poll:image stamp:four] == 2 && [queue settled] && [queue poll:image stamp:four] == 0,
          "callback outstanding before detach");
    TestDrawable *retired = [TestDrawable new];
    second.drawing = retired;
    check([queue poll:image stamp:four] == 2, "asynchronous source submitted");
    CVPixelBufferRelease(image);
    [queue detach];
    dispatch_semaphore_signal(filter->permit);
    check([queue discardUntil:dispatch_time(DISPATCH_TIME_NOW, 2*NSEC_PER_SEC)] &&
          ![queue observation].number && !retired.submitted, "retirement drains work and revokes presentation evidence");
    [queue use:filter surface:first];
    [delayed complete:13];
    check(![queue observation].number, "a detached surface cannot restore a picture on its successor");
}

static void test_image_focus_click(void);

static void test_display_modes(void) {
    NSRect bounds = NSMakeRect(7, 11, 500, 400);
    NSSize source = NSMakeSize(1920, 1080);
    DisplayLayout fit = display_layout(DisplayFit, bounds, 2, source, NSZeroPoint);
    check(NSEqualRects(fit.frame, bounds) && NSEqualRects(fit.image, NSMakeRect(0, 118.75, 1000, 562.5)),
          "Fit retains the full aspect-gravity layer and fractional letterbox");
    DisplayLayout pixel = display_layout(DisplayPixel, bounds, 2, source, NSZeroPoint);
    check(NSEqualRects(pixel.frame, NSMakeRect(-223, -59, 960, 540)),
          "Retina 1:1 centers the oversized layer using backing pixels");
    ImagePoint point = display_point(pixel, NULL, 0, 0);
    check(point.hit && point.x == 460 && point.y == 140 &&
          !display_point(pixel, NULL, -0.1, 0).hit && !display_point(pixel, NULL, 500.1, 0).hit,
          "cropped source pixels outside the viewport cannot be clicked");
    point = display_point(pixel, NULL, 500, 400);
    check(point.hit && point.x == 1459 && point.y == 939,
          "the closed viewport edge cannot address a hidden column or row");
    pixel = display_layout(DisplayPixel, bounds, 2, source, NSMakePoint(10000, -10000));
    point = display_point(pixel, NULL, 499.75, 0.25);
    check(point.hit && point.x == 1919 && point.y == 0 && NSMinY(pixel.frame) == -129,
          "top-right pan reaches the last column and first row without coordinate inversion");
    pixel = display_layout(DisplayPixel, bounds, 1, source, NSMakePoint(-10000, 10000));
    point = display_point(pixel, NULL, 0, 399.5);
    check(point.hit && point.x == 0 && point.y == 1079, "1x backing and bottom-left pan reach the opposite corner");
    pixel = display_layout(DisplayPixel, bounds, 2, NSMakeSize(501, 301), NSZeroPoint);
    check(NSEqualRects(pixel.image, NSMakeRect(249, 249, 501, 301)) &&
          !display_point(pixel, NULL, 124, 125).hit && display_point(pixel, NULL, 124.5, 124.5).hit,
          "odd 1:1 image snaps to whole backing pixels, not half-pixel interpolation");
    DisplayLayout sharp = display_layout(DisplaySharp, bounds, 2, source, NSZeroPoint);
    point = display_point(sharp, NULL, 250, 199.75);
    check(NSEqualRects(sharp.image, NSMakeRect(0, 118, 1000, 563)) &&
          !display_point(sharp, NULL, 250, 58.99).hit && point.hit && point.x == 960 && point.y == 540,
          "Sharper Fit inverse uses the rounded raster and rejects its actual top matte");
    UnionImageInput *input = [UnionImageInput new];
    input->focus = (ImageFocus){ImageOwned, 9, {0}, 0};
    input->ready = 9;
    input->layout = pixel;
    input->view = [UnionTestKeyboard new];
    input->view.acceptingKeys = YES;
    __weak UnionImageInput *weak = input;
    input->view.keySink = ^BOOL(uint32_t kind, uint16_t code, uint8_t modifiers, uint32_t scalar) {
        return [weak append:(ImageEvent){kind, code, modifiers, scalar, 0, 0, 0, 0}];
    };
    [input->view routeKey:test_key(NSEventTypeFlagsChanged, kVK_RightShift,
        NSEventModifierFlagShift | NX_DEVICERSHIFTKEYMASK, NO)];
    check(input->batch.count == 1 && ![input->view idleForHover], "modifier held across a viewport change");
    [input changeMode:DisplaySharp pan:NSZeroPoint];
    check(input->focus.phase == ImageBlocked && !input->ready && !input->batch.count &&
          !input->view.acceptingKeys && [input->view idleForHover],
          "a mode switch revokes ownership, clears held keys and discards a staged edge");
    input->focus.phase = ImageWaiting;
    [input windowDidChangeBackingProperties:[NSNotification notificationWithName:NSWindowDidChangeBackingPropertiesNotification
        object:input]];
    check(!image_resume(&input->focus), "backing changes cannot resurrect an amber lease");
    input->focus.phase = ImageOwned;
    input->ready = 9;
    input->layout = display_layout(DisplayPixel, bounds, 2, source, NSZeroPoint);
    [input changeMode:DisplayPixel pan:NSMakePoint(10, 0)];
    check(input->focus.phase == ImageBlocked && !input->ready, "panning fences held input even at fixed window size");
    FocusTestWindow *full = [FocusTestWindow new];
    full.keyWindow = YES;
    input->window = (id)full;
    [input rearmControl:nil];
    check(!input->rearmUntil, "a stale raster cannot arm a full-screen entry");
    input->matched = YES;
    [input rearmControl:nil];
    check(input->rearmUntil > input->shownAt && !input->ready && !input->batch.count &&
          input->focus.episode == 9 && input->focus.phase == ImageBlocked,
          "a local rearm gesture cannot itself start an episode or route a click");
    [input invalidateMapping];
    check(!input->rearmUntil, "a layout change cancels pending full-screen entry");
    UnionTestScreen *screen = [UnionTestScreen new];
    screen.visibleFrame = NSMakeRect(-1600, 20, 1600, 900);
    NSRect saved = NSMakeRect(-1399, 100, 960, 700);
    NSRect envelope, content, frame;
    NSDictionary *settings = @{@"frame":NSStringFromRect(saved), @"right":@YES};
    check(!restore_display_frame(settings, NO, @[(NSScreen *)screen], UnionTestChromeWindow.class, @"Union",
                                 &envelope, &content, &frame), "a new half selection overrides a saved frame");
    check(restore_display_frame(settings, YES, @[(NSScreen *)screen], UnionTestChromeWindow.class, @"Union",
                                &envelope, &content, &frame) && NSEqualRects(envelope, saved) &&
          NSEqualRects(content, frame) && NSHeight(frame) == 700 - test_title_height,
          "restoring a secondary-screen frame reserves the original chrome space exactly once");
    screen.visibleFrame = NSMakeRect(0, 20, 1600, 900);
    check(!restore_display_frame(settings, YES, @[(NSScreen *)screen], UnionTestChromeWindow.class, @"Union",
                                 &envelope, &content, &frame),
          "restoring after monitor removal never strands a borderless window off screen");
    screen.visibleFrame = NSMakeRect(0, 0, 5120, 1410);
    NSRect half = NSMakeRect(2560, 0, 2560, 1410);
    NSDictionary *docked = @{@"frame":NSStringFromRect(half), @"right":@YES, @"chrome":@NO};
    check(restore_display_frame(docked, YES, @[(NSScreen *)screen], UnionTestChromeWindow.class, @"Union",
                                &envelope, &content, &frame) && NSEqualRects(frame, half),
          "a saved full height borderless half loses no pixels when restored");
    NSDictionary *dockMoved = @{@"frame":NSStringFromRect(NSMakeRect(2560, 70, 2560, 1340)),
                                @"right":@YES, @"chrome":@NO, @"fullHeight":@YES};
    check(restore_display_frame(dockMoved, YES, @[(NSScreen *)screen], UnionTestChromeWindow.class, @"Union",
                                &envelope, &content, &frame) && NSEqualRects(frame, half),
          "hiding the Dock restores a full-height window to the new usable height");
    screen.visibleFrame = NSMakeRect(0, 70, 5120, 1340);
    NSDictionary *floating = @{@"frame":dockMoved[@"frame"], @"right":@YES, @"chrome":@NO, @"fullHeight":@NO};
    check(restore_display_frame(floating, YES, @[(NSScreen *)screen], UnionTestChromeWindow.class, @"Union",
                                &envelope, &content, &frame) && NSHeight(frame) == 1340 - test_title_height,
          "a floating titled envelope does not grow just because the Dock moved");
    screen.visibleFrame = NSMakeRect(0, 0, 5120, 1410);
    check(restore_display_frame(dockMoved, YES, @[(NSScreen *)screen], UnionTestChromeWindow.class, @"Union",
                                &envelope, &content, &frame), "restore the full-height desktop");
    NSRect view = NSMakeRect(0, 0, NSWidth(content), NSHeight(content));
    DisplayLayout panel = display_layout(DisplayPixel, view, 1, NSMakeSize(2496, 1664), NSZeroPoint);
    check(NSEqualRects(panel.image, NSMakeRect(32, -127, 2496, 1664)),
          "on a 5120 x 1440 desktop 254 vertical source pixels still require panning");
    panel = display_layout(DisplaySharp, view, 1, panel.source, NSZeroPoint);
    check(NSEqualRects(panel.image, NSMakeRect(222, 0, 2115, 1410)) &&
          display_point(panel, NULL, 2337, 1410).y == 1663,
          "Sharper Fit uses every available row and reaches the taskbar");
    test_async_scale();
    test_image_focus_click();
}

// Use the real input pump with a pre-owned, unobscured viewport. No AppKit
// event source, current keyboard or user pointer is consulted.
@interface ImageClickInput : TestImageInput
@property BOOL keyDown;
@end
@implementation ImageClickInput
- (BOOL)stillHeld:(CGKeyCode)code {
    check(code == kVK_ANSI_A, "only the known local key is reconciled");
    return self.keyDown;
}
- (ImagePoint)point:(NSPoint)p { return display_point(layout, NULL, p.x, p.y); }
@end

@interface ImageClickEvent : ViewerClickEvent
@end
@implementation ImageClickEvent
- (NSInteger)buttonNumber { return 0; }
@end

static void test_image_focus_click(void) {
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
    NSRect content = NSMakeRect(0, 0, 100, 80);
    input->layout = display_layout(DisplayPixel, content, 2, NSMakeSize(500, 400), NSMakePoint(10, -10));
    input.inside = input->showing = input->matched = YES;
    input->focus = (ImageFocus){ImageBlocked, 9, {0}, 0};
    ViewerClickEvent *down = viewer_click(p.window, NSEventTypeLeftMouseDown, NSMakePoint(50, 40));
    ViewerClickEvent *up = viewer_click(p.window, NSEventTypeLeftMouseUp, down.locationInWindow);
    up.timestamp = 4.1;
    down.eventNumber = 17;
    enum { Queued, Modified, Multiple, Miss, WrongUp, ModifiedUp, Drag, Resize, Menu,
           Resign, OwnerChanged, Stale, WrongWindow, VetoCount };
    for (unsigned veto = 0; veto < VetoCount; ++veto) {
        [input invalidate];
        [input offerClickAt:3 stamp:(UnionFocusStamp){0} content:content];
        down.timestamp = veto == Queued ? 2 : 4;
        down.modifierFlags = veto == Modified ? NSEventModifierFlagShift : 0;
        down.clickCount = veto == Multiple ? 2 : 1;
        down.locationInWindow = NSMakePoint(veto == Miss ? -1 : 50, 40);
        up.eventNumber = veto == WrongUp ? 18 : 17;
        up.modifierFlags = veto == ModifiedUp ? NSEventModifierFlagCommand : 0;
        up.window = veto == WrongWindow ? nil : p.window;
        [input dispatch:(id)down];
        if (veto == Drag) [input dispatch:(id)viewer_click(p.window, NSEventTypeLeftMouseDragged, up.locationInWindow)];
        if (veto == Resize) [input invalidateMapping];
        if (veto == Menu) [input menuWillOpen:(id)input];
        if (veto == Resign) image_observe(&input->focus, YES, NO, YES, NO, (UnionFocusStamp){0}, 4.01);
        if (veto == OwnerChanged) image_observe(&input->focus, YES, YES, YES, NO, (UnionFocusStamp){1, 0}, 4.01);
        if (veto == Stale) input->waitingForPicture = YES;
        [input dispatch:(id)up];
        check(input->focus.episode == 9 && !input->ready && !input->batch.count,
              "stale, modified, multiple, missed, interrupted or mismatched focus clicks never request control");
        input->matched = YES;
        input->waitingForPicture = NO;
    }
    up.window = p.window;
    FocusTestEvent *held = focus_test_event(p.window, NSEventTypeKeyDown, 0, NO);
    held.physicalKey = kVK_ANSI_A;
    [input dispatch:(id)held];
    [input invalidateMapping];
    input->matched = YES;
    [input offerClickAt:3 stamp:(UnionFocusStamp){0} content:content];
    check(input->focus.phase == ImageBlocked, "clearing the old keyboard client does not release a held local key");
    NSNotification *notification = [NSNotification notificationWithName:NSWindowDidBecomeKeyNotification object:p.window];
    input.keyDown = YES;
    [input windowDidResignKey:notification];
    [input windowDidBecomeKey:notification];
    [input offerClickAt:3 stamp:(UnionFocusStamp){0} content:content];
    check(input->focus.phase == ImageBlocked, "a held key survives losing and regaining focus");
    input.keyDown = NO;
    [input windowDidResignKey:notification];
    [input windowDidBecomeKey:notification];
    check([input keyboardIdle], "an observed release while away does not strand the viewer");
    [input dispatch:(id)held];
    [input menuWillOpen:(id)input];
    input.keyDown = YES;
    [input menuDidClose:(id)input];
    check(![input keyboardIdle], "a menu close is not a release");
    [input menuWillOpen:(id)input];
    input.keyDown = NO;
    [input menuDidClose:(id)input];
    check([input keyboardIdle], "a key released during nested menu tracking no longer blocks reentry");
    [input dispatch:(id)focus_test_event(p.window, NSEventTypeKeyDown, test_pause_chord, NO)];
    [input dispatch:(id)focus_test_event(p.window, NSEventTypeKeyUp, 0, NO)];
    [input invalidateMapping];
    input->matched = YES;
    image_wait(&input->focus, 0, YES);
    [input offerClickAt:3 stamp:(UnionFocusStamp){0} content:content];
    [input dispatch:(id)down];
    [input dispatch:(id)up];
    check(input->focus.phase == ImagePaused && input->focus.episode == 9 && input->batch.pauseCut,
          "an ordinary click cannot undo the pause chord, even across geometry changes or picture gaps");
    [input observePauseAt:NSMakePoint(50, 40) outside:NO];
    [input invalidateMapping];
    input.inside = NO;
    [input observePauseAt:NSMakePoint(50, 40) outside:YES];
    [input sample];
    [input observePauseAt:NSMakePoint(50, 40) outside:YES];
    check(input->focus.phase == ImagePaused, "a letterbox under a stationary pointer cannot clear pause");
    [input observePauseAt:NSMakePoint(52, 41) outside:YES];
    check(input->focus.phase == ImageOutside, "a clean exit still rearms ordinary hover");
    input.inside = YES;
    [input invalidateMapping];
    [input offerClickAt:3 stamp:(UnionFocusStamp){0} content:content];
    check(input->focus.phase == ImageBlocked, "the old raster cannot accept a focus click");
    input->matched = YES;
    [input offerClickAt:3 stamp:(UnionFocusStamp){0} content:content];
    focus_pump_application = (id)app;
    app.pumpEvents = @[down, up];
    ImageBatch batch = {0};
    check(!union_input_window_pump((__bridge void *)p, 1, 0, 0, 0, &batch) &&
          batch.owned == 10 && !batch.resumed && !batch.count && !app.sent.count &&
          !input->view.acceptingKeys && !input->ready,
          "the complete local click requests a distinct episode without activation or a remote edge");
    app.pumpEvents = @[];
    check(!union_input_window_pump((__bridge void *)p, 1, 9, 0, 0, &batch) &&
          batch.owned == 10 && !batch.count && !input->view.acceptingKeys,
          "an ACK from the old mapping cannot arm the new entry");
    check(!union_input_window_pump((__bridge void *)p, 1, 10, 0, 0, &batch) &&
          !batch.count && !input->view.acceptingKeys, "the first ACK turn drains pre-grant input");
    check(!union_input_window_pump((__bridge void *)p, 1, 10, 0, 0, &batch) &&
          !batch.count && input->view.acceptingKeys, "only a clean grant arms the new viewport");
    ImageClickEvent *again = [ImageClickEvent new];
    again.window = p.window;
    again.locationInWindow = up.locationInWindow;
    again.timestamp = input->armedAt + 0.1;
    again.type = NSEventTypeLeftMouseDown;
    again.clickCount = 2;
    [input dispatch:(id)again];
    again.type = NSEventTypeLeftMouseUp;
    [input dispatch:(id)again];
    check(!input->batch.count, "even after green, a continuation of the focus click stays local");
    again.type = NSEventTypeLeftMouseDown;
    again.clickCount = 1;
    [input dispatch:(id)again];
    check(input->batch.count == 1 && input->batch.events[0].kind == 7 &&
          input->batch.events[0].x == 260 && input->batch.events[0].y == 190,
          "a separate single click after green addresses the current panned backing pixels");
    check(union_input_window_still_owned((__bridge void *)p, 10) &&
          !union_input_window_still_owned((__bridge void *)p, 9),
          "only the same live episode survives a synchronous pasteboard call");
    [input menuWillOpen:(id)input];
    check(!input->ready && !input->batch.count && !input->view.acceptingKeys &&
          !union_input_window_still_owned((__bridge void *)p, 10),
          "opening a local menu retires a staged click and keyboard ownership");
    focus_pump_application = nil;
}

#include "hover_gap.inc"

static void test_image_input(void) {
    test_hover_gap();
    test_restart_hover();
    test_desktop_pause();
    UnionFocusStamp stamp = {3, 1};
    ImageFocus focus = {ImageActivating, 7, {2, 1}, 1.0};
    image_observe(&focus, YES, NO, YES, NO, stamp, 0.1);
    check(focus.phase == ImageActivating, "activation request alone is not ownership");
    image_observe(&focus, YES, YES, YES, NO, stamp, 0.2);
    check(focus.phase == ImageOwned && focus.stamp.epoch == 3, "later confirmed exact owner");
    ImageFocus confirmed = focus;
    ImageFocus waiting = confirmed;
    image_wait(&waiting, 7, YES);
    image_observe(&waiting, YES, YES, YES, NO, stamp, 180.2);
    check(waiting.phase == ImageWaiting, "three minutes stationary over the owned image retains hover only");
    image_wait(&waiting, 0, YES);
    check(image_resume(&waiting) && waiting.episode == 8 && waiting.phase == ImageOwned,
          "fresh picture requests a new lease without an exit");
    check(!image_resume(&waiting), "no repeated requests for a resumed hover");
    check(!image_can_enter(YES, YES, 1.0, 2.0) &&
          !image_can_enter(YES, NO, 3.0, 2.0) && image_can_enter(YES, NO, 3.0, 3.1),
          "queued movement from amber cannot start a new entry on the first fresh turn");
    for (unsigned i = 0; i < 8; ++i) {
        waiting = confirmed;
        image_wait(&waiting, i == 0 ? 0 : 7, i != 1);
        UnionFocusStamp changed = {3 + (i == 2), 1 + (i == 3)};
        image_observe(&waiting, i != 4, i != 5, i != 6, i == 7, changed, 0.4);
        image_observe(&waiting, YES, YES, YES, NO, stamp, 0.5);
        check(!image_resume(&waiting), "no hover resume after veto, held input, exit or owner change");
    }
    // A late workspace change after confirmation is not permission to hand
    // focus back, even when the final ownership sample appears identical.
    ImageFocus delayed = {ImageActivating, 8, {2, 1}, 1.0};
    image_observe(&delayed, YES, YES, YES, NO, (UnionFocusStamp){2, 1}, 0.1);
    image_observe(&delayed, YES, YES, YES, NO, stamp, 0.2);
    image_observe(&delayed, YES, YES, NO, NO, stamp, 0.3);
    check(delayed.phase != ImageReturning, "late workspace change vetoes the prior-app return");
    image_observe(&focus, YES, YES, NO, NO, stamp, 0.3);
    check(focus.phase == ImageReturning, "clean exit permits a pending release");
    ImageFocus leaving = focus;
    for (unsigned i = 0; i < 7; i++) {
        focus = leaving;
        UnionFocusStamp changed = {3 + (i == 4), 1 + (i == 5)};
        image_observe(&focus, i != 0, i != 1, i == 2, i == 3, changed, i == 6 ? 0.6 : 0.4);
        image_observe(&focus, YES, YES, NO, NO, stamp, 0.45);
        check(focus.phase != ImageReturning, "intervening uncertainty permanently vetoes return");
    }
    focus = confirmed;
    image_observe(&focus, YES, YES, NO, YES, stamp, 0.3);
    check(focus.phase == ImageBlocked, "button drag out never restores");
    image_observe(&focus, YES, NO, NO, NO, stamp, 0.4);
    image_observe(&focus, YES, NO, YES, YES, stamp, 0.5);
    image_observe(&focus, YES, NO, YES, NO, stamp, 0.6);
    check(focus.phase == ImageBlocked, "local drag release inside cannot arm hover");
    image_observe(&focus, YES, NO, NO, YES, stamp, 0.7);
    check(focus.phase == ImageBlocked, "dragging out cannot rearm hover");
    image_observe(&focus, YES, NO, NO, NO, stamp, 0.8);
    check(focus.phase == ImageOutside, "button-free exit rearms hover");
    UnionImageInput *input = [UnionImageInput new];
    input->ready = 7;
    input->focus = confirmed;
    [input append:(ImageEvent){.kind = 6, .x = 2}];
    [input append:(ImageEvent){.kind = 6, .x = 9}];
    [input append:(ImageEvent){.kind = 7, .x = 9}];
    [input append:(ImageEvent){.kind = 6, .x = 16}];
    check(input->batch.count == 3 && input->batch.events[0].x == 9 && input->batch.events[2].x == 16,
          "motion cannot cross a click");
    [input append:(ImageEvent){.kind = 6, .modifiers = 1}];
    [input append:(ImageEvent){.kind = 6}];
    check(input->batch.count == 5 && input->batch.events[3].modifiers == 1,
          "a later motion cannot hide modifier disagreement");
    [input windowDidResize:[NSNotification notificationWithName:NSWindowDidResizeNotification object:input]];
    check(!input->batch.count && input->focus.phase == ImageBlocked, "resize discards stale points and revokes");
    input->ready = 7;
    input->focus = confirmed;
    for (unsigned i = 0; i < 65; i++) [input append:(ImageEvent){.kind = 4, .scalar = 'e'}];
    check(!input->batch.count && input->focus.phase == ImageBlocked, "native overflow discards the whole prefix");
    ImageEvent wheels = {0};
    double rx = 0, ry = 0;
    check(image_wheels(1, 1, NO, &rx, &ry, &wheels) && wheels.dx == -120 && wheels.dy == 120,
          "left and up retain Windows wheel direction");
    check(image_wheels(-0.25, -0.25, YES, &rx, &ry, &wheels) && !wheels.dx && !wheels.dy &&
          image_wheels(-0.25, -0.25, YES, &rx, &ry, &wheels) && wheels.dx == 1 && wheels.dy == -1,
          "fractional right and down accumulate independently");
    int32_t n = 0;
    double residue = 0;
    check(image_scroll(0.25, YES, &residue, &n) && !n && image_scroll(0.25, YES, &residue, &n) && n == 1,
          "trackpad preserves subunit motion");
    residue = 0;
    check(image_scroll(-1, NO, &residue, &n) && n == -120 && !image_scroll(INFINITY, NO, &residue, &n),
          "detents preserve sign and reject nonfinite deltas");
    UnionTestKeyboard *keyboard = [UnionTestKeyboard new];
    input->view = keyboard;
    keyboard.acceptingKeys = YES;
    keyboard.keySink = ^BOOL(uint32_t kind, uint16_t code, uint8_t mods, uint32_t scalar) {
        (void)kind; (void)code; (void)mods; (void)scalar; return YES;
    };
    keyboard.interpret = ^(UnionTestKeyboard *client) {
        [client setMarkedText:@"ab" selectedRange:NSMakeRange(1, 0) replacementRange:NSMakeRange(NSNotFound, 0)];
    };
    [keyboard routeKey:test_key(NSEventTypeKeyDown, kVK_ANSI_A, 0, NO)];
    check(keyboard.hasMarkedText, "composition in progress before display loss");
    input->showing = NO;
    [input sample];
    check(!keyboard.hasMarkedText && !keyboard.acceptingKeys && keyboard.discards == 1,
          "even the early missing-display veto discards the old input context");
    input->focus = leaving;
    FocusTestWindow *hidden = [FocusTestWindow new];
    input->window = (id)hidden;
    [input windowDidChangeOcclusionState:[NSNotification notificationWithName:NSWindowDidChangeOcclusionStateNotification object:hidden]];
    hidden.occlusionState = NSWindowOcclusionStateVisible;
    check(input->focus.phase == ImageBlocked, "transient occlusion invalidates pending return");
    input->focus = confirmed;
    input->resuming = YES;
    input->ready = confirmed.episode;
    [input dispatch:(id)focus_test_event(input->window, NSEventTypeKeyDown, 0, NO)];
    check(input->focus.phase == ImageBlocked && !input->resuming && !input->ready,
          "a queued key vetoes the resume even on the first acknowledged turn");
    input->focus = confirmed;
    input->resumedEpisode = input->ready = confirmed.episode;
    input->armedAt = 5;
    FocusTestEvent *lateKey = focus_test_event(input->window, NSEventTypeKeyDown, 0, NO);
    lateKey.timestamp = 4.99;
    [input dispatch:(id)lateKey];
    check(input->focus.phase == ImageBlocked && !input->ready && !input->batch.count,
          "a key between the ACK turn and green must not cross the resume fence");
    input->pauseDown = YES;
    [input dispatch:(id)focus_test_event(input->window, NSEventTypeKeyDown, 0, NO)];
    check(![input dispatch:(id)focus_test_event(input->window, NSEventTypeKeyUp, 0, NO)] && !input->pauseDown,
          "a missed pause up cannot consume a subsequent ordinary Escape release");
    keyboard.acceptingKeys = YES;
    [keyboard routeKey:test_key(NSEventTypeKeyDown, kVK_ANSI_A, 0, NO)];
    check(keyboard.hasMarkedText, "active composition before faulty delegate teardown");
    input->window = (id)[ImageFaultWindow new];
    UnionProbeWindow *owner = [UnionProbeWindow new];
    owner->imageInput = input;
    check(detach_image_input(owner) == -2 && !keyboard.acceptingKeys && !keyboard.hasMarkedText &&
          keyboard.discards == 2, "throwing delegate setter does not skip composition discard");
    test_return_pump();
}
